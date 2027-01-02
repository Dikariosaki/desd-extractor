//! Hilo de subida a Azure. Va aparte del ciclo de sincronización para no frenarlo: relee la configuración
//! (el interruptor se cambia desde la aplicación), y sube mientras esté encendido. El proceso puede cerrarse
//! en cualquier momento: cada blob se crea en una sola operación y el estado queda en SQLite.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use desd_core::azure::{parse_connection_string, AzureBlobs};
use desd_core::config::{AzureConfig, Config};
use desd_core::cred;
use desd_core::sqlserver::SqlClient;
use desd_core::store::{is_busy, Store};
use desd_core::upload_store::BlobStatus;
use desd_core::upload::{preview, upload_planned, verify_uploaded, PassReport, UploadDb, VerifyReport};

use crate::agent::{log, NAS_SYNC};

/// Espera tras un error que afecta a todo (clave, permisos, contenedor, SQL).
const AFTER_ERROR: Duration = Duration::from_secs(10 * 60);
/// Intentos por archivo antes de dar por terminada una subida manual con errores.
const MANUAL_ATTEMPTS: u32 = 4;
/// Un pedido manual que no se empezó en este tiempo ya no se hace (agente viejo, equipo apagado o base perdida).
const MANUAL_EXPIRES: u64 = 24 * 3600;
/// Cada cuánto se mira si se encendió el interruptor.
const WHILE_OFF: Duration = Duration::from_secs(10);
/// La sincronización escribe en la misma base: aquí se espera lo que haga falta.
const LOCK_WAIT: Duration = Duration::from_secs(5 * 60);

/// Base ocupada se reintenta enseguida; el resto de fallos generales, más tarde.
fn retry_in(e: &anyhow::Error) -> Duration {
    if is_busy(e) { Duration::from_secs(15) } else { AFTER_ERROR }
}

