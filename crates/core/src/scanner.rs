//! Escáner paralelo de la red: encuentra las carpetas de caja dentro de `target_folder` en una o varias raíces
//! (p. ej. los recursos `digitalizacion_g1..g4` de un mismo servidor) y lista los PDFs de cada caja (recursivamente).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use anyhow::{bail, Result};
use crossbeam_channel::{unbounded, Sender};
use regex::Regex;

use crate::anomaly::{classify_non_box, target_like, Anomaly, AnomalyKind, AnomalyRules};
use crate::normalize_box;
use crate::pipeline::Progress;

/// Una raíz a escanear: ruta completa + servidor y recurso (para etiquetar los resultados).
#[derive(Debug, Clone)]
pub struct ScanRoot {
    pub path: PathBuf,
    pub host: String,
    pub share: String,
}

#[derive(Clone)]
pub struct ScanOptions {
    pub roots: Vec<ScanRoot>,
    /// Vacío = las cajas cuelgan directamente de la raíz.
    pub target_folder: String,
    pub max_depth: usize,
    pub box_regex: Regex,
    pub threads: usize,
    /// `Some` = además de las cajas, detecta lo que se sale de la estructura esperada.
    pub anomalies: Option<AnomalyRules>,
}

#[derive(Debug, Clone)]
pub struct PdfFile {
    pub path: PathBuf,
    pub size: u64,
    pub mtime: i64,
}

#[derive(Debug, Clone)]
pub struct FoundBox {
    pub name: String,
    pub key: String,
    pub path: PathBuf,
    pub user: String,
    pub host: String,
    pub share: String,
    /// Fecha de modificación de la carpeta de la caja (segundos Unix UTC).
    pub mtime: Option<i64>,
    pub files: Vec<PdfFile>,
}

pub enum ScanEvent {
    Box(FoundBox),
    Anomaly(Anomaly),
    Error(String),
}

/// Resultado del escaneo de una raíz.
#[derive(Debug, Clone)]
pub struct RootReport {
    pub host: String,
    pub share: String,
    pub accessible: bool,
    pub error: Option<String>,
    /// Errores al enumerar carpetas/archivos de esta raíz.
    pub enum_errors: u64,
}

impl RootReport {
    /// Escaneada por completo: accesible y sin errores de enumeración (la cancelación la valora quien llama).
    pub fn complete(&self) -> bool {
        self.accessible && self.enum_errors == 0
    }
    pub fn label(&self) -> String {
        if self.host.is_empty() {
            self.share.clone()
        } else {
            format!("{}\\{}", self.host, self.share)
        }
    }
}

enum Task {
    Dir { root: usize, path: PathBuf, depth: usize, user: String, in_target: bool },
    Box { root: usize, path: PathBuf, name: String, user: String, mtime: Option<i64> },
    Stop,
}

/// Estado de una carpeta de usuario (primer nivel bajo el recurso), para detectar las que no tienen carpeta objetivo.
struct UserInfo {
    path: PathBuf,
    has_target: bool,
    listed: bool,
    empty: bool,
}

struct Ctx<'a> {
    opts: &'a ScanOptions,
    users: Mutex<HashMap<(usize, String), UserInfo>>,
    target_low: String,
    cancel: &'a AtomicBool,
    progress: &'a Progress,
    tx: &'a Sender<ScanEvent>,
    tasks: Sender<Task>,
    pending: &'a AtomicUsize,
    root_errors: Vec<AtomicU64>,
}

impl Ctx<'_> {
    fn push(&self, t: Task) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        let _ = self.tasks.send(t);
    }
    fn err(&self, root: usize, msg: String) {
        self.root_errors[root].fetch_add(1, Ordering::Relaxed);
        self.progress.add_error(&msg);
        let _ = self.tx.send(ScanEvent::Error(msg));
    }

    #[allow(clippy::too_many_arguments)]
    fn raise(&self, root: usize, kind: AnomalyKind, path: &Path, user: &str, detail: String, suggestion: String, items: u32) {
        let r = &self.opts.roots[root];
        let mut a = Anomaly::new(kind, &r.host, &r.share, path.to_string_lossy());
        a.parent = path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        a.user_folder = user.to_string();
        a.detail = detail;
        a.suggestion = suggestion;
        a.item_count = items;
        a.dir_mtime = std::fs::metadata(path).ok().and_then(|m| mtime_secs(&m));
        let _ = self.tx.send(ScanEvent::Anomaly(a));
    }

    fn with_user(&self, root: usize, user: &str, f: impl FnOnce(&mut UserInfo)) {
        if let Some(u) = self.users.lock().unwrap().get_mut(&(root, user.to_string())) {
            f(u);
        }
    }
}

