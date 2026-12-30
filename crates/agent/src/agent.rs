//! Bucle del agente: registro en archivo, estado en `status.json` y ciclo escanear → subir con reintentos.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Result;
use desd_core::config::{agent_dir, Config};
use desd_core::nas::run_cycle;
use desd_core::pipeline::Progress;
use desd_core::sqlserver::SqlClient;
use serde::Serialize;

use desd_core::cred;

// ───────────────────────── registro ─────────────────────────

const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
const LOG_KEEP: usize = 3;

struct LogFile {
    path: PathBuf,
    echo: bool,
}

static LOG: OnceLock<Mutex<LogFile>> = OnceLock::new();

pub fn logs_dir() -> PathBuf {
    agent_dir().join("logs")
}

/// `echo` = además imprime por consola (modo `run`).
pub fn init_log(echo: bool) {
    let _ = std::fs::create_dir_all(logs_dir());
    let _ = LOG.set(Mutex::new(LogFile { path: logs_dir().join("agent.log"), echo }));
}

fn rotate(path: &Path) {
    for i in (1..LOG_KEEP).rev() {
        let from = path.with_file_name(format!("agent.{i}.log"));
        let to = path.with_file_name(format!("agent.{}.log", i + 1));
        let _ = std::fs::rename(&from, &to);
    }
    let _ = std::fs::rename(path, path.with_file_name("agent.1.log"));
}

pub fn log(level: &str, msg: impl AsRef<str>) {
    let line = format!("{} [{level}] {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg.as_ref());
    if let Some(l) = LOG.get() {
        let l = l.lock().unwrap();
        if l.echo {
            eprintln!("{line}");
        }
        if std::fs::metadata(&l.path).is_ok_and(|m| m.len() > LOG_MAX_BYTES) {
            rotate(&l.path);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&l.path) {
            let _ = writeln!(f, "{line}");
        }
    } else {
        eprintln!("{line}");
    }
}

// ───────────────────────── estado ─────────────────────────

#[derive(Serialize, Default, Clone)]
pub struct RootStatus {
    pub label: String,
    pub complete: bool,
    pub error: Option<String>,
}

#[derive(Serialize, Default, Clone)]
pub struct Status {
    pub version: String,
    pub pid: u32,
    /// `iniciando`, `escaneando`, `en espera`, `error`, `detenido`.
    pub state: String,
    pub started_at: String,
    pub last_start: Option<String>,
    pub last_end: Option<String>,
    pub last_ok: Option<bool>,
    pub last_error: Option<String>,
    pub duration_secs: Option<f64>,
    pub next_run: Option<String>,
    pub boxes: i64,
    pub files: i64,
    pub pages: i64,
    pub boxes_upserted: usize,
    pub files_upserted: usize,
    pub files_deactivated: usize,
    pub boxes_deactivated: usize,
    pub recent_skipped: usize,
    pub warnings: Vec<String>,
    pub roots: Vec<RootStatus>,
    /// Anomalías de estructura activas por tipo (código → cantidad).
    pub anomalies: std::collections::BTreeMap<String, u32>,
}

pub fn status_path() -> PathBuf {
    agent_dir().join("status.json")
}

pub fn write_status(s: &Status) {
    let _ = std::fs::create_dir_all(agent_dir());
    let tmp = status_path().with_extension("json.tmp");
    if let Ok(text) = serde_json::to_string_pretty(s) {
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, status_path());
        }
    }
}

fn now_str() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

// ───────────────────────── ciclo y bucle ─────────────────────────

/// Espera tras un error: 1, 2, 4, 8, 16 y como máximo 30 minutos.
pub fn backoff(consecutive_errors: u32) -> Duration {
    let minutes = (1u64 << consecutive_errors.saturating_sub(1).min(5)).min(30);
    Duration::from_secs(minutes * 60)
}

/// Un ciclo: recarga la configuración, se conecta a SQL Server, escanea y sube las diferencias.
pub fn cycle(cfg_path: &Path, stop: &Arc<AtomicBool>, status: &mut Status) -> Result<Config> {
    let cfg = Config::load(cfg_path)?;
    let creds = cred::load(&cfg.sql.user)?;
    let mut db = SqlClient::connect(&cfg.sql, &creds)?;
    let progress = Arc::new(Progress::default());
    let rep = run_cycle(&cfg, stop.clone(), progress.clone(), &mut db)?;

    // Totales de lo vigente en NAS_BOX / NAS_FILE (todas las cajas de todos los recursos, también las repetidas).
    let store = desd_core::store::Store::open(Path::new(&cfg.sqlite_path))?;
    (status.boxes, status.files) = store.nas_sync_counts()?;
    status.pages = store.nas_sync_pages()?;
    status.boxes_upserted = rep.sync.boxes_upserted;
    status.files_upserted = rep.sync.files_upserted;
    status.files_deactivated = rep.sync.files_deactivated;
    status.boxes_deactivated = rep.sync.boxes_deactivated;
    status.recent_skipped = rep.sync.recent_skipped;
    status.warnings = rep.sync.warnings.clone();
    status.roots = rep.scan.roots.iter().map(|r| RootStatus { label: r.label(), complete: r.complete(), error: r.error.clone() }).collect();
    status.anomalies = store.anomaly_counts()?.into_iter().collect();
    let total_anomalies: u32 = status.anomalies.values().sum();
    if total_anomalies > 0 {
        log("INFO", format!("anomalías de estructura activas: {total_anomalies} ({})", status.anomalies.iter().map(|(k, n)| format!("{k}={n}")).collect::<Vec<_>>().join(", ")));
    }
    for w in &rep.sync.warnings {
        log("WARN", w);
    }
    log(
        "INFO",
        format!(
            "ciclo completo en {:.1} s: {} cajas, {} PDFs, {} páginas vigentes · subido: {} cajas y {} archivos nuevos/cambiados, {} archivos y {} cajas desactivados, {} recientes pospuestos",
            rep.scan.elapsed.as_secs_f64(),
            status.boxes,
            status.files,
            status.pages,
            rep.sync.boxes_upserted,
            rep.sync.files_upserted,
            rep.sync.files_deactivated,
            rep.sync.boxes_deactivated,
            rep.sync.recent_skipped
        ),
    );
    Ok(cfg)
}