fn current(cfg_path: &Path) -> Option<AzureConfig> {
    Config::load(cfg_path).ok().map(|c| c.azure)
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// `azure` es lo que se planifica: la configuración tal cual, o la de una subida manual.
fn pass(cfg_path: &Path, cfg: &Config, azure: &AzureConfig, store: &mut Store, stop: &AtomicBool) -> Result<PassReport> {
    let conn = parse_connection_string(&cred::load_azure()?)?;
    let blobs = AzureBlobs::new(&conn, &cfg.azure.container)?;
    let creds = cred::load(&cfg.sql.user)?;
    let connect = || -> Result<Box<dyn UploadDb>> { Ok(Box::new(SqlClient::connect(&cfg.sql, &creds)?)) };
    // Se detiene también si desde la aplicación cambian empresa, carpeta, contenedor o las cajas elegidas.
    let keep_going = || !stop.load(Ordering::Relaxed) && Config::load(cfg_path).is_ok_and(|c| c.azure == cfg.azure);
    let now = now();
    // La foto de NAS_FILE nunca se toma a medio sincronizar: ahí la copia más nueva de una caja puede faltar.
    let planned = {
        let synced = NAS_SYNC.lock().unwrap_or_else(|e| e.into_inner());
        if !*synced {
            return Ok(PassReport { more: true, ..Default::default() });
        }
        preview(connect()?.as_mut(), azure, now)?
    };
    upload_planned(store, planned, &connect, &blobs, azure, now, &keep_going)
}

/// Comprobación pedida desde la aplicación: lo que se daba por subido, ¿sigue en Azure?
fn verify(cfg_path: &Path, cfg: &Config, azure: &AzureConfig, only: Option<&BTreeSet<String>>, store: &mut Store, stop: &AtomicBool) -> Result<VerifyReport> {
    let conn = parse_connection_string(&cred::load_azure()?)?;
    let blobs = AzureBlobs::new(&conn, &cfg.azure.container)?;
    let creds = cred::load(&cfg.sql.user)?;
    let connect = || -> Result<Box<dyn UploadDb>> { Ok(Box::new(SqlClient::connect(&cfg.sql, &creds)?)) };
    let keep_going = || !stop.load(Ordering::Relaxed) && Config::load(cfg_path).map_or(true, |c| c.azure == cfg.azure);
    verify_uploaded(store, &connect, &blobs, &azure.container, only, now(), &keep_going)
}

/// Duerme `d`, pero despierta si hay que parar o si cambian el interruptor, el destino o las cajas elegidas.
fn nap(d: Duration, cfg_path: &Path, stop: &AtomicBool, was: &AzureConfig) {
    let mut left = d;
    while left > Duration::ZERO && !stop.load(Ordering::Relaxed) && current(cfg_path).as_ref() == Some(was) {
        let step = left.min(Duration::from_secs(2));
        std::thread::sleep(step);
        left -= step;
    }
}

fn meta_number(store: &Store, key: &str) -> Result<u64> {
    Ok(store.meta(key)?.and_then(|v| v.parse().ok()).unwrap_or(0))
}

fn finish_manual(store: &Store, id: u64, result: &str) {
    let text = format!("{}: {result}", stamp());
    log("INFO", format!("Azure, subida manual {text}"));
    let _ = store.set_meta("azure_manual_result", &text);
    let _ = store.set_meta("azure_manual_done", &id.to_string());
}

/// La subida manual que falta por hacer, como configuración lista para la pasada. Antes de empezar se
/// comprueba en Azure lo que se daba por subido de sus cajas, para volver a subir lo que se haya borrado.
fn manual_job(cfg_path: &Path, cfg: &Config, store: &mut Store, totals: &mut (usize, usize, usize), stop: &AtomicBool) -> Result<Option<AzureConfig>> {
    let manual = &cfg.azure.manual;
    let id = manual.id;
    if id <= meta_number(store, "azure_manual_done")? {
        return Ok(None);
    }
    if manual.boxes.is_empty() {
        finish_manual(store, id, "cancelada");
        return Ok(None);
    }
    if manual.confirmed != cfg.azure.fingerprint() {
        finish_manual(store, id, "no se hizo: cambió el destino o las opciones desde que la confirmaste");
        return Ok(None);
    }
    let job = cfg.azure.manual_job();
    if meta_number(store, "azure_manual_started")? != id {
        if (now().max(0) as u64).saturating_sub(id) > MANUAL_EXPIRES {
            finish_manual(store, id, "no se hizo: el pedido caducó; vuelve a pedirla");
            return Ok(None);
        }
        let _ = store.set_meta("azure_state", "comprobando");
        verify(cfg_path, cfg, &job, Some(&manual.boxes), store, stop)?;
        *totals = (0, 0, 0);
        store.blob_retry_now()?;
        store.set_meta("azure_manual_started", &id.to_string())?;
    }
    Ok(Some(job))
}

fn run(cfg_path: &Path, stop: &AtomicBool) {
    let mut last_error = String::new();
    // Subidos, ya estaban y con error de la subida manual en curso (puede llevar varias pasadas).
    let mut totals = (0, 0, 0);
    // Tras fallar la comprobación, cuándo volver a intentarla.
    let mut check_after = 0;
    while !stop.load(Ordering::Relaxed) {
        let Ok(cfg) = Config::load(cfg_path) else {
            std::thread::sleep(WHILE_OFF);
            continue;
        };
        let mut store = match Store::open(Path::new(&cfg.sqlite_path)).and_then(|s| s.wait_for_lock(LOCK_WAIT).map(|()| s)) {
            Ok(s) => s,
            Err(e) => {
                log("ERROR", format!("Azure: {e:#}"));
                nap(retry_in(&e), cfg_path, stop, &cfg.azure);
                continue;
            }
        };
        // Se hace también con la subida apagada: solo mira, no sube nada. Si falla, no frena las subidas.
        let mut check_error = None;
        match meta_number(&store, "azure_recheck_done") {
            Ok(done) if cfg.azure.recheck > done && now() >= check_after => {
                let _ = store.set_meta("azure_state", "comprobando");
                match verify(cfg_path, &cfg, &cfg.azure, None, &mut store, stop) {
                    Ok(r) => {
                        let mut text = format!("{}: {} comprobados, {} ya no estaban, {} con otro tamaño", stamp(), r.checked, r.missing, r.different);
                        if r.unread > 0 {
                            text.push_str(&format!(", {} carpetas sin respuesta", r.unread));
                        }
                        log("INFO", format!("Azure, comprobación {text}"));
                        let _ = store.set_meta("azure_recheck_result", &text);
                        let _ = store.set_meta("azure_recheck_done", &cfg.azure.recheck.to_string());
                        let _ = store.set_meta("azure_error", "");
                    }
                    Err(e) => {
                        let error = desd_core::azure::redact(&format!("al comprobar: {e:#}"));
                        log("ERROR", format!("Azure {error}"));
                        let _ = store.set_meta("azure_error", &error);
                        check_after = now() + AFTER_ERROR.as_secs() as i64;
                        check_error = Some(error);
                    }
                }
            }
            Ok(_) => {}
            Err(e) => log("ERROR", format!("Azure: {e:#}")),
        }
        let job = match manual_job(cfg_path, &cfg, &mut store, &mut totals, stop) {
            Ok(job) => job,
            Err(e) => {
                let error = desd_core::azure::redact(&format!("subida manual: {e:#}"));
                log("ERROR", format!("Azure {error}"));
                let _ = store.set_meta("azure_state", "error");
                let _ = store.set_meta("azure_error", &error);
                nap(retry_in(&e), cfg_path, stop, &cfg.azure);
                continue;
            }
        };
        if job.is_none() && !cfg.azure.enabled {
            let _ = store.set_meta("azure_state", if check_error.is_some() { "error" } else { "apagado" });
            nap(WHILE_OFF, cfg_path, stop, &cfg.azure);
            continue;
        }
        let _ = store.set_meta("azure_state", if job.is_some() { "subida manual" } else { "subiendo" });
        let result = pass(cfg_path, &cfg, job.as_ref().unwrap_or(&cfg.azure), &mut store, stop);
        let _ = store.set_meta("azure_last_pass", &stamp());
        let (state, error, wait) = match result {
            Ok(rep) => {
                if rep.uploaded + rep.failed > 0 {
                    log("INFO", format!("Azure: {} subidos, {} ya estaban, {} con error", rep.uploaded, rep.existed, rep.failed));
                }
                let soon = Duration::from_secs(if rep.uploaded + rep.existed + rep.failed > 0 { 1 } else { 15 });
                if let Some(e) = rep.fatal {
                    ("error", e, AFTER_ERROR)
                } else if job.is_some() {
                    totals = (totals.0 + rep.uploaded, totals.1 + rep.existed, totals.2 + rep.failed);
                    // Solo se da por hecha si nada la cortó ni queda algo por reintentar.
                    let cut = rep.more || rep.stopped || stop.load(Ordering::Relaxed) || current(cfg_path).as_ref() != Some(&cfg.azure);
                    match store.blob_next_retry(MANUAL_ATTEMPTS) {
                        _ if cut => ("subida manual", String::new(), soon),
                        Ok(Some(at)) => ("reintentando", String::new(), Duration::from_secs((at - now()).max(15) as u64)),
                        Err(e) => ("error", format!("{e:#}"), AFTER_ERROR),
                        Ok(None) => {
                            let counts = store.blob_counts().unwrap_or_default();
                            let of = |s| counts.iter().find(|c| c.0 == s).map_or(0, |c| c.1);
                            let (failed, held) = (of(BlobStatus::Error), of(BlobStatus::Retenido));
                            finish_manual(&store, cfg.azure.manual.id, &format!("{} subidos, {} ya estaban, {failed} con error, {held} retenidos", totals.0, totals.1));
                            ("al día", String::new(), Duration::from_secs(1))
                        }
                    }
                } else if rep.more || rep.stopped {
                    ("subiendo", String::new(), soon)
                } else {
                    ("al día", check_error.take().unwrap_or_default(), Duration::from_secs(cfg.agent.interval_minutes.max(1) * 60))
                }
            }
            Err(e) => ("error", desd_core::azure::redact(&format!("{e:#}")), retry_in(&e)),
        };
        if !error.is_empty() && error != last_error {
            log("ERROR", format!("Azure: {error}"));
        }
        let _ = store.set_meta("azure_state", state);
        let _ = store.set_meta("azure_error", &error);
        last_error = error;
        nap(wait, cfg_path, stop, &cfg.azure);
    }
}

/// Arranca el hilo. No hace falta esperarlo al salir.
pub fn spawn(cfg_path: PathBuf, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || run(&cfg_path, &stop));
}