fn is_pdf_name(name: &str) -> bool {
    name.len() > 4 && name[name.len() - 4..].eq_ignore_ascii_case(".pdf")
}

/// Cuenta los PDFs debajo de una carpeta sospechosa (con tope de entradas para no recorrer árboles enormes).
fn count_pdfs(root: &Path, cap: usize) -> u32 {
    let mut stack = vec![root.to_path_buf()];
    let (mut seen, mut pdfs) = (0usize, 0u32);
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            seen += 1;
            if seen >= cap {
                return pdfs;
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file() && is_pdf_name(&e.file_name().to_string_lossy()) {
                pdfs += 1;
            }
        }
    }
    pdfs
}

fn skip_name(name: &str) -> bool {
    name.starts_with('.') || name.starts_with('$') || name.starts_with("~$")
}

fn mtime_secs(m: &std::fs::Metadata) -> Option<i64> {
    m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64)
}

/// Escanea todas las raíces a la vez con un único pool de hilos. Una raíz caída no detiene a las demás:
/// se informa en su `RootReport`. Solo falla si ninguna raíz es accesible.
pub fn scan(opts: &ScanOptions, cancel: &AtomicBool, progress: &Progress, tx: &Sender<ScanEvent>) -> Result<Vec<RootReport>> {
    if opts.roots.is_empty() {
        bail!("no hay rutas de red configuradas");
    }
    let mut reports: Vec<RootReport> = Vec::new();
    for r in &opts.roots {
        let (accessible, error) = match std::fs::metadata(&r.path) {
            Ok(m) if m.is_dir() => (true, None),
            Ok(_) => (false, Some(format!("la ruta no es una carpeta: {}", r.path.display()))),
            Err(e) => (false, Some(format!("la ruta de red no es accesible ({}): {e}", r.path.display()))),
        };
        reports.push(RootReport { host: r.host.clone(), share: r.share.clone(), accessible, error, enum_errors: 0 });
    }
    if reports.iter().all(|r| !r.accessible) {
        let msgs: Vec<String> = reports.iter().filter_map(|r| r.error.clone()).collect();
        bail!("{}", msgs.join(" | "));
    }

    let threads = opts.threads.max(1);
    let (task_tx, task_rx) = unbounded::<Task>();
    let pending = AtomicUsize::new(0);
    let ctx = Ctx {
        opts,
        users: Mutex::new(HashMap::new()),
        target_low: opts.target_folder.trim().to_lowercase(),
        cancel,
        progress,
        tx,
        tasks: task_tx,
        pending: &pending,
        root_errors: (0..opts.roots.len()).map(|_| AtomicU64::new(0)).collect(),
    };
    for (i, rep) in reports.iter().enumerate() {
        if let Some(msg) = &rep.error {
            progress.add_error(msg);
            let _ = tx.send(ScanEvent::Error(msg.clone()));
        } else {
            ctx.push(Task::Dir { root: i, path: opts.roots[i].path.clone(), depth: 0, user: String::new(), in_target: ctx.target_low.is_empty() });
        }
    }

    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx = task_rx.clone();
            let ctx = &ctx;
            s.spawn(move || {
                while let Ok(task) = rx.recv() {
                    match task {
                        Task::Stop => break,
                        t => {
                            if !ctx.cancel.load(Ordering::Relaxed) {
                                process(ctx, t);
                            }
                            if ctx.pending.fetch_sub(1, Ordering::SeqCst) == 1 {
                                for _ in 0..threads {
                                    let _ = ctx.tasks.send(Task::Stop);
                                }
                            }
                        }
                    }
                }
            });
        }
    });
    for (i, rep) in reports.iter_mut().enumerate() {
        rep.enum_errors = ctx.root_errors[i].load(Ordering::Relaxed);
    }
    if opts.anomalies.is_some() && !cancel.load(Ordering::Relaxed) {
        let users = ctx.users.lock().unwrap();
        let mut missing: Vec<_> = users.iter().filter(|(_, u)| u.listed && !u.empty && !u.has_target).collect();
        missing.sort_by(|a, b| a.1.path.cmp(&b.1.path));
        for ((root, user), u) in missing {
            let detail = format!("no se encontró la carpeta {} (se busca hasta el nivel {})", opts.target_folder.trim(), opts.max_depth);
            ctx.raise(*root, AnomalyKind::SinPgnddhh, &u.path, user, detail, String::new(), 0);
        }
    }
    Ok(reports)
}

