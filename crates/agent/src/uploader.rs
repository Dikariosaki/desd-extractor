//! Hilo de subida a Azure. Va aparte del ciclo de sincronización para no frenarlo: relee la configuración
//! (el interruptor se cambia desde la aplicación), y sube mientras esté encendido. El proceso puede cerrarse
//! en cualquier momento: cada blob se crea en una sola operación y el estado queda en SQLite.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use desd_core::azure::{parse_connection_string, AzureBlobs};
use desd_core::config::{AzureConfig, Config};
use desd_core::cred;
use desd_core::sqlserver::SqlClient;
use desd_core::store::Store;
use desd_core::upload::{preview, upload_planned, PassReport, UploadDb};

use crate::agent::{log, NAS_SYNC};

/// Espera tras un error que afecta a todo (clave, permisos, contenedor, SQL).
const AFTER_ERROR: Duration = Duration::from_secs(10 * 60);
/// Cada cuánto se mira si se encendió el interruptor.
const WHILE_OFF: Duration = Duration::from_secs(10);

fn current(cfg_path: &Path) -> Option<AzureConfig> {
    Config::load(cfg_path).ok().map(|c| c.azure)
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn pass(cfg_path: &Path, cfg: &Config, store: &mut Store, stop: &AtomicBool) -> Result<PassReport> {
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
        preview(connect()?.as_mut(), &cfg.azure, now)?
    };
    upload_planned(store, planned, &connect, &blobs, &cfg.azure, now, &keep_going)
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

fn run(cfg_path: &Path, stop: &AtomicBool) {
    let mut last_error = String::new();
    while !stop.load(Ordering::Relaxed) {
        let Ok(cfg) = Config::load(cfg_path) else {
            std::thread::sleep(WHILE_OFF);
            continue;
        };
        let mut store = match Store::open(Path::new(&cfg.sqlite_path)) {
            Ok(s) => s,
            Err(e) => {
                log("ERROR", format!("Azure: {e:#}"));
                nap(AFTER_ERROR, cfg_path, stop, &cfg.azure);
                continue;
            }
        };
        if !cfg.azure.enabled {
            let _ = store.set_meta("azure_state", "apagado");
            nap(WHILE_OFF, cfg_path, stop, &cfg.azure);
            continue;
        }
        let _ = store.set_meta("azure_state", "subiendo");
        let result = pass(cfg_path, &cfg, &mut store, stop);
        let _ = store.set_meta("azure_last_pass", &stamp());
        let (state, error, wait) = match result {
            Ok(rep) => {
                if rep.uploaded + rep.failed > 0 {
                    log("INFO", format!("Azure: {} subidos, {} ya estaban, {} con error", rep.uploaded, rep.existed, rep.failed));
                }
                match rep.fatal {
                    Some(m) => ("error", m, AFTER_ERROR),
                    None if rep.more => ("subiendo", String::new(), Duration::from_secs(if rep.uploaded + rep.existed + rep.failed > 0 { 1 } else { 15 })),
                    None => ("al día", String::new(), Duration::from_secs(cfg.agent.interval_minutes.max(1) * 60)),
                }
            }
            Err(e) => ("error", desd_core::azure::redact(&format!("{e:#}")), AFTER_ERROR),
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
