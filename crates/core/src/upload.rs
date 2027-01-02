//! Una pasada de subida a Azure: planifica con [`azure_plan`], compara con lo que ya hay en el contenedor
//! y crea lo que falta. Nunca sobrescribe ni borra un blob, y nunca toca el NAS (solo lee).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Condvar, Mutex};

use anyhow::{anyhow, Result};

use crate::azure_plan::{plan, Decision, Hold, NasFile, PlanOptions, Planimetria, Planned};
use crate::normalize_box;
use crate::config::AzureConfig;
use crate::store::Store;
use crate::upload_store::{BlobState, BlobStatus, DuplicateCopy};

/// Lo que la subida necesita de SQL Server (lo implementa `SqlClient`).
pub trait UploadDb {
    fn nas_files(&mut self) -> Result<Vec<NasFile>>;
    fn planimetria(&mut self, empresa: i32) -> Result<Vec<Planimetria>>;
    /// `true` si `NAS_FILE` ya tiene las columnas `BLOB_*`.
    fn has_blob_columns(&mut self) -> Result<bool>;
    fn set_blob_status(&mut self, rows: &[BlobMark]) -> Result<()>;
    /// Vacía las columnas `BLOB_*` de lo que ya no está en Azure.
    fn clear_blob_status(&mut self, ids: &[i64]) -> Result<()>;
}