fn process(ctx: &Ctx<'_>, task: Task) {
    match task {
        Task::Dir { root, path, depth, user, in_target } => process_dir(ctx, root, &path, depth, &user, in_target),
        Task::Box { root, path, name, user, mtime } => process_box(ctx, root, path, name, user, mtime),
        Task::Stop => {}
    }
}

fn process_dir(ctx: &Ctx<'_>, root: usize, path: &Path, depth: usize, user: &str, in_target: bool) {
    ctx.progress.dirs.fetch_add(1, Ordering::Relaxed);
    let rd = match std::fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => return ctx.err(root, format!("{}: {e}", path.display())),
    };
    let rules = ctx.opts.anomalies.as_ref();
    let track_users = rules.is_some() && !ctx.target_low.is_empty();
    let (mut entries, mut had_err, mut loose_pdfs) = (0u32, false, 0u32);
    for entry in rd {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                had_err = true;
                ctx.err(root, format!("{}: {e}", path.display()));
                continue;
            }
        };
        entries += 1;
        let is_dir = match entry.file_type() {
            Ok(t) => t.is_dir(),
            Err(_) => false,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_dir {
            if rules.is_some() && !skip_name(&name) && is_pdf_name(&name) {
                loose_pdfs += 1;
            }
            continue;
        }
        if skip_name(&name) {
            continue;
        }
        let child_user = if depth == 0 { name.clone() } else { user.to_string() };
        if in_target {
            if ctx.opts.box_regex.is_match(&name) {
                // En Windows los metadatos salen del propio listado del directorio: no cuesta otra ida y vuelta.
                let mtime = entry.metadata().ok().and_then(|m| mtime_secs(&m));
                if rules.is_some() && name.chars().next().is_some_and(|c| c.is_lowercase()) {
                    ctx.raise(root, AnomalyKind::NombreMayusculas, &entry.path(), &child_user, "la letra de la caja está en minúscula".into(), normalize_box(&name), 0);
                }
                ctx.push(Task::Box { root, path: entry.path(), name, user: child_user, mtime });
            } else if let Some(r) = rules {
                let (kind, suggestion) = classify_non_box(&name, &ctx.opts.box_regex);
                let pdfs = count_pdfs(&entry.path(), r.count_cap);
                let detail = if kind == AnomalyKind::CajaNombreMal {
                    "el nombre no cumple el patrón de caja; sus PDFs no se cuentan".to_string()
                } else {
                    "carpeta que no es una caja; sus PDFs no se cuentan".to_string()
                };
                ctx.raise(root, kind, &entry.path(), &child_user, detail, suggestion, pdfs);
            }
        } else if name.to_lowercase() == ctx.target_low {
            if let Some(r) = rules {
                if depth > 0 {
                    ctx.with_user(root, &child_user, |u| u.has_target = true);
                }
                if name != ctx.opts.target_folder.trim() {
                    ctx.raise(root, AnomalyKind::NombreMayusculas, &entry.path(), &child_user, "la carpeta objetivo tiene otra capitalización".into(), ctx.opts.target_folder.trim().to_string(), 0);
                }
                if depth != r.expected_target_depth {
                    let msg = if depth > r.expected_target_depth {
                        format!("la carpeta está {} nivel(es) más profunda de lo esperado", depth - r.expected_target_depth)
                    } else {
                        "falta el nivel de la carpeta de usuario".to_string()
                    };
                    ctx.raise(root, AnomalyKind::NivelExtra, &entry.path(), &child_user, msg, String::new(), 0);
                }
            }
            ctx.push(Task::Dir { root, path: entry.path(), depth: depth + 1, user: child_user, in_target: true });
        } else if let Some(r) = rules.filter(|r| target_like(&name, &ctx.opts.target_folder, r.fuzzy_distance)) {
            if depth > 0 {
                ctx.with_user(root, &child_user, |u| u.has_target = true);
            }
            let pdfs = count_pdfs(&entry.path(), r.count_cap);
            let detail = format!("se esperaba «{}»; sus cajas y PDFs no se cuentan", ctx.opts.target_folder.trim());
            ctx.raise(root, AnomalyKind::NombrePgnddhhMal, &entry.path(), &child_user, detail, ctx.opts.target_folder.trim().to_string(), pdfs);
        } else {
            if track_users && depth == 0 {
                ctx.users.lock().unwrap().insert((root, name.clone()), UserInfo { path: entry.path(), has_target: false, listed: false, empty: false });
            }
            if depth < ctx.opts.max_depth {
                ctx.push(Task::Dir { root, path: entry.path(), depth: depth + 1, user: child_user, in_target: false });
            }
        }
    }
    if rules.is_some() {
        let empty = entries == 0 && !had_err;
        if track_users && depth == 1 && !in_target {
            ctx.with_user(root, user, |u| {
                u.listed = true;
                u.empty = empty;
            });
        }
        if empty && depth > 0 {
            let detail = if in_target { "la carpeta objetivo está vacía" } else { "carpeta sin ninguna entrada" };
            ctx.raise(root, AnomalyKind::CarpetaVacia, path, user, detail.into(), String::new(), 0);
        }
        if loose_pdfs > 0 {
            ctx.raise(root, AnomalyKind::PdfSuelto, path, user, format!("{loose_pdfs} PDF(s) directamente en esta carpeta, fuera de una caja"), String::new(), loose_pdfs);
        }
    }
}

