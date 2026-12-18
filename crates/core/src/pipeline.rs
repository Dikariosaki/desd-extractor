//! Orquestación del escaneo: scanner → conteo de páginas (pool I/O) → SQLite (escritor único).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{never, select, unbounded};

use crate::anomaly::{Anomaly, AnomalyKind};
use crate::config::Config;
use crate::pdf;
use crate::scanner::{self, RootReport, ScanEvent, ScanOptions, ScanRoot};
use crate::store::{FileResult, LocationRow, RunInfo, Store};

/// Estado compartido y legible desde la GUI mientras corre el escaneo.
#[derive(Default)]
pub struct Progress {
    pub dirs: AtomicU64,
    pub boxes: AtomicU64,
    pub files_listed: AtomicU64,
    pub files_done: AtomicU64,
    pub files_cached: AtomicU64,
    pub files_failed: AtomicU64,
    pub bytes_listed: AtomicU64,
    pub errors: AtomicU64,
    log: Mutex<VecDeque<String>>,
    started: Mutex<Option<Instant>>,
}

#[derive(Debug, Clone, Default)]
pub struct ProgressSnapshot {
    pub dirs: u64,
    pub boxes: u64,
    pub files_listed: u64,
    pub files_done: u64,
    pub files_cached: u64,
    pub files_failed: u64,
    pub bytes_listed: u64,
    pub errors: u64,
    pub elapsed: Duration,
    /// Archivos contados por segundo (sin caché).
    pub files_per_sec: f64,
}

impl Progress {
    pub fn log(&self, msg: impl Into<String>) {
        let mut l = self.log.lock().unwrap();
        if l.len() >= 500 {
            l.pop_front();
        }
        l.push_back(format!("[{}] {}", chrono::Local::now().format("%H:%M:%S"), msg.into()));
    }

    pub fn add_error(&self, msg: &str) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        if self.errors.load(Ordering::Relaxed) <= 200 {
            self.log(format!("ERROR {msg}"));
        }
    }

    pub fn recent_log(&self) -> Vec<String> {
        self.log.lock().unwrap().iter().cloned().collect()
    }

    pub fn reset(&self) {
        for a in [&self.dirs, &self.boxes, &self.files_listed, &self.files_done, &self.files_cached, &self.files_failed, &self.bytes_listed, &self.errors] {
            a.store(0, Ordering::Relaxed);
        }
        self.log.lock().unwrap().clear();
        *self.started.lock().unwrap() = Some(Instant::now());
    }

    pub fn snapshot(&self) -> ProgressSnapshot {
        let elapsed = self.started.lock().unwrap().map(|s| s.elapsed()).unwrap_or_default();
        let done = self.files_done.load(Ordering::Relaxed);
        let cached = self.files_cached.load(Ordering::Relaxed);
        let secs = elapsed.as_secs_f64().max(0.001);
        ProgressSnapshot {
            dirs: self.dirs.load(Ordering::Relaxed),
            boxes: self.boxes.load(Ordering::Relaxed),
            files_listed: self.files_listed.load(Ordering::Relaxed),
            files_done: done,
            files_cached: cached,
            files_failed: self.files_failed.load(Ordering::Relaxed),
            bytes_listed: self.bytes_listed.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            elapsed,
            files_per_sec: done.saturating_sub(cached) as f64 / secs,
        }
    }
}

struct PdfJob {
    path: PathBuf,
    loc_path: String,
    size: u64,
    mtime: i64,
}

#[derive(Debug, Clone)]
pub struct ScanSummary {
    pub run: RunInfo,
    pub cancelled: bool,
    pub elapsed: Duration,
    /// Resultado por raíz (recurso de red). Solo las que son `complete()` permiten dar por desaparecido lo que no se vio.
    pub roots: Vec<RootReport>,
}