/// Duerme `d` comprobando cada segundo si hay que parar. `true` si se pidió parar.
fn sleep_or_stop(d: Duration, stop: &AtomicBool) -> bool {
    let mut left = d;
    while left > Duration::ZERO {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        let step = left.min(Duration::from_secs(1));
        std::thread::sleep(step);
        left -= step;
    }
    stop.load(Ordering::Relaxed)
}

/// Tomado mientras dura un ciclo; `true` = el último terminó bien y `NAS_FILE` está completa.
pub static NAS_SYNC: std::sync::Mutex<bool> = std::sync::Mutex::new(false);

/// Bucle principal. Con `once` hace un único ciclo y devuelve su resultado.
pub fn run_loop(cfg_path: &Path, stop: Arc<AtomicBool>, once: bool) -> Result<()> {
    let mut status = Status { version: env!("CARGO_PKG_VERSION").into(), pid: std::process::id(), state: "iniciando".into(), started_at: now_str(), ..Default::default() };
    write_status(&status);
    log("INFO", format!("agente iniciado (pid {}), configuración {}", status.pid, cfg_path.display()));
    if !once {
        crate::uploader::spawn(cfg_path.to_path_buf(), stop.clone());
    }
    let mut errors = 0u32;
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        // Actualización pendiente (la deja la aplicación, ya verificada): se verifica otra vez, se reemplaza el
        // propio .exe y se termina con error para que Windows reinicie el servicio con la versión nueva.
        if !once {
            let own = std::env::current_exe()?;
            match desd_core::update::apply_pending_for_agent(&own, &desd_core::update::current_version()) {
                Ok(Some(v)) => {
                    log("INFO", format!("actualizado a la versión {v}; el servicio se reinicia"));
                    status.state = "actualizado".into();
                    write_status(&status);
                    anyhow::bail!("actualizado a la versión {v}; reinicio necesario");
                }
                Ok(None) => {}
                Err(e) => log("WARN", format!("actualización pendiente rechazada: {e:#}")),
            }
        }
        status.state = "escaneando".into();
        status.last_start = Some(now_str());
        status.next_run = None;
        write_status(&status);
        let t0 = std::time::Instant::now();
        let result = {
            let mut synced = NAS_SYNC.lock().unwrap_or_else(|e| e.into_inner());
            *synced = false;
            let result = cycle(cfg_path, &stop, &mut status);
            *synced = result.is_ok();
            result
        };
        status.duration_secs = Some(t0.elapsed().as_secs_f64());
        status.last_end = Some(now_str());

        let wait = match &result {
            Ok(cfg) => {
                errors = 0;
                status.last_ok = Some(true);
                status.last_error = None;
                status.state = "en espera".into();
                Duration::from_secs(cfg.agent.interval_minutes.max(1) * 60)
            }
            Err(e) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                errors += 1;
                let msg = format!("{e:#}");
                log("ERROR", format!("ciclo fallido ({errors} seguidos): {msg}"));
                status.last_ok = Some(false);
                status.last_error = Some(msg);
                status.state = "error".into();
                backoff(errors)
            }
        };
        if once {
            write_status(&status);
            return result.map(|_| ());
        }
        status.next_run = Some((chrono::Local::now() + chrono::Duration::from_std(wait).unwrap_or_default()).format("%Y-%m-%d %H:%M:%S").to_string());
        write_status(&status);
        if sleep_or_stop(wait, &stop) {
            break;
        }
    }
    status.state = "detenido".into();
    status.next_run = None;
    write_status(&status);
    log("INFO", "agente detenido");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_espera_tras_errores_crece_hasta_30_minutos() {
        let m: Vec<u64> = (1..=8).map(|n| backoff(n).as_secs() / 60).collect();
        assert_eq!(m, vec![1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    fn el_estado_se_serializa() {
        let s = Status { state: "en espera".into(), roots: vec![RootStatus { label: "a".into(), complete: true, error: None }], ..Default::default() };
        let t = serde_json::to_string(&s).unwrap();
        assert!(t.contains("\"state\":\"en espera\"") && t.contains("\"complete\":true"));
    }
}