fn process_box(ctx: &Ctx<'_>, root: usize, path: PathBuf, name: String, user: String, mtime: Option<i64>) {
    let mut files = Vec::new();
    let rules = ctx.opts.anomalies.as_ref();
    // Cada pila lleva el índice de la subcarpeta de primer nivel de la caja a la que pertenece (None = la propia caja).
    let mut stack: Vec<(PathBuf, Option<usize>)> = vec![(path.clone(), None)];
    // Subcarpetas de primer nivel: (ruta, PDFs debajo, entradas debajo).
    let mut subs: Vec<(PathBuf, u32, u32)> = Vec::new();
    let mut empty_dirs: Vec<PathBuf> = Vec::new();
    let (mut others, mut other_names) = (0u32, Vec::<String>::new());
    while let Some((dir, top)) = stack.pop() {
        if ctx.cancel.load(Ordering::Relaxed) {
            return;
        }
        ctx.progress.dirs.fetch_add(1, Ordering::Relaxed);
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                ctx.err(root, format!("{}: {e}", dir.display()));
                continue;
            }
        };
        let (mut n_entries, mut had_err) = (0u32, false);
        for entry in rd {
            let Ok(entry) = entry else {
                had_err = true;
                continue;
            };
            n_entries += 1;
            let fname = entry.file_name();
            let fname_s = fname.to_string_lossy();
            if skip_name(&fname_s) {
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                let sub = top.or_else(|| {
                    subs.push((entry.path(), 0, 0));
                    Some(subs.len() - 1)
                });
                stack.push((entry.path(), sub));
            } else if ft.is_file() && is_pdf_name(&fname_s) {
                match entry.metadata() {
                    Ok(m) => {
                        files.push(PdfFile { path: entry.path(), size: m.len(), mtime: mtime_secs(&m).unwrap_or(0) });
                        if let Some(t) = top {
                            subs[t].1 += 1;
                        }
                    }
                    Err(e) => ctx.err(root, format!("{}: {e}", entry.path().display())),
                }
            } else if ft.is_file() {
                if let Some(r) = rules {
                    if !r.ignore_files.contains(&fname_s.to_lowercase()) {
                        others += 1;
                        if other_names.len() < 3 {
                            other_names.push(fname_s.to_string());
                        }
                    }
                }
            }
        }
        if let Some(t) = top {
            subs[t].2 += n_entries;
        }
        if rules.is_some() && n_entries == 0 && !had_err && dir != path {
            empty_dirs.push(dir);
        }
    }
    if rules.is_some() {
        if files.is_empty() {
            let detail = if others > 0 { format!("sin PDFs; contiene {others} archivo(s) que no son PDF") } else { "caja sin PDFs".to_string() };
            ctx.raise(root, AnomalyKind::CajaVacia, &path, &user, detail, String::new(), 0);
        }
        for (sub, pdfs, n) in &subs {
            if *n > 0 {
                ctx.raise(root, AnomalyKind::NivelExtra, sub, &user, "subcarpeta dentro de la caja (se esperan los PDFs directamente en la caja)".into(), String::new(), *pdfs);
            }
        }
        for d in &empty_dirs {
            ctx.raise(root, AnomalyKind::CarpetaVacia, d, &user, "subcarpeta vacía dentro de la caja".into(), String::new(), 0);
        }
        if others > 0 {
            ctx.raise(root, AnomalyKind::ArchivoNoPdf, &path, &user, format!("ejemplos: {}", other_names.join(", ")), String::new(), others);
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    // El mtime que trae el listado del padre puede ir atrasado (NTFS lo actualiza de forma diferida):
    // un stat directo a la carpeta de la caja da la fecha real, por una sola llamada extra por caja.
    let mtime = std::fs::metadata(&path).ok().and_then(|m| mtime_secs(&m)).or(mtime);
    let key = normalize_box(&name);
    let r = &ctx.opts.roots[root];
    let _ = ctx.tx.send(ScanEvent::Box(FoundBox { name, key, path, user, host: r.host.clone(), share: r.share.clone(), mtime, files }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;

    fn touch(p: &Path) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"x").unwrap();
    }

    fn run_full(opts: &ScanOptions) -> (Vec<FoundBox>, Vec<RootReport>) {
        let (tx, rx) = unbounded();
        let progress = Arc::new(Progress::default());
        let cancel = AtomicBool::new(false);
        let reports = scan(opts, &cancel, &progress, &tx).unwrap();
        drop(tx);
        let mut v: Vec<FoundBox> = rx.iter().filter_map(|e| if let ScanEvent::Box(b) = e { Some(b) } else { None }).collect();
        v.sort_by(|a, b| a.path.cmp(&b.path));
        (v, reports)
    }

    fn run(opts: &ScanOptions) -> Vec<FoundBox> {
        run_full(opts).0
    }

    fn root(p: &Path) -> ScanRoot {
        ScanRoot { path: p.to_path_buf(), host: String::new(), share: p.file_name().unwrap().to_string_lossy().into_owned() }
    }

    fn opts(root_path: &Path, target: &str) -> ScanOptions {
        opts_multi(&[root_path], target)
    }

    fn opts_multi(roots: &[&Path], target: &str) -> ScanOptions {
        ScanOptions {
            roots: roots.iter().map(|p| root(p)).collect(),
            target_folder: target.into(),
            max_depth: 4,
            box_regex: Regex::new(r"^[A-Za-z]\d{4,9}$").unwrap(),
            threads: 4,
            anomalies: None,
        }
    }

    fn run_anoms(opts: &ScanOptions) -> Vec<Anomaly> {
        let (tx, rx) = unbounded();
        scan(opts, &AtomicBool::new(false), &Arc::new(Progress::default()), &tx).unwrap();
        drop(tx);
        let mut v: Vec<Anomaly> = rx.iter().filter_map(|e| if let ScanEvent::Anomaly(a) = e { Some(a) } else { None }).collect();
        v.sort_by(|a, b| (a.kind, &a.path).cmp(&(b.kind, &b.path)));
        v
    }

    /// (tipo, ruta relativa a la raíz con `/`) de cada anomalía.
    fn rel(root: &Path, v: &[Anomaly]) -> Vec<(&'static str, String)> {
        let base = root.to_string_lossy().replace('\\', "/");
        let mut out: Vec<_> = v.iter().map(|a| (a.kind.code(), a.path.replace('\\', "/").trim_start_matches(&base).trim_start_matches('/').to_string())).collect();
        out.sort();
        out
    }

    #[test]
    fn detecta_todas_las_anomalias_de_estructura() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("g1");
        // Correcto
        touch(&r.join("ana/PGNDDHH/N1000/a.pdf"));
        touch(&r.join("ana/PGNDDHH/N1001/b.pdf"));
        // Caja mal nombrada (con sugerencia), carpeta que no es caja, minúscula
        touch(&r.join("ana/PGNDDHH/N-1002/c.pdf"));
        touch(&r.join("ana/PGNDDHH/N1003 copia/d.pdf"));
        touch(&r.join("ana/PGNDDHH/scans viejos/e.pdf"));
        touch(&r.join("ana/PGNDDHH/n1004/f.pdf"));
        // PDF suelto en PGNDDHH y en el usuario
        touch(&r.join("ana/PGNDDHH/suelto.pdf"));
        touch(&r.join("ana/otro.pdf"));
        // Carpeta objetivo mal escrita
        touch(&r.join("luis/PGNDHH/N2000/g.pdf"));
        // Usuario sin objetivo y usuario vacío
        touch(&r.join("maria/docs/h.txt"));
        fs::create_dir_all(r.join("vacio")).unwrap();
        // Objetivo a más profundidad
        touch(&r.join("pepe/lote/PGNDDHH/N3000/i.pdf"));
        // Caja vacía, caja solo con no-PDF, caja con subcarpeta, subcarpeta vacía, no-PDF, ignorado
        fs::create_dir_all(r.join("zoe/PGNDDHH/N4000")).unwrap();
        touch(&r.join("zoe/PGNDDHH/N4001/notas.txt"));
        touch(&r.join("zoe/PGNDDHH/N4002/sub/j.pdf"));
        fs::create_dir_all(r.join("zoe/PGNDDHH/N4002/vacia")).unwrap();
        touch(&r.join("zoe/PGNDDHH/N4003/k.pdf"));
        touch(&r.join("zoe/PGNDDHH/N4003/Thumbs.db"));
        touch(&r.join("zoe/PGNDDHH/N4003/l.docx"));
        // Carpeta objetivo vacía y con otra capitalización
        fs::create_dir_all(r.join("tom/PGNDDHH")).unwrap();
        touch(&r.join("eva/pgnddhh/N5000/m.pdf"));

        let mut o = opts(&r, "PGNDDHH");
        o.anomalies = Some(AnomalyRules::default());
        let found = run(&o);
        assert_eq!(found.len(), 9, "las cajas válidas se siguen contando igual");
        let v = run_anoms(&o);
        let got = rel(&r, &v);
        let esperado: Vec<(&str, &str)> = vec![
            ("ARCHIVO_NO_PDF", "zoe/PGNDDHH/N4001"),
            ("ARCHIVO_NO_PDF", "zoe/PGNDDHH/N4003"),
            ("CAJA_NOMBRE_MAL", "ana/PGNDDHH/N-1002"),
            ("CAJA_NOMBRE_MAL", "ana/PGNDDHH/N1003 copia"),
            ("CAJA_VACIA", "zoe/PGNDDHH/N4000"),
            ("CAJA_VACIA", "zoe/PGNDDHH/N4001"),
            ("CARPETA_FUERA_PATRON", "ana/PGNDDHH/scans viejos"),
            ("CARPETA_VACIA", "tom/PGNDDHH"),
            ("CARPETA_VACIA", "vacio"),
            ("CARPETA_VACIA", "zoe/PGNDDHH/N4002/vacia"),
            ("NIVEL_EXTRA", "pepe/lote/PGNDDHH"),
            ("NIVEL_EXTRA", "zoe/PGNDDHH/N4002/sub"),
            ("NOMBRE_MAYUSCULAS", "ana/PGNDDHH/n1004"),
            ("NOMBRE_MAYUSCULAS", "eva/pgnddhh"),
            ("NOMBRE_PGNDDHH_MAL", "luis/PGNDHH"),
            ("PDF_SUELTO", "ana"),
            ("PDF_SUELTO", "ana/PGNDDHH"),
            ("SIN_PGNDDHH", "maria"),
        ];
        let esperado: Vec<(&str, String)> = esperado.into_iter().map(|(k, p)| (k, p.to_string())).collect();
        assert_eq!(got, esperado);

        let find = |kind: AnomalyKind, name: &str| v.iter().find(|a| a.kind == kind && a.path.replace('\\', "/").ends_with(name)).unwrap();
        let sug = |kind: AnomalyKind, name: &str| find(kind, name).suggestion.clone();
        assert_eq!(sug(AnomalyKind::CajaNombreMal, "N-1002"), "N1002");
        assert_eq!(sug(AnomalyKind::CajaNombreMal, "N1003 copia"), "N1003");
        assert_eq!(sug(AnomalyKind::NombrePgnddhhMal, "PGNDHH"), "PGNDDHH");
        let pdfs = |kind: AnomalyKind, name: &str| find(kind, name).item_count;
        assert_eq!(pdfs(AnomalyKind::NombrePgnddhhMal, "PGNDHH"), 1);
        assert_eq!(pdfs(AnomalyKind::NivelExtra, "N4002/sub"), 1);
        assert_eq!(pdfs(AnomalyKind::PdfSuelto, "ana"), 1);
        assert!(v.iter().all(|a| a.share == "g1" && !a.user_folder.is_empty()));
    }

    #[test]
    fn sin_reglas_no_hay_anomalias_y_una_estructura_limpia_no_da_ninguna() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path().join("g1");
        touch(&r.join("ana/PGNDDHH/N1000/a.pdf"));
        touch(&r.join("luis/PGNDDHH/N2000/b.pdf"));
        let mut o = opts(&r, "PGNDDHH");
        assert!(run_anoms(&o).is_empty());
        o.anomalies = Some(AnomalyRules::default());
        assert!(run_anoms(&o).is_empty(), "{:?}", run_anoms(&o));
    }

    #[test]
    fn encuentra_cajas_con_duplicados_y_subcarpetas() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        touch(&r.join("alice/lote1/PGNDDHH/N2205/a.pdf"));
        touch(&r.join("alice/lote1/PGNDDHH/N2205/sub/b.PDF"));
        touch(&r.join("alice/lote1/PGNDDHH/N2205/notas.txt"));
        touch(&r.join("alice/lote1/PGNDDHH/N2205/.oculto.pdf"));
        touch(&r.join("alice/lote1/PGNDDHH/OTRA/x.pdf")); // no es caja
        touch(&r.join("bob/PGNDDHH/N2205/c.pdf")); // duplicada
        touch(&r.join("bob/PGNDDHH/n9999/d.pdf"));
        touch(&r.join("bob/otra/N7777/e.pdf")); // fuera de PGNDDHH
        touch(&r.join("a/b/c/d/e/PGNDDHH/N1111/f.pdf")); // demasiado profundo

        let found = run(&opts(r, "PGNDDHH"));
        let names: Vec<_> = found.iter().map(|b| (b.user.as_str(), b.key.as_str(), b.files.len())).collect();
        assert_eq!(names, vec![("alice", "N2205", 2), ("bob", "N2205", 1), ("bob", "N9999", 1)]);
        assert!(found.iter().all(|b| b.mtime.is_some_and(|m| m > 0)), "cada caja trae la fecha de su carpeta");
    }

    #[test]
    fn sin_target_las_cajas_cuelgan_de_la_raiz() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("N1234/a.pdf"));
        touch(&d.path().join("zzz/b.pdf"));
        let found = run(&opts(d.path(), ""));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key, "N1234");
    }

    #[test]
    fn ruta_inexistente_da_error() {
        let (tx, _rx) = unbounded();
        let progress = Progress::default();
        let cancel = AtomicBool::new(false);
        assert!(scan(&opts(Path::new("Z:/no/existe/jamas"), "X"), &cancel, &progress, &tx).is_err());
    }

    #[test]
    fn escanea_varios_recursos_a_la_vez_y_tolera_uno_caido() {
        let d = tempfile::tempdir().unwrap();
        let g1 = d.path().join("g1");
        let g2 = d.path().join("g2");
        let g3 = d.path().join("g3_caido"); // no existe
        touch(&g1.join("ana/PGNDDHH/N1000/a.pdf"));
        touch(&g1.join("ana/PGNDDHH/N1001/b.pdf"));
        touch(&g2.join("luis/PGNDDHH/N2000/c.pdf"));
        let (found, reports) = run_full(&opts_multi(&[&g1, &g2, &g3], "PGNDDHH"));
        let keys: Vec<_> = found.iter().map(|b| (b.share.as_str(), b.key.as_str())).collect();
        assert_eq!(keys, vec![("g1", "N1000"), ("g1", "N1001"), ("g2", "N2000")]);
        assert_eq!(reports.len(), 3);
        assert!(reports[0].complete() && reports[1].complete());
        assert!(!reports[2].accessible && !reports[2].complete());
        assert!(reports[2].error.as_ref().unwrap().contains("no es accesible"));
    }
}