#[derive(Debug, Clone)]
pub struct BlobMark {
    pub id: i64,
    pub blob: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobError {
    /// Afecta a todo (clave, permisos o contenedor): no tiene sentido seguir.
    Fatal(String),
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Created {
    Yes,
    /// Ya existía (con este tamaño, si se pudo leer): no se tocó.
    Exists(Option<u64>),
}

/// El contenedor de Azure (las pruebas usan uno en memoria).
pub trait BlobStore: Sync {
    /// Blobs de una carpeta: ruta completa → tamaño.
    fn list(&self, folder: &str) -> Result<HashMap<String, u64>, BlobError>;
    /// Crea el blob solo si no existe.
    fn create(&self, path: &str, data: Vec<u8>) -> Result<Created, BlobError>;
}

/// Subidas por pasada: después se vuelve a planificar, para que lo nuevo no espere a que acabe todo.
pub const PASS_LIMIT: usize = 500;
/// Memoria máxima ocupada por archivos en vuelo (uno más grande que esto sube solo).
const MEMORY_BUDGET: u64 = 256 * 1024 * 1024;

#[derive(Debug, Default, Clone)]
pub struct PassReport {
    pub uploaded: usize,
    pub existed: usize,
    pub failed: usize,
    /// Quedaron pendientes por el tope de la pasada: conviene repetir enseguida.
    pub more: bool,
    /// Error que detuvo la pasada.
    pub fatal: Option<String>,
    /// Algo pidió parar en mitad de la pasada: puede haber quedado sin subir.
    pub stopped: bool,
}

pub fn plan_options(cfg: &AzureConfig, now: i64) -> PlanOptions {
    PlanOptions { prefix: cfg.prefix.clone(), now, settle_seconds: cfg.settle_minutes.max(1) * 60, max_file_bytes: cfg.max_file_mb.max(1) * 1024 * 1024, upload_duplicates: cfg.upload_duplicates }
}

/// Lee SQL y decide qué se haría con todas las cajas, sin escribir nada. La selección se aplica después.
pub fn preview(db: &mut dyn UploadDb, cfg: &AzureConfig, now: i64) -> Result<Vec<Planned>> {
    let empresa = cfg.empresa_id.ok_or_else(|| anyhow!("elige la empresa de la planimetría"))?;
    let files = db.nas_files()?;
    let inventory = db.planimetria(empresa)?;
    Ok(plan(&files, &inventory, &plan_options(cfg, now)))
}

/// Estado nuevo de un archivo a partir de la decisión y de lo que se sabía de él.
fn next_state(p: &Planned, prev: Option<&BlobState>, container: &str, now: i64) -> BlobState {
    let f = &p.file;
    let target = match &p.decision {
        Decision::Upload(b) => format!("{container}/{b}"),
        Decision::Hold(_) => String::new(),
    };
    let mut s = BlobState { path: f.path.clone(), file_id: f.id, box_key: f.box_key.clone(), size: f.size, mtime: f.mtime, target, ..Default::default() };
    // Un «diferente» no se da por cerrado: se vuelve a mirar en Azure (pudieron borrar o corregir aquel blob).
    let settled = |x: &&BlobState| x.status.in_azure() && x.status != BlobStatus::Diferente && (s.target.is_empty() || x.target == s.target);
    if let Some(prev) = prev.filter(settled) {
        let same = prev.size == f.size && prev.mtime == f.mtime;
        s.target = prev.target.clone();
        s.status = prev.status;
        s.detail = prev.detail.clone();
        if !same {
            // Se conservan tamaño y fecha de lo que está en Azure.
            (s.size, s.mtime) = (prev.size, prev.mtime);
            s.status = BlobStatus::CambioDespues;
            s.detail = "El PDF del NAS cambió; el de Azure no se sobrescribe".into();
        }
        return s;
    }
    match &p.decision {
        Decision::Hold(h) => {
            s.status = BlobStatus::Retenido;
            s.detail = h.label().into();
        }
        Decision::Upload(_) => {
            if let Some(prev) = prev.filter(|x| x.status == BlobStatus::Error && x.target == s.target && x.size == f.size && x.mtime == f.mtime) {
                s.attempts = prev.attempts;
                s.next_try = prev.next_try;
                if now < prev.next_try {
                    s.status = BlobStatus::Error;
                    s.detail = prev.detail.clone();
                }
            }
        }
    }
    s
}

/// Espera tras un fallo: 2, 4, 8… minutos, como máximo 6 horas.
fn retry_after(attempts: u32) -> i64 {
    (60i64 << attempts.min(9)).min(6 * 3600)
}

fn set_from_existing(s: &mut BlobState, existing: Option<u64>, now: i64) {
    match existing {
        Some(n) if n == s.size => {
            s.status = BlobStatus::YaEstaba;
            s.detail = String::new();
        }
        Some(n) => {
            s.status = BlobStatus::Diferente;
            s.detail = format!("En Azure ocupa {n} bytes y en el NAS {}", s.size);
        }
        None => {
            s.attempts += 1;
            s.next_try = now + retry_after(s.attempts);
            s.status = BlobStatus::Error;
            s.detail = "Ya existe en Azure, pero no se pudo leer su tamaño".into();
        }
    }
}

/// Lee el PDF comprobando que es el que describe `NAS_FILE` y que no cambia mientras se lee.
fn read_stable(path: &str, size: u64, mtime: i64) -> Result<Vec<u8>, String> {
    let stamp = || -> Result<(u64, i64), String> {
        let m = std::fs::metadata(Path::new(path)).map_err(|e| format!("no se pudo abrir: {e}"))?;
        let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
        Ok((m.len(), t))
    };
    let expected = |(len, t): (u64, i64)| len == size && (t - mtime).abs() <= 1;
    if !expected(stamp()?) {
        return Err("cambió en el NAS: esperando al siguiente ciclo del agente".into());
    }
    let data = std::fs::read(path).map_err(|e| format!("no se pudo leer: {e}"))?;
    if data.len() as u64 != size || !expected(stamp()?) {
        return Err("cambió mientras se leía".into());
    }
    if !data[..data.len().min(1024)].windows(5).any(|w| w == b"%PDF-") {
        return Err("el contenido no es un PDF".into());
    }
    // Una copia interrumpida puede tener ya el tamaño final: sin la marca de cierre no se sube.
    if !data[data.len().saturating_sub(2048)..].windows(5).any(|w| w == b"%%EOF") {
        return Err("el PDF está incompleto (sin marca de final)".into());
    }
    Ok(data)
}

struct Budget {
    used: Mutex<u64>,
    freed: Condvar,
}

impl Budget {
    fn take(&self, n: u64) -> u64 {
        let n = n.min(MEMORY_BUDGET);
        let mut used = self.used.lock().unwrap();
        while *used + n > MEMORY_BUDGET {
            used = self.freed.wait(used).unwrap();
        }
        *used += n;
        n
    }
    fn give(&self, n: u64) {
        *self.used.lock().unwrap() -= n;
        self.freed.notify_all();
    }
}

/// Sube un archivo y devuelve su estado, y el error que detiene la pasada si lo hubo.
fn upload_one(blobs: &dyn BlobStore, budget: &Budget, mut s: BlobState, blob: &str, now: i64, keep_going: &dyn Fn() -> bool) -> (BlobState, Option<String>) {
    let taken = budget.take(s.size);
    // El interruptor se mira otra vez justo antes de crear: esperar memoria o leer del NAS puede tardar.
    let result = read_stable(&s.path, s.size, s.mtime)
        .map_err(BlobError::Other)
        .and_then(|data| if keep_going() { blobs.create(blob, data).map(Some) } else { Ok(None) });
    budget.give(taken);
    let mut fatal = None;
    match result {
        Ok(None) => {}
        Ok(Some(Created::Yes)) => {
            s.status = BlobStatus::Subido;
            s.detail = String::new();
            s.attempts = 0;
        }
        Ok(Some(Created::Exists(size))) => set_from_existing(&mut s, size, now),
        Err(e) => {
            let msg = match e {
                BlobError::Fatal(m) => {
                    fatal = Some(m.clone());
                    m
                }
                BlobError::Other(m) => m,
            };
            s.attempts += 1;
            s.next_try = now + retry_after(s.attempts);
            s.status = BlobStatus::Error;
            s.detail = msg;
        }
    }
    (s, fatal)
}

fn sync_marks(store: &mut Store, connect: &dyn Fn() -> Result<Box<dyn UploadDb>>) -> Result<()> {
    let rows = store.blob_unsynced()?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut db = connect()?;
    if !db.has_blob_columns()? {
        return Ok(()); // El estado queda solo en el SQLite local.
    }
    let marks: Vec<BlobMark> = rows.iter().map(|(id, blob, status, _)| BlobMark { id: *id, blob: blob.clone(), status: status.clone() }).collect();
    db.set_blob_status(&marks)?;
    store.blob_mark_synced(&rows)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VerifyReport {
    pub checked: usize,
    /// Ya no estaban en Azure: vuelven a quedar pendientes.
    pub missing: usize,
    /// Están, pero con otro tamaño.
    pub different: usize,
    /// Carpetas que Azure no dejó listar: de esas no se sabe.
    pub unread: usize,
}

/// Compara con Azure lo que se daba por subido al contenedor actual. Lo que falte queda pendiente y se
/// borran sus columnas `BLOB_*`; las del resto se vuelven a escribir. No sube, borra ni modifica ningún blob.
pub fn verify_uploaded(
    store: &mut Store,
    connect: &dyn Fn() -> Result<Box<dyn UploadDb>>,
    blobs: &dyn BlobStore,
    container: &str,
    only: Option<&std::collections::BTreeSet<String>>,
    now: i64,
    keep_going: &dyn Fn() -> bool,
) -> Result<VerifyReport> {
    let prefix = format!("{}/", container.trim());
    let mut folders: BTreeMap<String, Vec<(BlobState, String)>> = BTreeMap::new();
    for s in store.blob_states()?.into_values().filter(|s| s.status.in_azure()) {
        let Some(blob) = s.target.strip_prefix(&prefix).map(str::to_string) else { continue };
        let folder = blob.rsplit_once('/').map(|(f, _)| f.to_string()).unwrap_or_default();
        // La carpeta termina en la caja PYS.
        if only.is_some_and(|boxes| !boxes.contains(folder.rsplit('/').next().unwrap_or(""))) {
            continue;
        }
        folders.entry(folder).or_default().push((s, blob));
    }
    let mut rep = VerifyReport::default();
    let mut lost: Vec<BlobState> = Vec::new();
    for (folder, items) in folders {
        if !keep_going() {
            return Err(anyhow!("interrumpida; se repite"));
        }
        let existing = match blobs.list(&folder) {
            Ok(m) => m,
            Err(BlobError::Fatal(m)) => return Err(anyhow!(m)),
            Err(BlobError::Other(_)) => {
                rep.unread += 1;
                continue;
            }
        };
        for (mut s, blob) in items {
            rep.checked += 1;
            match existing.get(&blob) {
                None => lost.push(s),
                // Aquí se guarda el tamaño de lo que hay en Azure, salvo en «diferente» (el del NAS).
                Some(n) if *n == s.size => {
                    if s.status == BlobStatus::Diferente {
                        set_from_existing(&mut s, Some(*n), now);
                        store.blob_correct(&s.path, s.status, &s.detail)?;
                    }
                }
                Some(n) => {
                    rep.different += 1;
                    if s.status != BlobStatus::CambioDespues {
                        set_from_existing(&mut s, Some(*n), now);
                        store.blob_correct(&s.path, s.status, &s.detail)?;
                    }
                }
            }
        }
    }
    rep.missing = lost.len();
    // Primero SQL: si falla, aquí no se olvida nada y la comprobación se repite entera.
    if !lost.is_empty() {
        let mut db = connect()?;
        if db.has_blob_columns()? {
            db.clear_blob_status(&lost.iter().map(|s| s.file_id).collect::<Vec<_>>())?;
        }
        for s in &lost {
            store.blob_lost(&s.path)?;
        }
    }
    store.blob_resync()?;
    sync_marks(store, connect)?;
    Ok(rep)
}

/// Las copias que el escaneo local conoce mandan sobre `NAS_FILE`: ahí la más nueva puede no estar aún.
pub fn check_duplicates(planned: &mut [Planned], copies: &[DuplicateCopy], upload_duplicates: bool) {
    for p in planned.iter_mut().filter(|p| matches!(p.decision, Decision::Upload(_))) {
        let same_box: Vec<&DuplicateCopy> = copies.iter().filter(|c| normalize_box(&c.box_key) == normalize_box(&p.file.box_key)).collect();
        if same_box.is_empty() || (upload_duplicates && same_box.iter().any(|c| c.chosen && c.path == p.file.box_path)) {
            continue;
        }
        let hold = if !upload_duplicates {
            Hold::DuplicadaApagada
        } else if same_box.iter().any(|c| c.chosen) {
            Hold::DuplicadaNoElegida
        } else {
            Hold::DuplicadaEmpate
        };
        p.decision = Decision::Hold(hold);
    }
}

/// Una pasada completa. `keep_going` permite detenerla (interruptor apagado, destino cambiado o agente parando).
pub fn run_pass(
    store: &mut Store,
    connect: &dyn Fn() -> Result<Box<dyn UploadDb>>,
    blobs: &dyn BlobStore,
    cfg: &AzureConfig,
    now: i64,
    keep_going: &(dyn Fn() -> bool + Sync),
) -> Result<PassReport> {
    let planned = preview(connect()?.as_mut(), cfg, now)?;
    upload_planned(store, planned, connect, blobs, cfg, now, keep_going)
}

/// Sube lo planificado. Va aparte para que el agente tome la foto de SQL cuando no está sincronizando.
pub fn upload_planned(
    store: &mut Store,
    mut planned: Vec<Planned>,
    connect: &dyn Fn() -> Result<Box<dyn UploadDb>>,
    blobs: &dyn BlobStore,
    cfg: &AzureConfig,
    now: i64,
    keep_going: &(dyn Fn() -> bool + Sync),
) -> Result<PassReport> {
    // Se recuerda cualquier «para», aunque luego deje de pedirlo.
    let stopped = AtomicBool::new(false);
    let original = keep_going;
    let keep = || {
        let go = original();
        if !go {
            stopped.store(true, Ordering::Relaxed);
        }
        go
    };
    let keep_going: &(dyn Fn() -> bool + Sync) = &keep;
    check_duplicates(&mut planned, &store.duplicate_copies()?, cfg.upload_duplicates);
    let previous = store.blob_states()?;
    let container = cfg.container.trim();
    let states: Vec<(BlobState, Option<String>)> = planned
        .iter()
        .filter_map(|p| {
            // Caja PYS sin marcar: lo que ya está en Azure se sigue contando, sin volver a mirarlo ni subirlo.
            if p.pys.as_deref().is_some_and(|n| !cfg.selection.includes(n)) {
                let done = |s: &&BlobState| matches!(s.status, BlobStatus::Subido | BlobStatus::YaEstaba | BlobStatus::CambioDespues);
                return previous.get(&p.file.path).filter(done).map(|s| (s.clone(), None));
            }
            let blob = match &p.decision {
                Decision::Upload(b) => Some(b.clone()),
                Decision::Hold(_) => None,
            };
            Some((next_state(p, previous.get(&p.file.path), container, now), blob))
        })
        .collect();
    store.blob_save_plan(&states.iter().map(|(s, _)| s.clone()).collect::<Vec<_>>())?;

    // Pendientes agrupados por carpeta de Azure (una por caja PYS), para listarla una sola vez.
    let mut folders: BTreeMap<String, Vec<(BlobState, String)>> = BTreeMap::new();
    for (s, blob) in states {
        if let (BlobStatus::Pendiente, Some(blob)) = (s.status, blob) {
            let folder = blob.rsplit_once('/').map(|(f, _)| f.to_string()).unwrap_or_default();
            folders.entry(folder).or_default().push((s, blob));
        }
    }

    let mut rep = PassReport::default();
    let abort = AtomicBool::new(false);
    let budget = Budget { used: Mutex::new(0), freed: Condvar::new() };
    let mut attempted = 0usize;
    let mut failed_lists = 0u32;
    for (folder, items) in folders {
        if !keep_going() || rep.fatal.is_some() {
            break;
        }
        if attempted >= PASS_LIMIT {
            rep.more = true;
            break;
        }
        let existing = match blobs.list(&folder) {
            Ok(m) => m,
            Err(BlobError::Fatal(m)) => {
                rep.fatal = Some(m);
                break;
            }
            Err(BlobError::Other(m)) => {
                for (mut s, _) in items {
                    s.attempts += 1;
                    s.next_try = now + retry_after(s.attempts);
                    s.status = BlobStatus::Error;
                    s.detail = m.clone();
                    store.blob_save(&s)?;
                    rep.failed += 1;
                }
                failed_lists += 1;
                if failed_lists >= 3 {
                    rep.fatal = Some(format!("Azure no responde: {m}"));
                }
                continue;
            }
        };
        failed_lists = 0;
        let mut queue = Vec::new();
        for (mut s, blob) in items {
            match existing.get(&blob) {
                Some(size) => {
                    set_from_existing(&mut s, Some(*size), now);
                    store.blob_save(&s)?;
                    rep.existed += 1;
                }
                None => queue.push((s, blob)),
            }
        }
        attempted += queue.len();
        let queue = Mutex::new(queue.into_iter());
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|scope| -> Result<()> {
            for _ in 0..cfg.concurrency.clamp(1, 16) {
                let tx = tx.clone();
                let (queue, budget, abort) = (&queue, &budget, &abort);
                scope.spawn(move || {
                    while !abort.load(Ordering::Relaxed) && keep_going() {
                        let Some((s, blob)) = queue.lock().unwrap().next() else { break };
                        let (s, fatal) = upload_one(blobs, budget, s, &blob, now, &keep_going);
                        if fatal.is_some() {
                            abort.store(true, Ordering::Relaxed);
                        }
                        if tx.send((s, fatal)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(tx);
            // Se guarda según va llegando: la aplicación muestra el avance.
            for (s, fatal) in rx {
                match s.status {
                    BlobStatus::Subido => rep.uploaded += 1,
                    BlobStatus::Error => rep.failed += 1,
                    // No se llegó a crear: sigue pendiente.
                    BlobStatus::Pendiente => {}
                    _ => rep.existed += 1,
                }
                store.blob_save(&s)?;
                rep.fatal = rep.fatal.take().or(fatal);
            }
            Ok(())
        })?;
    }
    sync_marks(store, connect)?;
    rep.stopped = stopped.load(Ordering::Relaxed);
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;
    use crate::config::Selection;

    #[derive(Default)]
    struct FakeBlobs {
        blobs: Mutex<HashMap<String, Vec<u8>>>,
        denied: bool,
        /// Simula que la lista no ve lo que ya existe (carrera).
        blind_list: bool,
    }

    impl BlobStore for FakeBlobs {
        fn list(&self, folder: &str) -> Result<HashMap<String, u64>, BlobError> {
            if self.denied {
                return Err(BlobError::Fatal("403".into()));
            }
            if self.blind_list {
                return Ok(HashMap::new());
            }
            Ok(self.blobs.lock().unwrap().iter().filter(|(k, _)| k.starts_with(folder)).map(|(k, v)| (k.clone(), v.len() as u64)).collect())
        }
        fn create(&self, path: &str, data: Vec<u8>) -> Result<Created, BlobError> {
            let mut b = self.blobs.lock().unwrap();
            if let Some(v) = b.get(path) {
                return Ok(Created::Exists(Some(v.len() as u64)));
            }
            b.insert(path.into(), data);
            Ok(Created::Yes)
        }
    }

    #[derive(Default)]
    struct DbData {
        files: Vec<NasFile>,
        marks: Vec<(i64, String)>,
        cleared: Vec<i64>,
    }

    struct FakeDb(Rc<RefCell<DbData>>);

    impl UploadDb for FakeDb {
        fn nas_files(&mut self) -> Result<Vec<NasFile>> {
            Ok(self.0.borrow().files.clone())
        }
        fn planimetria(&mut self, _empresa: i32) -> Result<Vec<Planimetria>> {
            Ok(vec![Planimetria { archivo_central: "A1234".into(), pys_box: "123".into() }])
        }
        fn has_blob_columns(&mut self) -> Result<bool> {
            Ok(true)
        }
        fn clear_blob_status(&mut self, ids: &[i64]) -> Result<()> {
            self.0.borrow_mut().cleared.extend_from_slice(ids);
            Ok(())
        }
        fn set_blob_status(&mut self, rows: &[BlobMark]) -> Result<()> {
            self.0.borrow_mut().marks.extend(rows.iter().map(|r| (r.id, r.status.clone())));
            Ok(())
        }
    }

    fn disk_file(dir: &Path, id: i64, name: &str, content: &str) -> NasFile {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        let m = std::fs::metadata(&path).unwrap();
        NasFile {
            id,
            box_key: "A1234".into(),
            box_path: dir.to_string_lossy().into_owned(),
            name: name.into(),
            rel_path: name.trim_end_matches(".pdf").into(),
            path: path.to_string_lossy().into_owned(),
            size: m.len(),
            mtime: m.modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64,
            pages: Some(1),
            error: None,
        }
    }

    fn cfg() -> AzureConfig {
        let selection = Selection { new_boxes: true, ..Default::default() };
        AzureConfig { enabled: true, empresa_id: Some(1), prefix: "Emp".into(), selection, ..Default::default() }
    }

    #[test]
    fn solo_sube_las_cajas_pys_marcadas_y_recuerda_lo_subido() {
        let mut env = Env::new(&[("1.pdf", "%PDF-1 a %%EOF")]);
        let blobs = FakeBlobs::default();
        let db = env.db.clone();
        let connect = move || Ok(Box::new(FakeDb(db.clone())) as Box<dyn UploadDb>);
        let mut only = cfg();
        only.selection = Selection::default();
        only.selection.set("000999", true);
        let r = run_pass(&mut env.store, &connect, &blobs, &only, env.later, &|| true).unwrap();
        assert_eq!((r.uploaded, env.store.blob_states().unwrap().len()), (0, 0));
        only.selection.set("000123", true);
        assert_eq!(run_pass(&mut env.store, &connect, &blobs, &only, env.later, &|| true).unwrap().uploaded, 1);
        only.selection.set("000123", false);
        run_pass(&mut env.store, &connect, &blobs, &only, env.later, &|| true).unwrap();
        assert_eq!(env.status_of("1.pdf"), BlobStatus::Subido);
        assert_eq!(env.store.blob_counts().unwrap(), vec![(BlobStatus::Subido, 1, 14)]);
    }

    struct Env {
        _dir: tempfile::TempDir,
        store: Store,
        db: Rc<RefCell<DbData>>,
        later: i64,
    }

    impl Env {
        fn new(names: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("s.db")).unwrap();
            let files = names.iter().enumerate().map(|(i, (n, c))| disk_file(dir.path(), i as i64 + 1, n, c)).collect::<Vec<_>>();
            let later = files.iter().map(|f| f.mtime).max().unwrap_or(0) + 3600;
            Self { _dir: dir, store, db: Rc::new(RefCell::new(DbData { files, marks: vec![], cleared: vec![] })), later }
        }
        fn pass(&mut self, blobs: &FakeBlobs) -> PassReport {
            let db = self.db.clone();
            let connect = move || Ok(Box::new(FakeDb(db.clone())) as Box<dyn UploadDb>);
            run_pass(&mut self.store, &connect, blobs, &cfg(), self.later, &|| true).unwrap()
        }
        fn status_of(&self, name: &str) -> BlobStatus {
            self.store.blob_states().unwrap().into_values().find(|s| s.path.ends_with(name)).unwrap().status
        }
    }

    #[test]
    fn sube_una_vez_y_anota_en_sql() {
        let mut env = Env::new(&[("1.pdf", "%PDF-1 a %%EOF"), ("2.pdf", "%PDF-1 bb %%EOF"), ("3.pdf", "no soy pdf"), ("4.pdf", "%PDF-1 cortado")]);
        let blobs = FakeBlobs::default();
        let r = env.pass(&blobs);
        assert_eq!((r.uploaded, r.failed), (2, 2), "{r:?}");
        assert!(blobs.blobs.lock().unwrap().contains_key("Emp/000123/1.pdf"));
        assert_eq!(env.db.borrow().marks.len(), 2);
        let r = env.pass(&blobs);
        assert_eq!((r.uploaded, r.failed, env.db.borrow().marks.len()), (0, 0, 2), "{r:?}");
    }

    #[test]
    fn nunca_sobrescribe_lo_que_ya_esta_en_azure() {
        let mut env = Env::new(&[("1.pdf", "%PDF-1 nuevo contenido %%EOF"), ("2.pdf", "%PDF-1 bb %%EOF")]);
        for blind in [false, true] {
            let blobs = FakeBlobs { blind_list: blind, ..Default::default() };
            blobs.create("Emp/000123/1.pdf", b"original".to_vec()).unwrap();
            blobs.create("Emp/000123/2.pdf", b"%PDF-1 bb %%EOF".to_vec()).unwrap();
            env.store.blob_save_plan(&[]).unwrap();
            env.store.conn.execute("DELETE FROM blob_state", []).unwrap();
            env.pass(&blobs);
            assert_eq!(blobs.blobs.lock().unwrap()["Emp/000123/1.pdf"], b"original");
            assert_eq!((env.status_of("1.pdf"), env.status_of("2.pdf")), (BlobStatus::Diferente, BlobStatus::YaEstaba));
        }
    }

    #[test]
    fn un_cambio_posterior_se_avisa_y_no_se_resube() {
        let mut env = Env::new(&[("1.pdf", "%PDF-1 a %%EOF")]);
        let blobs = FakeBlobs::default();
        env.pass(&blobs);
        env.db.borrow_mut().files[0].size += 5;
        env.pass(&blobs);
        assert_eq!(env.status_of("1.pdf"), BlobStatus::CambioDespues);
        assert_eq!(blobs.blobs.lock().unwrap()["Emp/000123/1.pdf"], b"%PDF-1 a %%EOF");
    }

    #[test]
    fn sin_permiso_se_detiene_y_apagado_no_sube() {
        let mut env = Env::new(&[("1.pdf", "%PDF-1 a %%EOF")]);
        let denied = FakeBlobs { denied: true, ..Default::default() };
        assert_eq!(env.pass(&denied).fatal.as_deref(), Some("403"));
        let blobs = FakeBlobs::default();
        let db = env.db.clone();
        let connect = move || Ok(Box::new(FakeDb(db.clone())) as Box<dyn UploadDb>);
        let r = run_pass(&mut env.store, &connect, &blobs, &cfg(), env.later, &|| false).unwrap();
        assert_eq!((r.uploaded, blobs.blobs.lock().unwrap().len()), (0, 0));
    }

    #[test]
    fn un_para_pasajero_queda_anotado_y_se_puede_repetir() {
        let mut env = Env::new(&[("1.pdf", "%PDF-1 a %%EOF")]);
        let blobs = FakeBlobs::default();
        let db = env.db.clone();
        let connect = move || Ok(Box::new(FakeDb(db.clone())) as Box<dyn UploadDb>);
        // Solo la primera consulta dice «para»; las siguientes, no.
        let asked = AtomicBool::new(false);
        let once = || asked.swap(true, Ordering::Relaxed);
        let r = run_pass(&mut env.store, &connect, &blobs, &cfg(), env.later, &once).unwrap();
        assert!(r.stopped && r.existed == 0, "{r:?}");
        assert!(!env.pass(&blobs).stopped);
        assert_eq!(env.status_of("1.pdf"), BlobStatus::Subido);
    }

    #[test]
    fn comprobar_detecta_lo_borrado_en_azure_y_lo_vuelve_a_subir() {
        let mut env = Env::new(&[("1.pdf", "%PDF-1 a %%EOF"), ("2.pdf", "%PDF-1 bb %%EOF")]);
        let blobs = FakeBlobs::default();
        env.pass(&blobs);
        blobs.blobs.lock().unwrap().remove("Emp/000123/1.pdf");
        assert_eq!(env.pass(&blobs).uploaded, 0, "sin comprobar se sigue dando por subido");
        let db = env.db.clone();
        let connect = move || Ok(Box::new(FakeDb(db.clone())) as Box<dyn UploadDb>);
        let r = verify_uploaded(&mut env.store, &connect, &blobs, &cfg().container, None, env.later, &|| true).unwrap();
        assert_eq!(r, VerifyReport { checked: 2, missing: 1, ..Default::default() });
        assert_eq!((env.status_of("1.pdf"), env.status_of("2.pdf")), (BlobStatus::Pendiente, BlobStatus::Subido));
        assert_eq!(env.db.borrow().cleared, vec![1]);
        // El que sigue allí se vuelve a anotar en SQL.
        assert_eq!(env.db.borrow().marks.len(), 3);
        assert_eq!(env.pass(&blobs).uploaded, 1);
        assert_eq!(env.db.borrow().marks.last(), Some(&(1, "SUBIDO".to_string())));
    }
}

#[cfg(test)]
mod manual_tests {
    use crate::config::{AzureConfig, ManualUpload};

    #[test]
    fn la_subida_manual_se_guarda_y_usa_solo_sus_cajas() {
        let mut c = AzureConfig { recheck: 7, manual: ManualUpload { id: 5, boxes: ["000123".to_string()].into(), confirmed: "x".into() }, ..Default::default() };
        c.selection.new_boxes = true;
        let text = toml::to_string(&c).unwrap();
        assert_eq!(toml::from_str::<AzureConfig>(&text).unwrap(), c);
        let job = c.manual_job();
        assert!(job.selection.includes("000123") && !job.selection.includes("000124"));
        let moved = AzureConfig { prefix: "Otra".into(), ..c.clone() };
        assert_ne!(moved.fingerprint(), c.fingerprint());
    }
}
