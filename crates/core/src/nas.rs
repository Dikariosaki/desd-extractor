//! Sincronización de lo escaneado con las tablas `NAS_BOX` / `NAS_FILE` de SQL Server.
//!
//! El SQLite local guarda lo último que se subió (`nas_box_sync`, `nas_file_sync`); cada ciclo calcula la
//! diferencia contra el último escaneo y sube solo eso. Todas las operaciones de SQL Server son idempotentes
//! (MERGE / UPDATE), así que un ciclo interrumpido se reanuda sin duplicar nada.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use rusqlite::params;

use crate::config::Config;
use crate::pipeline::{run_scan, Progress, ScanSummary};
use crate::store::Store;

/// Script de las tablas, índices y vistas (también se entrega suelto para el DBA).
pub const SCHEMA_SQL: &str = include_str!("../sql/nas_schema.sql");
/// Límite de `REL_PATH` y `BOX_PATH` (columnas indexadas con clave única).
pub const MAX_PATH_CHARS: usize = 450;

/// Divide el script en lotes por las líneas `GO`.
pub fn schema_batches() -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in SCHEMA_SQL.lines() {
        if line.trim().eq_ignore_ascii_case("GO") {
            if !cur.trim().is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            cur.clear();
        } else {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// Caja tal como se sube a `NAS_BOX`.
#[derive(Debug, Clone)]
pub struct NasBoxRow {
    pub root: String,
    pub share: String,
    pub key: String,
    pub name: String,
    pub path: String,
    pub user: String,
    pub mtime: Option<i64>,
}

/// Archivo tal como se sube a `NAS_FILE`.
#[derive(Debug, Clone)]
pub struct NasFileRow {
    pub box_id: i32,
    pub name: String,
    pub rel_path: String,
    pub path: String,
    pub pages: Option<i32>,
    pub method: Option<String>,
    pub error: Option<String>,
    pub size: i64,
    pub mtime: i64,
}

/// Operaciones de SQL Server que necesita el agente (las implementa `SqlClient`; los tests usan una BD simulada).
pub trait NasDb {
    /// Crea las tablas y vistas si faltan.
    fn ensure_schema(&mut self) -> Result<()>;
    /// Inserta o actualiza cajas por `BOX_PATH` (las reactiva). Devuelve `(BOX_PATH, NAS_BOX_ID)`.
    fn upsert_boxes(&mut self, rows: &[NasBoxRow]) -> Result<Vec<(String, i32)>>;
    /// Refresca `LAST_SEEN_AT` de cajas vistas en este ciclo.
    fn touch_boxes(&mut self, ids: &[i32]) -> Result<()>;
    /// Inserta o actualiza archivos por `(NAS_BOX_ID, REL_PATH)` (los reactiva).
    fn upsert_files(&mut self, rows: &[NasFileRow]) -> Result<()>;
    /// `ACTIVO = 0` para archivos `(NAS_BOX_ID, REL_PATH)`.
    fn deactivate_files(&mut self, keys: &[(i32, String)]) -> Result<()>;
    fn deactivate_boxes(&mut self, ids: &[i32]) -> Result<()>;
    /// Recalcula `TOTAL_FILES`, `TOTAL_PAGES`, `TOTAL_SIZE_BYTES`, `ERROR_FILES` y `LAST_FILE_MTIME` desde `NAS_FILE`.
    fn recompute_boxes(&mut self, ids: &[i32]) -> Result<()>;
    /// Archivos `(NAS_BOX_ID, REL_PATH)` que en SQL figuran con `ACTIVO = 0`.
    fn inactive_files(&mut self) -> Result<Vec<(i32, String)>>;
    /// Cajas que en SQL figuran con `ACTIVO = 0`.
    fn inactive_boxes(&mut self) -> Result<Vec<i32>>;
}

#[derive(Debug, Clone)]
pub struct SyncOptions {
    /// «Ahora» en segundos Unix.
    pub now: i64,
    /// Los archivos modificados hace menos de esto se dejan para el ciclo siguiente.
    pub settle_seconds: u64,
    /// No se desactiva nada en un recurso si lo desaparecido supera este porcentaje de lo activo.
    pub max_deactivate_pct: u32,
}

#[derive(Debug, Clone, Default)]
pub struct SyncReport {
    pub boxes_upserted: usize,
    pub files_upserted: usize,
    pub files_deactivated: usize,
    pub boxes_deactivated: usize,
    /// Archivos ignorados por haberse modificado hace muy poco.
    pub recent_skipped: usize,
    pub warnings: Vec<String>,
}

impl SyncReport {
    pub fn changes(&self) -> usize {
        self.boxes_upserted + self.files_upserted + self.files_deactivated + self.boxes_deactivated
    }
}

// ───────────────────────── consultas sobre el SQLite local ─────────────────────────

struct PendingFile {
    row: NasFileRow,
    loc_path: String,
    host: String,
    share: String,
}

struct GoneFile {
    path: String,
    box_id: i32,
    rel_path: String,
    host: String,
    share: String,
}

struct GoneBox {
    loc_path: String,
    box_id: i32,
    host: String,
    share: String,
}

/// Ruta relativa a la carpeta de la caja (sin separador inicial) y SIN la extensión `.pdf`
/// (en `NAS_FILE.REL_PATH` se guarda `CAJA2462\00000001`, no `...\00000001.pdf`; `FILE_NAME` y `FILE_PATH` la conservan).
pub fn rel_path(path: &str, loc_path: &str) -> String {
    let n = loc_path.len();
    let rel = if path.len() > n && path.is_char_boundary(n) && path[..n].eq_ignore_ascii_case(loc_path) {
        path[n..].trim_start_matches(['\\', '/'])
    } else {
        path
    };
    strip_pdf(rel).to_string()
}

/// Quita un `.pdf` final (cualquier combinación de mayúsculas y minúsculas).
fn strip_pdf(s: &str) -> &str {
    match s.len().checked_sub(4) {
        Some(i) if s.is_char_boundary(i) && s[i..].eq_ignore_ascii_case(".pdf") => &s[..i],
        _ => s,
    }
}

/// Clave de un archivo en `NAS_FILE` (SQL Server compara sin distinguir mayúsculas).
fn file_key(box_id: i32, rel: &str) -> (i32, String) {
    (box_id, rel.to_lowercase())
}

fn file_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

impl Store {
    fn nas_boxes_to_upsert(&self, run_id: i64) -> Result<Vec<NasBoxRow>> {
        let mut st = self.conn.prepare(
            "SELECT l.path, l.host, l.share, l.box_key, l.box_name, l.user, l.box_mtime
             FROM locations l LEFT JOIN nas_box_sync s ON s.loc_path = l.path
             WHERE l.last_run = ?1
               AND (s.loc_path IS NULL OR s.active = 0 OR s.box_mtime IS NOT l.box_mtime
                    OR s.box_key <> l.box_key OR s.box_name <> l.box_name)
             ORDER BY l.path",
        )?;
        let rows = st.query_map(params![run_id], |r| {
            Ok(NasBoxRow {
                path: r.get(0)?,
                root: r.get(1)?,
                share: r.get(2)?,
                key: r.get(3)?,
                name: r.get(4)?,
                user: r.get(5)?,
                mtime: r.get(6)?,
            })
        })?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    fn nas_mark_boxes_synced(&mut self, items: &[(&NasBoxRow, i32)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO nas_box_sync(loc_path, host, share, box_id, box_key, box_name, box_mtime, active)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,1)
                 ON CONFLICT(loc_path) DO UPDATE SET host=excluded.host, share=excluded.share, box_id=excluded.box_id,
                   box_key=excluded.box_key, box_name=excluded.box_name, box_mtime=excluded.box_mtime, active=1",
            )?;
            for (b, id) in items {
                st.execute(params![b.path, b.root, b.share, id, b.key, b.name, b.mtime])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Ids de cajas ya subidas y vistas en este escaneo.
    fn nas_seen_box_ids(&self, run_id: i64) -> Result<Vec<i32>> {
        let mut st = self.conn.prepare(
            "SELECT s.box_id FROM nas_box_sync s JOIN locations l ON l.path = s.loc_path AND l.last_run = ?1 WHERE s.active = 1",
        )?;
        let rows = st.query_map(params![run_id], |r| r.get::<_, i32>(0))?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    fn nas_files_to_upsert(&self, run_id: i64, cutoff: i64) -> Result<Vec<PendingFile>> {
        let mut st = self.conn.prepare(
            "SELECT f.path, f.loc_path, b.box_id, b.host, b.share, f.size, f.mtime, f.pages, f.method, f.error
             FROM files f
             JOIN nas_box_sync b ON b.loc_path = f.loc_path AND b.active = 1
             LEFT JOIN nas_file_sync s ON s.path = f.path
             WHERE f.last_run = ?1 AND f.mtime <= ?2
               AND (s.path IS NULL OR s.active = 0 OR s.size <> f.size OR s.mtime <> f.mtime
                    OR s.pages IS NOT f.pages OR s.error IS NOT f.error)
             ORDER BY f.path",
        )?;
        let rows = st.query_map(params![run_id, cutoff], |r| {
            let path: String = r.get(0)?;
            let loc_path: String = r.get(1)?;
            Ok(PendingFile {
                row: NasFileRow {
                    box_id: r.get(2)?,
                    name: file_name(&path),
                    rel_path: rel_path(&path, &loc_path),
                    path,
                    pages: r.get::<_, Option<i64>>(7)?.and_then(|p| i32::try_from(p).ok()),
                    method: r.get::<_, Option<String>>(8)?.map(|m| m.to_uppercase()),
                    error: r.get::<_, Option<String>>(9)?.map(|e| e.chars().take(300).collect()),
                    size: r.get(5)?,
                    mtime: r.get(6)?,
                },
                host: r.get(3)?,
                share: r.get(4)?,
                loc_path,
            })
        })?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    /// Archivos vistos en este escaneo: `(ruta, clave en NAS_FILE, está subido como activo)`.
    fn nas_seen_files(&self, run_id: i64) -> Result<Vec<(String, (i32, String), bool)>> {
        let mut st = self.conn.prepare(
            "SELECT f.path, f.loc_path, b.box_id, IFNULL(s.active, 0)
             FROM files f JOIN nas_box_sync b ON b.loc_path = f.loc_path
             LEFT JOIN nas_file_sync s ON s.path = f.path
             WHERE f.last_run = ?1",
        )?;
        let rows = st.query_map(params![run_id], |r| {
            let path: String = r.get(0)?;
            let loc: String = r.get(1)?;
            let key = file_key(r.get(2)?, &rel_path(&path, &loc));
            Ok((path, key, r.get::<_, bool>(3)?))
        })?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    /// Cajas vistas que creemos subidas pero en SQL están desactivadas: se olvidan para volver a subirlas.
    fn nas_forget_boxes(&mut self, run_id: i64, inactive: &HashSet<i32>) -> Result<usize> {
        let found: Vec<String> = {
            let mut st = self.conn.prepare(
                "SELECT s.loc_path, s.box_id FROM nas_box_sync s JOIN locations l ON l.path = s.loc_path AND l.last_run = ?1 WHERE s.active = 1",
            )?;
            let rows = st.query_map(params![run_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i32>(1)?)))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?.into_iter().filter(|(_, id)| inactive.contains(id)).map(|(p, _)| p).collect()
        };
        self.nas_mark_boxes_inactive(&found.iter().map(String::as_str).collect::<Vec<_>>())?;
        Ok(found.len())
    }

    fn nas_recent_count(&self, run_id: i64, cutoff: i64) -> Result<usize> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM files WHERE last_run = ?1 AND mtime > ?2", params![run_id, cutoff], |r| r.get::<_, i64>(0))? as usize)
    }

    fn nas_mark_files_synced(&mut self, items: &[&PendingFile]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO nas_file_sync(path, loc_path, host, share, size, mtime, pages, error, active)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,1)
                 ON CONFLICT(path) DO UPDATE SET loc_path=excluded.loc_path, host=excluded.host, share=excluded.share,
                   size=excluded.size, mtime=excluded.mtime, pages=excluded.pages, error=excluded.error, active=1",
            )?;
            for p in items {
                let r = &p.row;
                st.execute(params![r.path, p.loc_path, p.host, p.share, r.size, r.mtime, r.pages, r.error])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn nas_active_files_by_root(&self) -> Result<HashMap<(String, String), u64>> {
        let mut st = self.conn.prepare("SELECT host, share, COUNT(*) FROM nas_file_sync WHERE active = 1 GROUP BY host, share")?;
        let rows = st.query_map([], |r| Ok(((r.get::<_, String>(0)?, r.get::<_, String>(1)?), r.get::<_, i64>(2)? as u64)))?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    fn nas_active_boxes_by_root(&self) -> Result<HashMap<(String, String), u64>> {
        let mut st = self.conn.prepare("SELECT host, share, COUNT(*) FROM nas_box_sync WHERE active = 1 GROUP BY host, share")?;
        let rows = st.query_map([], |r| Ok(((r.get::<_, String>(0)?, r.get::<_, String>(1)?), r.get::<_, i64>(2)? as u64)))?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    fn nas_gone_files(&self, run_id: i64) -> Result<Vec<GoneFile>> {
        let mut st = self.conn.prepare(
            "SELECT s.path, s.loc_path, b.box_id, s.host, s.share
             FROM nas_file_sync s JOIN nas_box_sync b ON b.loc_path = s.loc_path
             WHERE s.active = 1 AND NOT EXISTS (SELECT 1 FROM files f WHERE f.path = s.path AND f.last_run = ?1)
             ORDER BY s.path",
        )?;
        let rows = st.query_map(params![run_id], |r| {
            let path: String = r.get(0)?;
            let loc_path: String = r.get(1)?;
            Ok(GoneFile { rel_path: rel_path(&path, &loc_path), path, box_id: r.get(2)?, host: r.get(3)?, share: r.get(4)? })
        })?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    fn nas_mark_files_inactive(&mut self, paths: &[&str]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare_cached("UPDATE nas_file_sync SET active = 0 WHERE path = ?1")?;
            for p in paths {
                st.execute(params![p])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn nas_gone_boxes(&self, run_id: i64) -> Result<Vec<GoneBox>> {
        let mut st = self.conn.prepare(
            "SELECT s.loc_path, s.box_id, s.host, s.share FROM nas_box_sync s
             WHERE s.active = 1 AND NOT EXISTS (SELECT 1 FROM locations l WHERE l.path = s.loc_path AND l.last_run = ?1)
             ORDER BY s.loc_path",
        )?;
        let rows = st.query_map(params![run_id], |r| Ok(GoneBox { loc_path: r.get(0)?, box_id: r.get(1)?, host: r.get(2)?, share: r.get(3)? }))?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    fn nas_mark_boxes_inactive(&mut self, loc_paths: &[&str]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare_cached("UPDATE nas_box_sync SET active = 0 WHERE loc_path = ?1")?;
            for p in loc_paths {
                st.execute(params![p])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Olvida lo subido (si se vacían o recrean las tablas NAS en SQL Server): el siguiente ciclo sube todo.
    pub fn nas_reset_sync_state(&mut self) -> Result<()> {
        self.conn.execute_batch("DELETE FROM nas_file_sync; DELETE FROM nas_box_sync;")?;
        Ok(())
    }

    /// Cajas y archivos activos ya sincronizados (para mostrar el estado).
    /// Páginas de los PDFs activos subidos (suma sobre todos los recursos).
    pub fn nas_sync_pages(&self) -> Result<i64> {
        Ok(self.conn.query_row("SELECT COALESCE(SUM(pages),0) FROM nas_file_sync WHERE active=1", [], |r| r.get::<_, i64>(0))?)
    }

    pub fn nas_sync_counts(&self) -> Result<(i64, i64)> {
        let b = self.conn.query_row("SELECT COUNT(*) FROM nas_box_sync WHERE active=1", [], |r| r.get::<_, i64>(0))?;
        let f = self.conn.query_row("SELECT COUNT(*) FROM nas_file_sync WHERE active=1", [], |r| r.get::<_, i64>(0))?;
        Ok((b, f))
    }
}

/// Resultado de un ciclo completo (escaneo + subida).
#[derive(Debug, Clone)]
pub struct CycleReport {
    pub scan: ScanSummary,
    pub sync: SyncReport,
}

/// Un ciclo del agente: escanea todas las raíces, calcula las diferencias y las sube a SQL Server.
pub fn run_cycle(cfg: &Config, cancel: Arc<AtomicBool>, progress: Arc<Progress>, db: &mut dyn NasDb) -> Result<CycleReport> {
    let scan = run_scan(cfg, cancel, progress.clone())?;
    if scan.cancelled {
        return Err(anyhow!("escaneo cancelado: no se sube nada"));
    }
    let complete: HashSet<(String, String)> = scan.roots.iter().filter(|r| r.complete()).map(|r| (r.host.clone(), r.share.clone())).collect();
    let mut store = Store::open(std::path::Path::new(&cfg.sqlite_path))?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let opts = SyncOptions { now, settle_seconds: cfg.agent.settle_seconds, max_deactivate_pct: cfg.agent.max_deactivate_pct };
    let sync = sync(&mut store, db, scan.run.id, &complete, &opts)?;
    for w in &sync.warnings {
        progress.log(format!("ATENCIÓN {w}"));
    }
    progress.log(format!(
        "Subida a SQL Server: {} cajas y {} archivos nuevos/cambiados, {} archivos y {} cajas desactivados, {} archivos recientes pospuestos",
        sync.boxes_upserted, sync.files_upserted, sync.files_deactivated, sync.boxes_deactivated, sync.recent_skipped
    ));
    Ok(CycleReport { scan, sync })
}

/// ¿Supera lo desaparecido el porcentaje permitido de lo activo?
fn over_limit(gone: u64, active: u64, pct: u32) -> bool {
    gone > 0 && gone.saturating_mul(100) > active.saturating_mul(pct as u64)
}

/// Sube a SQL Server las diferencias del escaneo `run_id`.
///
/// `complete` = recursos `(servidor, recurso)` escaneados por completo en ese escaneo: solo ellos permiten
/// dar por desaparecido lo que no se vio.
pub fn sync(store: &mut Store, db: &mut dyn NasDb, run_id: i64, complete: &HashSet<(String, String)>, opts: &SyncOptions) -> Result<SyncReport> {
    let mut rep = SyncReport::default();
    let cutoff = opts.now - opts.settle_seconds as i64;
    let mut touched: HashSet<i32> = HashSet::new();

    // 0. SQL manda sobre lo que el agente recuerda: si algo que sigue en el NAS figura desactivado
    // (otro agente, un cambio a mano…), se olvida que estaba subido y se vuelve a subir.
    let inactive_boxes: HashSet<i32> = db.inactive_boxes().context("leyendo cajas desactivadas")?.into_iter().collect();
    let revived_boxes = store.nas_forget_boxes(run_id, &inactive_boxes)?;

    // 1. Cajas nuevas o cambiadas (incluye la fecha de la carpeta).
    let boxes = store.nas_boxes_to_upsert(run_id)?;
    let (boxes, too_long): (Vec<_>, Vec<_>) = boxes.into_iter().partition(|b| b.path.chars().count() <= MAX_PATH_CHARS);
    if !too_long.is_empty() {
        rep.warnings.push(format!("{} caja(s) con ruta de más de {MAX_PATH_CHARS} caracteres no se suben", too_long.len()));
    }
    for chunk in boxes.chunks(100) {
        let ids = db.upsert_boxes(chunk).context("subiendo cajas a NAS_BOX")?;
        let by_path: HashMap<String, i32> = ids.into_iter().map(|(p, i)| (p.to_lowercase(), i)).collect();
        let mut synced: Vec<(&_, i32)> = Vec::with_capacity(chunk.len());
        for b in chunk {
            let id = *by_path.get(&b.path.to_lowercase()).ok_or_else(|| anyhow!("SQL Server no devolvió el id de la caja {}", b.path))?;
            touched.insert(id);
            synced.push((b, id));
        }
        store.nas_mark_boxes_synced(&synced)?;
        rep.boxes_upserted += chunk.len();
    }
    // Cajas vistas sin cambios: solo se refresca LAST_SEEN_AT.
    let seen = store.nas_seen_box_ids(run_id)?;
    for chunk in seen.chunks(1000) {
        db.touch_boxes(chunk).context("refrescando LAST_SEEN_AT")?;
    }

    // 2. Archivos nuevos o modificados.
    let inactive: HashSet<(i32, String)> = db.inactive_files().context("leyendo archivos desactivados")?.into_iter().map(|(b, r)| file_key(b, &r)).collect();
    let seen_files = store.nas_seen_files(run_id)?;
    let revived: Vec<&str> = seen_files.iter().filter(|(_, k, synced)| *synced && inactive.contains(k)).map(|(p, _, _)| p.as_str()).collect();
    store.nas_mark_files_inactive(&revived)?;
    if !revived.is_empty() || revived_boxes > 0 {
        rep.warnings.push(format!(
            "{} archivo(s) y {revived_boxes} caja(s) figuraban desactivados en SQL pero siguen en el NAS: se reactivan (revisa que no haya otro agente subiendo a la misma base)",
            revived.len()
        ));
    }
    rep.recent_skipped = store.nas_recent_count(run_id, cutoff)?;
    let pending = store.nas_files_to_upsert(run_id, cutoff)?;
    let (pending, long_files): (Vec<_>, Vec<_>) = pending.into_iter().partition(|p| p.row.rel_path.chars().count() <= MAX_PATH_CHARS);
    if !long_files.is_empty() {
        rep.warnings.push(format!("{} archivo(s) con ruta relativa de más de {MAX_PATH_CHARS} caracteres no se suben", long_files.len()));
    }
    for chunk in pending.chunks(200) {
        let rows: Vec<NasFileRow> = chunk.iter().map(|p| p.row.clone()).collect();
        db.upsert_files(&rows).context("subiendo archivos a NAS_FILE")?;
        store.nas_mark_files_synced(&chunk.iter().collect::<Vec<_>>())?;
        touched.extend(chunk.iter().map(|p| p.row.box_id));
        rep.files_upserted += chunk.len();
    }

    // 3. Desaparecidos: solo en recursos completos y bajo el límite de seguridad.
    // Un archivo «desaparecido» cuya clave en SQL sigue presente (p. ej. `a.PDF` renombrado a `a.pdf`) no se
    // desactiva: la fila es la misma. Solo se olvida la ruta vieja.
    let present: HashSet<(i32, String)> = seen_files.into_iter().map(|(_, k, _)| k).collect();
    let (renamed, gone_files): (Vec<_>, Vec<_>) = store.nas_gone_files(run_id)?.into_iter().partition(|g| present.contains(&file_key(g.box_id, &g.rel_path)));
    store.nas_mark_files_inactive(&renamed.iter().map(|g| g.path.as_str()).collect::<Vec<_>>())?;
    let gone_boxes = store.nas_gone_boxes(run_id)?;
    let active_files = store.nas_active_files_by_root()?;
    let active_boxes = store.nas_active_boxes_by_root()?;

    let mut gone_f_by: HashMap<(String, String), Vec<&GoneFile>> = HashMap::new();
    for g in &gone_files {
        gone_f_by.entry((g.host.clone(), g.share.clone())).or_default().push(g);
    }
    let mut gone_b_by: HashMap<(String, String), Vec<&GoneBox>> = HashMap::new();
    for g in &gone_boxes {
        gone_b_by.entry((g.host.clone(), g.share.clone())).or_default().push(g);
    }
    let mut roots: Vec<(String, String)> = gone_f_by.keys().chain(gone_b_by.keys()).cloned().collect();
    roots.sort();
    roots.dedup();

    for root in roots {
        let label = if root.0.is_empty() { root.1.clone() } else { format!("{}\\{}", root.0, root.1) };
        let (gf, gb) = (gone_f_by.get(&root).map(Vec::as_slice).unwrap_or(&[]), gone_b_by.get(&root).map(Vec::as_slice).unwrap_or(&[]));
        if !complete.contains(&root) {
            rep.warnings.push(format!("{label}: escaneo incompleto o recurso inaccesible; no se desactivan {} archivo(s) ni {} caja(s)", gf.len(), gb.len()));
            continue;
        }
        let (af, ab) = (active_files.get(&root).copied().unwrap_or(0), active_boxes.get(&root).copied().unwrap_or(0));
        let block_files = over_limit(gf.len() as u64, af, opts.max_deactivate_pct);
        let block_boxes = over_limit(gb.len() as u64, ab, opts.max_deactivate_pct);
        if block_files {
            rep.warnings.push(format!("{label}: {} de {af} archivos activos habrían desaparecido (más del {} %); no se desactiva nada", gf.len(), opts.max_deactivate_pct));
        }
        if block_boxes {
            rep.warnings.push(format!("{label}: {} de {ab} cajas activas habrían desaparecido (más del {} %); no se desactiva nada", gb.len(), opts.max_deactivate_pct));
        }
        if !block_files {
            for chunk in gf.chunks(300) {
                let keys: Vec<(i32, String)> = chunk.iter().map(|g| (g.box_id, g.rel_path.clone())).collect();
                db.deactivate_files(&keys).context("desactivando archivos en NAS_FILE")?;
                store.nas_mark_files_inactive(&chunk.iter().map(|g| g.path.as_str()).collect::<Vec<_>>())?;
                touched.extend(chunk.iter().map(|g| g.box_id));
                rep.files_deactivated += chunk.len();
            }
        }
        if !block_boxes {
            for chunk in gb.chunks(300) {
                let ids: Vec<i32> = chunk.iter().map(|g| g.box_id).collect();
                db.deactivate_boxes(&ids).context("desactivando cajas en NAS_BOX")?;
                store.nas_mark_boxes_inactive(&chunk.iter().map(|g| g.loc_path.as_str()).collect::<Vec<_>>())?;
                touched.extend(ids);
                rep.boxes_deactivated += chunk.len();
            }
        }
    }

    // 4. Totales y fecha del último archivo, recalculados en SQL Server desde NAS_FILE.
    let mut ids: Vec<i32> = touched.into_iter().collect();
    ids.sort_unstable();
    for chunk in ids.chunks(500) {
        db.recompute_boxes(chunk).context("recalculando totales de NAS_BOX")?;
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{FileResult, LocationRow};
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct FakeNas {
        next_id: i32,
        boxes: BTreeMap<String, (i32, bool, Option<i64>, i32, i64)>, // path -> (id, activo, mtime, total_files, total_pages)
        files: BTreeMap<(i32, String), (bool, Option<i32>, i64)>,    // (box, rel) -> (activo, pages, mtime)
        last_file_mtime: BTreeMap<i32, Option<i64>>,
        fail_files: bool,
        touches: usize,
    }

    impl NasDb for FakeNas {
        fn ensure_schema(&mut self) -> Result<()> {
            Ok(())
        }
        fn upsert_boxes(&mut self, rows: &[NasBoxRow]) -> Result<Vec<(String, i32)>> {
            let mut out = vec![];
            for r in rows {
                let next = self.next_id + 1;
                let e = self.boxes.entry(r.path.clone()).or_insert((next, true, None, 0, 0));
                if e.0 == next {
                    self.next_id = next;
                }
                e.1 = true;
                e.2 = r.mtime;
                out.push((r.path.clone(), e.0));
            }
            Ok(out)
        }
        fn touch_boxes(&mut self, _ids: &[i32]) -> Result<()> {
            self.touches += 1;
            Ok(())
        }
        fn upsert_files(&mut self, rows: &[NasFileRow]) -> Result<()> {
            if self.fail_files {
                return Err(anyhow!("SQL Server caído"));
            }
            for r in rows {
                self.files.insert((r.box_id, r.rel_path.clone()), (true, r.pages, r.mtime));
            }
            Ok(())
        }
        fn deactivate_files(&mut self, keys: &[(i32, String)]) -> Result<()> {
            for k in keys {
                if let Some(f) = self.files.get_mut(k) {
                    f.0 = false;
                }
            }
            Ok(())
        }
        fn deactivate_boxes(&mut self, ids: &[i32]) -> Result<()> {
            for b in self.boxes.values_mut() {
                if ids.contains(&b.0) {
                    b.1 = false;
                }
            }
            Ok(())
        }
        fn inactive_files(&mut self) -> Result<Vec<(i32, String)>> {
            Ok(self.files.iter().filter(|(_, f)| !f.0).map(|(k, _)| k.clone()).collect())
        }
        fn inactive_boxes(&mut self) -> Result<Vec<i32>> {
            Ok(self.boxes.values().filter(|b| !b.1).map(|b| b.0).collect())
        }
        fn recompute_boxes(&mut self, ids: &[i32]) -> Result<()> {
            for b in self.boxes.values_mut().filter(|b| ids.contains(&b.0)) {
                let act: Vec<_> = self.files.iter().filter(|((bid, _), f)| *bid == b.0 && f.0).collect();
                b.3 = act.len() as i32;
                b.4 = act.iter().map(|(_, f)| f.1.unwrap_or(0) as i64).sum();
                self.last_file_mtime.insert(b.0, act.iter().map(|(_, f)| f.2).max());
            }
            Ok(())
        }
    }

    const NOW: i64 = 1_000_000;

    fn opts() -> SyncOptions {
        SyncOptions { now: NOW, settle_seconds: 60, max_deactivate_pct: 20 }
    }

    fn root(share: &str) -> (String, String) {
        (r"\\srv".to_string(), share.to_string())
    }

    fn all_ok() -> HashSet<(String, String)> {
        ["g1", "g2"].iter().map(|s| root(s)).collect()
    }

    /// Simula un escaneo: `boxes` = [(share, caja, mtime_caja, [(archivo, páginas, mtime)])].
    fn scan(store: &mut Store, boxes: &[(&str, &str, i64, Vec<(&str, u32, i64)>)]) -> i64 {
        let run = store.begin_run().unwrap();
        let mut locs = vec![];
        let mut files = vec![];
        for (share, key, bm, fs) in boxes {
            let loc = format!(r"\\srv\{share}\u\PGNDDHH\{key}");
            locs.push(LocationRow { path: loc.clone(), box_key: key.to_string(), box_name: key.to_string(), user: "u".into(), host: r"\\srv".into(), share: share.to_string(), mtime: Some(*bm) });
            for (name, pages, mt) in fs {
                files.push(FileResult { path: format!(r"{loc}\{name}"), loc_path: loc.clone(), size: 100 + *pages as u64, mtime: *mt, pages: Some(*pages), method: Some("tail".into()), error: None });
            }
        }
        store.write_locations(run, &locs).unwrap();
        store.write_files(run, &files).unwrap();
        store.finish_run(run, true).unwrap();
        run
    }

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("t.db")).unwrap();
        (d, s)
    }

    #[test]
    fn lo_desactivado_en_sql_que_sigue_en_el_nas_se_reactiva() {
        let (_d, mut s) = store();
        let mut db = FakeNas::default();
        let data = [("g1", "N1", 1, vec![("a.pdf", 2, 10), ("b.pdf", 3, 10)])];
        let r = scan(&mut s, &data);
        sync(&mut s, &mut db, r, &all_ok(), &opts()).unwrap();
        // Otro proceso desactiva la caja y sus archivos.
        db.files.values_mut().for_each(|f| f.0 = false);
        db.boxes.values_mut().for_each(|b| b.1 = false);
        let r = scan(&mut s, &data);
        let rep = sync(&mut s, &mut db, r, &all_ok(), &opts()).unwrap();
        assert!(db.files.values().all(|f| f.0), "{rep:?}");
        let b = db.boxes.values().next().unwrap();
        assert_eq!((b.1, b.3, b.4), (true, 2, 5));
        assert!(rep.warnings.iter().any(|w| w.contains("reactivan")));
    }

    #[test]
    fn renombrar_solo_la_extension_no_desactiva() {
        let (_d, mut s) = store();
        let mut db = FakeNas::default();
        let pad: Vec<(&str, u32, i64)> = vec![("a.PDF", 2, 10), ("b.pdf", 1, 10), ("c.pdf", 1, 10), ("d.pdf", 1, 10), ("e.pdf", 1, 10), ("f.pdf", 1, 10)];
        let r = scan(&mut s, &[("g1", "N1", 1, pad.clone())]);
        sync(&mut s, &mut db, r, &all_ok(), &opts()).unwrap();
        let mut renamed = pad;
        renamed[0].0 = "a.pdf";
        let r = scan(&mut s, &[("g1", "N1", 2, renamed)]);
        let rep = sync(&mut s, &mut db, r, &all_ok(), &opts()).unwrap();
        assert!(db.files.values().all(|f| f.0), "{rep:?}");
        assert_eq!(rep.files_deactivated, 0);
    }

    #[test]
    fn el_script_se_divide_en_lotes() {
        let b = schema_batches();
        assert_eq!(b.len(), 7, "2 tablas + 2 índices + 2 vistas + columnas BLOB");
        assert!(b.iter().all(|x| !x.contains("\nGO\n")));
        assert!(b.iter().any(|x| x.contains("CREATE OR ALTER VIEW dbo.NAS_FILE_V")));
    }

    #[test]
    fn ruta_relativa_y_nombre() {
        // REL_PATH va sin la extensión .pdf (cualquier capitalización); FILE_NAME la conserva.
        assert_eq!(rel_path(r"\\s\g1\u\PGNDDHH\N1\sub\a.pdf", r"\\s\g1\u\PGNDDHH\N1"), r"sub\a");
        assert_eq!(rel_path(r"\\S\G1\u\a.PDF", r"\\s\g1\u"), "a");
        assert_eq!(rel_path(r"\\s\g1\u\N2462\00000001.Pdf", r"\\s\g1\u\N2462"), "00000001");
        assert_eq!(rel_path(r"\\s\g1\u\N2\a.pdf.pdf", r"\\s\g1\u\N2"), "a.pdf");
        assert_eq!(rel_path(r"\\s\g1\u\N2\ñandú.pdf", r"\\s\g1\u\N2"), "ñandú");
        assert_eq!(strip_pdf("pdf"), "pdf");
        assert_eq!(file_name(r"\\s\g1\u\sub\a.pdf"), "a.pdf");
    }

    #[test]
    fn primera_subida_cambios_y_borrados() {
        let (_d, mut s) = store();
        let mut db = FakeNas::default();

        let r1 = scan(&mut s, &[
            ("g1", "N1000", 500, vec![("a.pdf", 3, 100), ("b.pdf", 5, 200)]),
            ("g2", "N2000", 600, vec![("c.pdf", 7, 300)]),
        ]);
        let rep = sync(&mut s, &mut db, r1, &all_ok(), &opts()).unwrap();
        assert_eq!((rep.boxes_upserted, rep.files_upserted), (2, 3));
        let b1 = db.boxes[r"\\srv\g1\u\PGNDDHH\N1000"];
        assert_eq!((b1.3, b1.4, b1.2), (2, 8, Some(500)));
        assert_eq!(db.last_file_mtime[&b1.0], Some(200));

        // Mismo escaneo otra vez: no hay nada que subir.
        let r2 = scan(&mut s, &[
            ("g1", "N1000", 500, vec![("a.pdf", 3, 100), ("b.pdf", 5, 200)]),
            ("g2", "N2000", 600, vec![("c.pdf", 7, 300)]),
        ]);
        let rep = sync(&mut s, &mut db, r2, &all_ok(), &opts()).unwrap();
        assert_eq!(rep.changes(), 0, "{rep:?}");
        assert!(db.touches >= 2);

        // b.pdf cambia, aparece d.pdf, c.pdf desaparece y cambia la fecha de la caja g1.
        let r3 = scan(&mut s, &[
            ("g1", "N1000", 900, vec![("a.pdf", 3, 100), ("b.pdf", 9, 800), ("d.pdf", 1, 850)]),
            ("g2", "N2000", 600, vec![]),
        ]);
        let rep = sync(&mut s, &mut db, r3, &all_ok(), &SyncOptions { max_deactivate_pct: 100, ..opts() }).unwrap();
        assert_eq!((rep.boxes_upserted, rep.files_upserted, rep.files_deactivated), (1, 2, 1), "{rep:?}");
        let b1 = db.boxes[r"\\srv\g1\u\PGNDDHH\N1000"];
        assert_eq!((b1.3, b1.4, b1.2), (3, 13, Some(900)));
        let b2 = db.boxes[r"\\srv\g2\u\PGNDDHH\N2000"];
        assert_eq!((b2.3, b2.4), (0, 0));
        assert!(!db.files[&(b2.0, "c".to_string())].0);
    }

    #[test]
    fn archivos_recientes_se_dejan_para_el_ciclo_siguiente() {
        let (_d, mut s) = store();
        let mut db = FakeNas::default();
        let r = scan(&mut s, &[("g1", "N1", 1, vec![("viejo.pdf", 2, NOW - 3600), ("copiando.pdf", 4, NOW - 5)])]);
        let rep = sync(&mut s, &mut db, r, &all_ok(), &opts()).unwrap();
        assert_eq!((rep.files_upserted, rep.recent_skipped), (1, 1));
        // Un minuto después ya está asentado y se sube.
        let r = scan(&mut s, &[("g1", "N1", 1, vec![("viejo.pdf", 2, NOW - 3600), ("copiando.pdf", 4, NOW - 5)])]);
        let rep = sync(&mut s, &mut db, r, &all_ok(), &SyncOptions { now: NOW + 120, ..opts() }).unwrap();
        assert_eq!(rep.files_upserted, 1);
        assert_eq!(db.boxes.values().next().unwrap().4, 6);
    }

    #[test]
    fn recurso_incompleto_o_borrado_masivo_no_desactivan_nada() {
        let (_d, mut s) = store();
        let mut db = FakeNas::default();
        let full = |n: i64| -> Vec<(&'static str, &'static str, i64, Vec<(&'static str, u32, i64)>)> {
            (0..n).map(|i| ("g1", ["N0001", "N0002", "N0003", "N0004", "N0005"][i as usize], 1, vec![("a.pdf", 1, 10), ("b.pdf", 1, 10)])).collect()
        };
        let r1 = scan(&mut s, &full(5));
        sync(&mut s, &mut db, r1, &all_ok(), &opts()).unwrap();
        assert_eq!(db.boxes.values().filter(|b| b.1).count(), 5);

        // g1 inaccesible (escaneo vacío y recurso no completo): nada cambia.
        let r2 = scan(&mut s, &[]);
        let rep = sync(&mut s, &mut db, r2, &HashSet::new(), &opts()).unwrap();
        assert_eq!((rep.files_deactivated, rep.boxes_deactivated), (0, 0));
        assert!(rep.warnings.iter().any(|w| w.contains("incompleto")), "{rep:?}");

        // Recurso «completo» pero con 3 de 5 cajas desaparecidas (60 % > 20 %): bloqueado.
        let r3 = scan(&mut s, &full(2));
        let rep = sync(&mut s, &mut db, r3, &all_ok(), &opts()).unwrap();
        assert_eq!((rep.files_deactivated, rep.boxes_deactivated), (0, 0));
        assert!(rep.warnings.iter().any(|w| w.contains("no se desactiva")), "{rep:?}");
        assert_eq!(db.boxes.values().filter(|b| b.1).count(), 5);

        // Una sola caja menos (20 %, dentro del límite): se desactiva.
        let r4 = scan(&mut s, &full(5)[..4].to_vec());
        let rep = sync(&mut s, &mut db, r4, &all_ok(), &opts()).unwrap();
        assert_eq!((rep.boxes_deactivated, rep.files_deactivated), (1, 2), "{rep:?}");
        assert_eq!(db.boxes.values().filter(|b| b.1).count(), 4);
    }

    #[test]
    fn si_sql_server_cae_se_reanuda_sin_perder_nada() {
        let (_d, mut s) = store();
        let mut db = FakeNas::default();
        let data = vec![("g1", "N1", 1, vec![("a.pdf", 2, 10), ("b.pdf", 3, 10)])];
        let r1 = scan(&mut s, &data);
        db.fail_files = true;
        assert!(sync(&mut s, &mut db, r1, &all_ok(), &opts()).is_err());
        assert_eq!(db.files.len(), 0);

        db.fail_files = false;
        let r2 = scan(&mut s, &data);
        let rep = sync(&mut s, &mut db, r2, &all_ok(), &opts()).unwrap();
        assert_eq!(rep.files_upserted, 2);
        assert_eq!(db.boxes.values().next().unwrap().4, 5);
    }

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

    /// Flujo completo contra SQL Server real: escaneo de 2 recursos → NAS_BOX / NAS_FILE → cambios → borrados.
    /// Requiere una base con el esquema de DESD (`dbComplete.sql`) y DESD_TEST_SQL_HOST/PORT/DB/USER/PASSWORD.
    #[test]
    #[ignore]
    fn integracion_nas_real() {
        use crate::config::SqlConfig;
        use crate::sqlserver::{Credentials, SqlClient};
        use std::fs;

        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("srv");
        let mk = |share: &str, user: &str, key: &str, files: &[(&str, u32)]| {
            let dir = host.join(share).join(user).join("PGNDDHH").join(key);
            fs::create_dir_all(&dir).unwrap();
            for (n, p) in files {
                fs::write(dir.join(n), pdf_bytes(*p)).unwrap();
            }
            dir
        };
        let n1000 = mk("g1", "ana", "N1000", &[("a.pdf", 1), ("b.pdf", 2), ("c.pdf", 3), ("d.pdf", 4)]);
        mk("g1", "ana", "N1001", &[("e.pdf", 5), ("f.pdf", 6), ("g.pdf", 7)]);
        let n2000 = mk("g2", "luis", "N2000", &[("h.pdf", 8), ("i.pdf", 9), ("j.pdf", 10), ("k.pdf", 1), ("l.pdf", 2), ("m.pdf", 3)]);

        let mut cfg = Config::default();
        cfg.network_host = host.to_string_lossy().into_owned();
        cfg.shares = vec!["g1".into(), "g2".into()];
        cfg.sqlite_path = d.path().join("agent.db").to_string_lossy().into_owned();
        cfg.agent.settle_seconds = 0;
        cfg.pdf_threads = 4;
        cfg.scan_threads = 4;

        let sql = SqlConfig {
            host: std::env::var("DESD_TEST_SQL_HOST").unwrap(),
            port: std::env::var("DESD_TEST_SQL_PORT").unwrap().parse().unwrap(),
            database: std::env::var("DESD_TEST_SQL_DB").unwrap(),
            user: String::new(),
            encrypt: false,
            trust_cert: true,
        };
        let creds = Credentials { user: std::env::var("DESD_TEST_SQL_USER").unwrap(), password: std::env::var("DESD_TEST_SQL_PASSWORD").unwrap() };
        let mut db = SqlClient::connect(&sql, &creds).unwrap();
        db.ensure_schema().unwrap();
        db.ensure_schema().unwrap(); // idempotente
        db.test_scalar("DELETE FROM dbo.NAS_FILE; DELETE FROM dbo.NAS_BOX; SELECT 0").unwrap();

        let cycle = |cfg: &Config, db: &mut SqlClient| run_cycle(cfg, Arc::new(AtomicBool::new(false)), Arc::new(Progress::default()), db).unwrap();
        let q = |db: &mut SqlClient, s: &str| db.test_scalar(s).unwrap().unwrap_or(-1);

        // 1. Primera subida
        let r = cycle(&cfg, &mut db);
        assert_eq!((r.sync.boxes_upserted, r.sync.files_upserted), (3, 13), "{:?}", r.sync);
        assert_eq!(q(&mut db, "SELECT COUNT(*) FROM dbo.NAS_BOX WHERE ACTIVO = 1"), 3);
        assert_eq!(q(&mut db, "SELECT COUNT(*) FROM dbo.NAS_FILE WHERE ACTIVO = 1"), 13);
        assert_eq!(q(&mut db, "SELECT SUM(TOTAL_PAGES) FROM dbo.NAS_BOX"), 61);
        assert_eq!(q(&mut db, "SELECT TOTAL_FILES FROM dbo.NAS_BOX WHERE BOX_KEY = 'N1000'"), 4);
        assert_eq!(q(&mut db, "SELECT TOTAL_PAGES FROM dbo.NAS_BOX WHERE BOX_KEY = 'N1000'"), 10);
        assert_eq!(q(&mut db, "SELECT COUNT(*) FROM dbo.NAS_BOX WHERE BOX_MTIME IS NULL OR LAST_FILE_MTIME IS NULL"), 0);
        assert_eq!(q(&mut db, "SELECT COUNT(*) FROM dbo.NAS_BOX WHERE NAS_SHARE IN ('g1','g2') AND NAS_ROOT LIKE '%srv'"), 3);
        assert_eq!(q(&mut db, "SELECT COUNT(*) FROM dbo.NAS_FILE_V WHERE BOX_TOTAL_FILES > 0 AND FILE_MTIME IS NOT NULL"), 13);
        assert_eq!(q(&mut db, "SELECT COUNT(*) FROM dbo.NAS_BOX_RESULT_V"), 0); // la vista compila (no hay result_file)

        // 2. Sin cambios: no se sube nada
        let r = cycle(&cfg, &mut db);
        assert_eq!(r.sync.changes(), 0, "{:?}", r.sync);

        // 3. Un archivo nuevo, uno modificado y uno borrado
        fs::write(n1000.join("nuevo.pdf"), pdf_bytes(2)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(n1000.join("a.pdf"), pdf_bytes(6)).unwrap(); // 1 → 6 páginas
        fs::remove_file(n2000.join("j.pdf")).unwrap();
        let r = cycle(&cfg, &mut db);
        assert_eq!((r.sync.files_upserted, r.sync.files_deactivated), (2, 1), "{:?}", r.sync);
        assert_eq!(q(&mut db, "SELECT COUNT(*) FROM dbo.NAS_FILE WHERE ACTIVO = 1"), 13);
        assert_eq!(q(&mut db, "SELECT COUNT(*) FROM dbo.NAS_FILE WHERE ACTIVO = 0"), 1);
        assert_eq!(q(&mut db, "SELECT TOTAL_FILES FROM dbo.NAS_BOX WHERE BOX_KEY = 'N1000'"), 5);
        assert_eq!(q(&mut db, "SELECT TOTAL_PAGES FROM dbo.NAS_BOX WHERE BOX_KEY = 'N1000'"), 17); // 6+2+3+4+2
        assert_eq!(q(&mut db, "SELECT TOTAL_PAGES FROM dbo.NAS_BOX WHERE BOX_KEY = 'N2000'"), 23); // 8+9+1+2+3

        // 4. El recurso g2 deja de responder: no se desactiva nada
        fs::remove_dir_all(host.join("g2")).unwrap();
        let r = cycle(&cfg, &mut db);
        assert_eq!((r.sync.files_deactivated, r.sync.boxes_deactivated), (0, 0), "{:?}", r.sync);
        assert!(!r.sync.warnings.is_empty());
        assert_eq!(q(&mut db, "SELECT COUNT(*) FROM dbo.NAS_BOX WHERE ACTIVO = 1"), 3);
        assert_eq!(q(&mut db, "SELECT COUNT(*) FROM dbo.NAS_FILE WHERE ACTIVO = 1"), 13);
    }

    /// Subida a Azure de punta a punta: SQL Server real + Azurite (contenedor `expedientes` ya creado).
    /// Requiere DESD_TEST_SQL_* y DESD_TEST_AZURE (cadena de conexión de Azurite). Crea/borra tablas de prueba.
    #[test]
    #[ignore]
    fn integracion_azure_real() {
        use crate::azure::{parse_connection_string, AzureBlobs};
        use crate::config::{AzureConfig, SqlConfig};
        use crate::sqlserver::{Credentials, SqlClient};
        use crate::upload::{run_pass, BlobError, BlobStore, Created, UploadDb};
        use std::fs;

        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("srv");
        let mk = |user: &str, key: &str, files: &[&str]| {
            let dir = host.join("g1").join(user).join("PGNDDHH").join(key);
            fs::create_dir_all(&dir).unwrap();
            for n in files {
                fs::write(dir.join(n), pdf_bytes(1)).unwrap();
            }
        };
        mk("beto", "A1234", &["10001.pdf"]);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        mk("ana", "A1234", &["10001.pdf", "10002 (2).PDF", "10003.pdf"]);
        mk("ana", "X9999", &["1.pdf"]);

        let mut cfg = Config::default();
        cfg.network_host = host.to_string_lossy().into_owned();
        cfg.shares = vec!["g1".into()];
        cfg.sqlite_path = d.path().join("agent.db").to_string_lossy().into_owned();
        cfg.agent.settle_seconds = 0;

        let env = |k: &str| std::env::var(k).unwrap();
        // Borra tablas: solo contra una base desechable.
        assert!(env("DESD_TEST_SQL_DB").ends_with("_t"), "la base de prueba debe terminar en _t");
        let sql = SqlConfig { host: env("DESD_TEST_SQL_HOST"), port: env("DESD_TEST_SQL_PORT").parse().unwrap(), database: env("DESD_TEST_SQL_DB"), user: String::new(), encrypt: false, trust_cert: true };
        let creds = Credentials { user: env("DESD_TEST_SQL_USER"), password: env("DESD_TEST_SQL_PASSWORD") };
        let mut db = SqlClient::connect(&sql, &creds).unwrap();
        db.test_scalar(
            "DROP VIEW IF EXISTS dbo.NAS_FILE_V; DROP VIEW IF EXISTS dbo.NAS_BOX_RESULT_V; DROP TABLE IF EXISTS dbo.NAS_FILE; DROP TABLE IF EXISTS dbo.NAS_BOX;
             DROP TABLE IF EXISTS dbo.planimetria; DROP TABLE IF EXISTS dbo.empresa;
             CREATE TABLE dbo.empresa (id int IDENTITY(1,1) PRIMARY KEY, nombre nvarchar(250) NOT NULL, is_active bit NOT NULL);
             CREATE TABLE dbo.planimetria (id int IDENTITY(1,1) PRIMARY KEY, empresa_id int NOT NULL, pys_box nvarchar(50) NOT NULL, archivo_central nvarchar(50) NOT NULL);
             SELECT 0",
        )
        .unwrap();
        db.test_scalar("INSERT dbo.empresa VALUES (N'Entidad', 1); INSERT dbo.planimetria VALUES (1, N'123', N'A1234'); SELECT 0").unwrap();
        for table in ["result_file", "result_status", "result"] {
            db.test_scalar(&format!("IF OBJECT_ID(N'dbo.[{table}]') IS NULL CREATE TABLE dbo.[{table}] (id int, result_id int, empresa_id int, carpeta nvarchar(50), status nvarchar(16), total_files int, total_pages int, total_items_expected int, models nvarchar(250), deleted_at datetime2); SELECT 0")).unwrap();
        }
        db.ensure_schema().unwrap();
        db.ensure_schema().unwrap();
        run_cycle(&cfg, Arc::new(AtomicBool::new(false)), Arc::new(Progress::default()), &mut db).unwrap();

        assert_eq!(db.empresas().unwrap(), vec![(1, "Entidad".to_string())]);
        assert!(db.upload_missing_permissions().unwrap().is_empty());
        assert!(db.has_blob_columns().unwrap());

        let conn = parse_connection_string(&env("DESD_TEST_AZURE")).unwrap();
        let blobs = AzureBlobs::new(&conn, "expedientes").unwrap();
        blobs.check().unwrap();
        assert!(AzureBlobs::new(&conn, "no-existe").unwrap().check().unwrap_err().to_string().contains("contenedor"));
        // Un blob previo distinto: no debe tocarse. La carpeta es única por ejecución.
        let prefix = format!("Entidad-{}", std::process::id());
        let other = format!("{prefix}/000123/10003.pdf");
        assert_eq!(blobs.create(&other, b"original".to_vec()).unwrap(), Created::Yes);
        assert_eq!(blobs.create(&other, b"otro contenido".to_vec()).unwrap(), Created::Exists(Some(8)));

        let azure = AzureConfig { enabled: true, empresa_id: Some(1), prefix: prefix.clone(), ..Default::default() };
        let connect = || -> anyhow::Result<Box<dyn UploadDb>> { Ok(Box::new(SqlClient::connect(&sql, &creds)?)) };
        let later = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 + 3600;
        let mut store = Store::open(std::path::Path::new(&cfg.sqlite_path)).unwrap();
        let r = run_pass(&mut store, &connect, &blobs, &azure, later, &|| true).unwrap();
        assert_eq!((r.uploaded, r.existed, r.failed, r.fatal.clone()), (2, 1, 0, None), "{r:?} {:?}", store.blob_states().unwrap());
        // Piloto: el simulacro se limita a la caja pedida.
        let pilot = AzureConfig { only_box: "caja x9999".into(), ..azure.clone() };
        let only = crate::upload::preview(&mut SqlClient::connect(&sql, &creds).unwrap(), &pilot, later).unwrap();
        assert_eq!(only.len(), 1);
        let mut listed: Vec<(String, u64)> = blobs.list(&format!("{prefix}/000123")).unwrap().into_iter().collect();
        listed.sort();
        let size = pdf_bytes(1).len() as u64;
        assert_eq!(
            listed,
            vec![(format!("{prefix}/000123/10001.pdf"), size), (format!("{prefix}/000123/10002 (2).pdf"), size), (other, 8)]
        );
        let q = |db: &mut SqlClient, s: &str| db.test_scalar(s).unwrap().unwrap_or(-1);
        let mut db = SqlClient::connect(&sql, &creds).unwrap();
        assert_eq!(q(&mut db, "SELECT COUNT(*) FROM dbo.NAS_FILE WHERE BLOB_STATUS = 'SUBIDO' AND BLOB_UPLOADED_AT IS NOT NULL AND BLOB_PATH LIKE '%/000123/%'"), 2);
        assert_eq!(q(&mut db, "SELECT COUNT(*) FROM dbo.NAS_FILE WHERE BLOB_STATUS = 'DIFERENTE'"), 1);
        let r = run_pass(&mut store, &connect, &blobs, &azure, later, &|| true).unwrap();
        assert_eq!((r.uploaded, r.failed), (0, 0), "{r:?}");

        // Clave equivocada: error que detiene, sin filtrar la clave.
        let bad = env("DESD_TEST_AZURE").replace("AccountKey=", "AccountKey=AAAA");
        let bad = AzureBlobs::new(&parse_connection_string(&bad).unwrap(), "expedientes").unwrap();
        assert!(matches!(bad.list("x"), Err(BlobError::Fatal(_))), "{:?}", bad.list("x"));
    }

    #[test]
    fn reiniciar_el_estado_vuelve_a_subir_todo() {
        let (_d, mut s) = store();
        let mut db = FakeNas::default();
        let r1 = scan(&mut s, &[("g1", "N1", 1, vec![("a.pdf", 2, 10)])]);
        sync(&mut s, &mut db, r1, &all_ok(), &opts()).unwrap();
        assert_eq!(s.nas_sync_counts().unwrap(), (1, 1));
        s.nas_reset_sync_state().unwrap();
        let r2 = scan(&mut s, &[("g1", "N1", 1, vec![("a.pdf", 2, 10)])]);
        let rep = sync(&mut s, &mut db, r2, &all_ok(), &opts()).unwrap();
        assert_eq!((rep.boxes_upserted, rep.files_upserted), (1, 1));
    }
}