/// Anomalía de un PDF ya contado: ilegible o con 0 páginas.
fn file_anomaly(r: &FileResult, loc: &HashMap<String, (String, String, String)>) -> Option<Anomaly> {
    let kind = if r.error.is_some() {
        AnomalyKind::PdfIlegible
    } else if r.pages == Some(0) {
        AnomalyKind::PdfSinPaginas
    } else {
        return None;
    };
    let (host, share, user) = loc.get(&r.loc_path).cloned().unwrap_or_default();
    let mut a = Anomaly::new(kind, &host, &share, r.path.clone());
    a.parent = std::path::Path::new(&r.path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    a.user_folder = user;
    a.detail = r.error.clone().unwrap_or_else(|| "el PDF no tiene páginas".to_string());
    a.item_count = 1;
    a.dir_mtime = Some(r.mtime);
    Some(a)
}

fn count_one(job: &PdfJob) -> FileResult {
    let mut r = FileResult {
        path: job.path.to_string_lossy().into_owned(),
        loc_path: job.loc_path.clone(),
        size: job.size,
        mtime: job.mtime,
        pages: None,
        method: None,
        error: None,
    };
    if job.size == 0 {
        r.error = Some("archivo vacío".into());
        return r;
    }
    match pdf::count_pages_path(&job.path) {
        Ok(pc) => {
            r.pages = Some(pc.pages);
            r.method = Some(pc.method.as_str().to_string());
        }
        Err(e) => r.error = Some(format!("{e:#}")),
    }
    r
}

/// Escanea toda la ruta configurada y guarda el resultado en SQLite.
pub fn run_scan(cfg: &Config, cancel: Arc<AtomicBool>, progress: Arc<Progress>) -> Result<ScanSummary> {
    progress.reset();
    let started = Instant::now();
    let roots = cfg.roots();
    if roots.is_empty() {
        anyhow::bail!("falta configurar la ruta de red (servidor y recursos, o una ruta única)");
    }
    let opts = ScanOptions {
        roots: roots.iter().map(|r| ScanRoot { path: r.path.clone(), host: r.host.clone(), share: r.share.clone() }).collect(),
        target_folder: cfg.target_folder.clone(),
        max_depth: cfg.max_depth,
        box_regex: cfg.compiled_box_regex()?,
        threads: cfg.scan_threads,
        anomalies: cfg.anomalies.rules(),
    };
    let detect = opts.anomalies.is_some();
    let mut store = Store::open(std::path::Path::new(&cfg.sqlite_path))?;
    let run_id = store.begin_run()?;
    let cache = store.load_cache().context("leyendo caché")?;
    let names: Vec<String> = roots.iter().map(|r| r.path.display().to_string()).collect();
    progress.log(format!("Escaneo #{run_id} en {} ruta(s): {} (caché: {} archivos)", roots.len(), names.join(", "), cache.len()));

    let (scan_tx, scan_rx) = unbounded::<ScanEvent>();
    let (job_tx, job_rx) = unbounded::<PdfJob>();
    let (res_tx, res_rx) = unbounded::<FileResult>();
    let pdf_threads = cfg.pdf_threads.max(1);

    let mut scan_err: Option<anyhow::Error> = None;
    let mut db_err: Option<anyhow::Error> = None;
    let mut root_reports: Vec<RootReport> = Vec::new();
    let mut anoms: Vec<Anomaly> = Vec::new();
    let mut loc_info: HashMap<String, (String, String, String)> = HashMap::new();
    let mut key_paths: HashMap<String, Vec<String>> = HashMap::new();

    std::thread::scope(|s| {
        // Escáner de red
        let scan_handle = {
            let (opts, cancel, progress) = (&opts, &*cancel, &*progress);
            s.spawn(move || scanner::scan(opts, cancel, progress, &scan_tx))
        };
        // Pool de conteo (I/O-bound: muchos hilos)
        for _ in 0..pdf_threads {
            let (job_rx, res_tx) = (job_rx.clone(), res_tx.clone());
            let (cancel, progress) = (&*cancel, &*progress);
            s.spawn(move || {
                for job in job_rx {
                    if cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    let r = count_one(&job);
                    let _ = res_tx.send(r);
                    let _ = progress;
                }
            });
        }
        drop(job_rx);
        drop(res_tx);

        // Coordinador + escritor único de SQLite
        let mut job_tx = Some(job_tx);
        let mut scan_rx = scan_rx;
        let mut files_batch: Vec<FileResult> = Vec::new();
        let mut loc_batch: Vec<LocationRow> = Vec::new();
        let mut last_flush = Instant::now();

        let flush = |store: &mut Store, files: &mut Vec<FileResult>, locs: &mut Vec<LocationRow>| -> Result<()> {
            if !locs.is_empty() {
                store.write_locations(run_id, locs)?;
                locs.clear();
            }
            if !files.is_empty() {
                store.write_files(run_id, files)?;
                files.clear();
            }
            Ok(())
        };

        loop {
            select! {
                recv(scan_rx) -> msg => match msg {
                    Ok(ScanEvent::Box(fb)) => {
                        progress.boxes.fetch_add(1, Ordering::Relaxed);
                        progress.files_listed.fetch_add(fb.files.len() as u64, Ordering::Relaxed);
                        let loc_path = fb.path.to_string_lossy().into_owned();
                        if detect {
                            loc_info.insert(loc_path.clone(), (fb.host.clone(), fb.share.clone(), fb.user.clone()));
                            key_paths.entry(fb.key.clone()).or_default().push(loc_path.clone());
                        }
                        loc_batch.push(LocationRow {
                            path: loc_path.clone(),
                            box_key: fb.key.clone(),
                            box_name: fb.name.clone(),
                            user: fb.user.clone(),
                            host: fb.host.clone(),
                            share: fb.share.clone(),
                            mtime: fb.mtime,
                        });
                        for f in fb.files {
                            progress.bytes_listed.fetch_add(f.size, Ordering::Relaxed);
                            let p = f.path.to_string_lossy().into_owned();
                            match cache.get(&p) {
                                Some(&(size, mtime, pages)) if size == f.size && mtime == f.mtime => {
                                    progress.files_cached.fetch_add(1, Ordering::Relaxed);
                                    progress.files_done.fetch_add(1, Ordering::Relaxed);
                                    let fr = FileResult { path: p, loc_path: loc_path.clone(), size, mtime, pages: Some(pages), method: Some("cache".into()), error: None };
                                    if detect {
                                        anoms.extend(file_anomaly(&fr, &loc_info));
                                    }
                                    files_batch.push(fr);
                                }
                                _ => {
                                    if let Some(tx) = &job_tx {
                                        let _ = tx.send(PdfJob { path: f.path, loc_path: loc_path.clone(), size: f.size, mtime: f.mtime });
                                    }
                                }
                            }
                        }
                    }
                    Ok(ScanEvent::Anomaly(a)) => anoms.push(a),
                    Ok(ScanEvent::Error(_)) => {}
                    Err(_) => {
                        scan_rx = never();
                        job_tx = None; // sin más trabajos: los workers terminan al vaciar la cola
                    }
                },
                recv(res_rx) -> msg => match msg {
                    Ok(r) => {
                        progress.files_done.fetch_add(1, Ordering::Relaxed);
                        if let Some(e) = &r.error {
                            progress.files_failed.fetch_add(1, Ordering::Relaxed);
                            progress.add_error(&format!("{}: {e}", r.path));
                        }
                        if detect {
                            anoms.extend(file_anomaly(&r, &loc_info));
                        }
                        files_batch.push(r);
                    }
                    Err(_) => break,
                },
                default(Duration::from_millis(250)) => {}
            }
            if files_batch.len() >= 1000 || (last_flush.elapsed() > Duration::from_secs(1) && (!files_batch.is_empty() || !loc_batch.is_empty())) {
                if let Err(e) = flush(&mut store, &mut files_batch, &mut loc_batch) {
                    db_err = Some(e);
                    cancel.store(true, Ordering::Relaxed);
                }
                last_flush = Instant::now();
            }
        }
        if let Err(e) = flush(&mut store, &mut files_batch, &mut loc_batch) {
            db_err = Some(e);
        }
        match scan_handle.join() {
            Ok(Err(e)) => scan_err = Some(e),
            Err(_) => scan_err = Some(anyhow::anyhow!("el escáner terminó de forma inesperada")),
            Ok(Ok(reports)) => root_reports = reports,
        }
    });

    if let Some(e) = db_err {
        return Err(e.context("escribiendo en SQLite"));
    }
    if let Some(e) = scan_err {
        store.finish_run(run_id, false)?;
        return Err(e);
    }
    let cancelled = cancel.load(Ordering::Relaxed);
    if detect {
        for (key, paths) in key_paths.iter().filter(|(_, p)| p.len() > 1) {
            for p in paths {
                let (host, share, user) = loc_info.get(p).cloned().unwrap_or_default();
                let mut a = Anomaly::new(AnomalyKind::CajaDuplicada, &host, &share, p.clone());
                a.parent = std::path::Path::new(p).parent().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
                a.user_folder = user;
                a.detail = format!("la caja {key} existe en {} ubicaciones", paths.len());
                a.item_count = paths.len() as u32;
                anoms.push(a);
            }
        }
        let resolve: Vec<(String, String)> =
            if cancelled { Vec::new() } else { root_reports.iter().filter(|r| r.complete()).map(|r| (r.host.clone(), r.share.clone())).collect() };
        let (added, resolved) = store.save_anomalies(run_id, &anoms, &resolve)?;
        progress.log(format!("Anomalías: {} vistas, {added} nuevas, {resolved} resueltas", anoms.len()));
    }
    let run = store.finish_run(run_id, !cancelled)?;
    progress.log(if cancelled {
        "Escaneo cancelado (los archivos ya contados quedan en caché)".to_string()
    } else {
        format!("Escaneo completo: {} cajas, {} PDFs, {} páginas, {} con error", run.boxes, run.files, run.pages, run.errors)
    });
    for r in root_reports.iter().filter(|r| !r.complete()) {
        progress.log(format!(
            "ATENCIÓN {}: {}",
            r.label(),
            r.error.clone().unwrap_or_else(|| format!("{} error(es) al enumerar; escaneo parcial", r.enum_errors))
        ));
    }
    Ok(ScanSummary { run, cancelled, elapsed: started.elapsed(), roots: root_reports })
}

/// Agrupa cajas por clave (utilidad para informes).
pub fn group_by_key<T, F: Fn(&T) -> String>(items: &[T], key: F) -> HashMap<String, Vec<&T>> {
    let mut m: HashMap<String, Vec<&T>> = HashMap::new();
    for i in items {
        m.entry(key(i)).or_default().push(i);
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn pdf_bytes(pages: u32) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offs = vec![out.len()];
        out.extend(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        offs.push(out.len());
        let kids: String = (0..pages).map(|i| format!("{} 0 R ", 3 + i)).collect();
        out.extend(format!("2 0 obj\n<< /Type /Pages /Kids [{kids}] /Count {pages} >>\nendobj\n").as_bytes());
        for i in 0..pages {
            offs.push(out.len());
            out.extend(format!("{} 0 obj\n<< /Type /Page /Parent 2 0 R >>\nendobj\n", 3 + i).as_bytes());
        }
        let x = out.len();
        out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", offs.len() + 1).as_bytes());
        for o in &offs {
            out.extend(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{x}\n%%EOF\n", offs.len() + 1).as_bytes());
        out
    }

    #[test]
    fn escaneo_completo_y_reescaneo_incremental() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("red");
        let b1 = root.join("alice/PGNDDHH/N2205");
        let b2 = root.join("bob/PGNDDHH/N3000");
        fs::create_dir_all(&b1).unwrap();
        fs::create_dir_all(&b2).unwrap();
        fs::write(b1.join("a.pdf"), pdf_bytes(3)).unwrap();
        fs::write(b1.join("b.pdf"), pdf_bytes(5)).unwrap();
        fs::write(b1.join("roto.pdf"), b"no es un pdf, relleno suficiente para pasar el minimo").unwrap();
        fs::write(b2.join("c.pdf"), pdf_bytes(7)).unwrap();

        let mut cfg = Config::default();
        cfg.network_root = root.to_string_lossy().into_owned();
        cfg.sqlite_path = d.path().join("t.db").to_string_lossy().into_owned();
        cfg.pdf_threads = 4;
        cfg.scan_threads = 2;

        let progress = Arc::new(Progress::default());
        let s1 = run_scan(&cfg, Arc::new(AtomicBool::new(false)), progress.clone()).unwrap();
        assert!(!s1.cancelled);
        assert_eq!((s1.run.boxes, s1.run.files, s1.run.pages, s1.run.errors), (2, 4, 15, 1));
        assert_eq!(progress.snapshot().files_cached, 0);

        let store = Store::open(std::path::Path::new(&cfg.sqlite_path)).unwrap();
        let boxes = store.list_boxes().unwrap();
        let n2205 = boxes.iter().find(|b| b.box_key == "N2205").unwrap();
        assert_eq!((n2205.files_count, n2205.pages_total, n2205.error_files), (3, 8, 1));
        let an = store.list_anomalies().unwrap();
        assert_eq!(an.len(), 1, "{an:?}");
        assert!(an[0].kind == "PDF_ILEGIBLE" && an[0].path.ends_with("roto.pdf") && an[0].active());
        drop(store);

        // Segundo escaneo: todo lo contable sale de la caché; el roto se reintenta.
        fs::remove_file(b2.join("c.pdf")).unwrap();
        fs::write(b2.join("d.pdf"), pdf_bytes(2)).unwrap();
        let progress2 = Arc::new(Progress::default());
        let s2 = run_scan(&cfg, Arc::new(AtomicBool::new(false)), progress2.clone()).unwrap();
        assert_eq!((s2.run.boxes, s2.run.files, s2.run.pages), (2, 4, 10));
        assert_eq!(progress2.snapshot().files_cached, 2);
    }

    #[test]
    fn escaneo_de_varios_recursos_guarda_recurso_y_fecha_de_caja() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("srv");
        let g1 = host.join("digitalizacion_g1/ana/PGNDDHH/N1000");
        let g2 = host.join("digitalizacion_g2/luis/PGNDDHH/N2000");
        fs::create_dir_all(&g1).unwrap();
        fs::create_dir_all(&g2).unwrap();
        fs::write(g1.join("a.pdf"), pdf_bytes(4)).unwrap();
        fs::write(g2.join("b.pdf"), pdf_bytes(6)).unwrap();

        let mut cfg = Config::default();
        cfg.network_host = host.to_string_lossy().into_owned();
        cfg.shares = vec!["digitalizacion_g1".into(), "digitalizacion_g2".into(), "digitalizacion_g3".into()]; // g3 no existe
        cfg.sqlite_path = d.path().join("t.db").to_string_lossy().into_owned();
        cfg.pdf_threads = 2;
        cfg.scan_threads = 2;

        let s = run_scan(&cfg, Arc::new(AtomicBool::new(false)), Arc::new(Progress::default())).unwrap();
        assert_eq!((s.run.boxes, s.run.files, s.run.pages), (2, 2, 10));
        assert_eq!(s.roots.len(), 3);
        assert_eq!(s.roots.iter().filter(|r| r.complete()).count(), 2);
        let store = Store::open(std::path::Path::new(&cfg.sqlite_path)).unwrap();
        let boxes = store.list_boxes().unwrap();
        let shares: Vec<_> = boxes.iter().map(|b| (b.box_key.as_str(), b.share.as_str())).collect();
        assert_eq!(shares, vec![("N1000", "digitalizacion_g1"), ("N2000", "digitalizacion_g2")]);
        let mt: Option<i64> = store.conn.query_row("SELECT box_mtime FROM locations WHERE box_key='N1000'", [], |r| r.get(0)).unwrap();
        assert!(mt.is_some_and(|m| m > 0));
    }
}

