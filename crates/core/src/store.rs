//! Almacén SQLite local: resultados del escaneo, revisiones y aplicaciones (auditoría y reversión).

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{params, Connection};

use crate::review::{Action, ReviewRow};

pub fn now_str() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

#[derive(Debug, Clone)]
pub struct FileResult {
    pub path: String,
    pub loc_path: String,
    pub size: u64,
    pub mtime: i64,
    pub pages: Option<u32>,
    pub method: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct LocationRow {
    pub path: String,
    pub box_key: String,
    pub box_name: String,
    pub user: String,
    /// Servidor y recurso de red de la caja (`\\servidor` / `digitalizacion_g1`).
    pub host: String,
    pub share: String,
    /// Fecha de modificación de la carpeta de la caja (segundos Unix UTC).
    pub mtime: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct BoxRow {
    pub box_key: String,
    pub box_name: String,
    pub primary_path: String,
    pub user: String,
    pub share: String,
    pub is_duplicate: bool,
    pub locations_count: i64,
    pub files_count: i64,
    pub pages_total: i64,
    pub error_files: i64,
    pub size_bytes: i64,
    pub other_paths: String,
}

#[derive(Debug, Clone)]
pub struct FileRow {
    pub path: String,
    pub size: i64,
    pub pages: Option<i64>,
    pub method: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RunInfo {
    pub id: i64,
    pub started_at: String,
    pub finished_at: String,
    pub status: String,
    pub boxes: i64,
    pub files: i64,
    pub pages: i64,
    pub errors: i64,
}

#[derive(Debug, Clone)]
pub struct ApplicationInfo {
    pub id: i64,
    pub review_id: Option<i64>,
    pub applied_at: String,
    pub db_user: String,
    pub kind: String,
    pub ref_application: Option<i64>,
    pub rows_ok: i64,
    pub rows_skipped: i64,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct ApplicationRow {
    pub result_id: i32,
    pub empresa_id: i32,
    pub box_key: String,
    pub before_files: Option<i32>,
    pub before_items: Option<i32>,
    pub new_files: Option<i32>,
    pub new_items: Option<i32>,
    pub after_files: Option<i32>,
    pub after_items: Option<i32>,
    pub outcome: String,
    pub detail: String,
}

pub struct Store {
    pub(crate) conn: Connection,
}

/// ¿El fallo es solo que otro tenía la base ocupada? Se reintenta pronto.
pub fn is_busy(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<rusqlite::Error>().is_some_and(|e| e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)))
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS runs(
  id INTEGER PRIMARY KEY, started_at TEXT NOT NULL, finished_at TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL DEFAULT 'RUNNING', boxes INTEGER NOT NULL DEFAULT 0, files INTEGER NOT NULL DEFAULT 0,
  pages INTEGER NOT NULL DEFAULT 0, errors INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS locations(
  path TEXT PRIMARY KEY, box_key TEXT NOT NULL, box_name TEXT NOT NULL, user TEXT NOT NULL, last_run INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS idx_loc_box ON locations(box_key);
CREATE TABLE IF NOT EXISTS files(
  path TEXT PRIMARY KEY, loc_path TEXT NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
  pages INTEGER, method TEXT, error TEXT, last_run INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS idx_files_loc ON files(loc_path);
CREATE TABLE IF NOT EXISTS boxes(
  box_key TEXT PRIMARY KEY, box_name TEXT NOT NULL, primary_path TEXT NOT NULL, user TEXT NOT NULL,
  is_duplicate INTEGER NOT NULL, locations_count INTEGER NOT NULL, files_count INTEGER NOT NULL,
  pages_total INTEGER NOT NULL, error_files INTEGER NOT NULL, size_bytes INTEGER NOT NULL,
  other_paths TEXT NOT NULL DEFAULT '', run_id INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS reviews(
  id INTEGER PRIMARY KEY, created_at TEXT NOT NULL, run_id INTEGER, note TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS review_rows(
  review_id INTEGER NOT NULL, box_key TEXT NOT NULL, box_name TEXT NOT NULL, path TEXT NOT NULL, user TEXT NOT NULL,
  is_duplicate INTEGER NOT NULL, files_count INTEGER NOT NULL, pages_total INTEGER NOT NULL,
  result_id INTEGER, empresa_id INTEGER, db_status TEXT, sample_percent INTEGER,
  before_files INTEGER, before_items INTEGER, new_files INTEGER, new_items INTEGER,
  action TEXT NOT NULL, reason TEXT NOT NULL, selected INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS idx_rr_review ON review_rows(review_id);
CREATE TABLE IF NOT EXISTS applications(
  id INTEGER PRIMARY KEY, review_id INTEGER, applied_at TEXT NOT NULL, db_user TEXT NOT NULL,
  kind TEXT NOT NULL, ref_application INTEGER, rows_ok INTEGER NOT NULL DEFAULT 0,
  rows_skipped INTEGER NOT NULL DEFAULT 0, note TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS application_rows(
  application_id INTEGER NOT NULL, result_id INTEGER NOT NULL, empresa_id INTEGER NOT NULL, box_key TEXT NOT NULL,
  before_files INTEGER, before_items INTEGER, new_files INTEGER, new_items INTEGER,
  after_files INTEGER, after_items INTEGER, outcome TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '');
CREATE INDEX IF NOT EXISTS idx_ar_app ON application_rows(application_id);
-- Estado de lo ya subido a SQL Server (tablas NAS_BOX / NAS_FILE): permite subir solo diferencias.
CREATE TABLE IF NOT EXISTS nas_box_sync(
  loc_path TEXT PRIMARY KEY, host TEXT NOT NULL, share TEXT NOT NULL, box_id INTEGER NOT NULL,
  box_key TEXT NOT NULL, box_name TEXT NOT NULL, box_mtime INTEGER, active INTEGER NOT NULL DEFAULT 1);
CREATE TABLE IF NOT EXISTS nas_file_sync(
  path TEXT PRIMARY KEY, loc_path TEXT NOT NULL, host TEXT NOT NULL, share TEXT NOT NULL, size INTEGER NOT NULL,
  mtime INTEGER NOT NULL, pages INTEGER, error TEXT, active INTEGER NOT NULL DEFAULT 1);
CREATE INDEX IF NOT EXISTS idx_nfs_loc ON nas_file_sync(loc_path);
CREATE INDEX IF NOT EXISTS idx_nfs_share ON nas_file_sync(share, active);
-- Anomalías de estructura (carpetas mal nombradas, vacías, niveles de más…) con historial.
CREATE TABLE IF NOT EXISTS anomalies(
  kind TEXT NOT NULL, path TEXT NOT NULL, host TEXT NOT NULL DEFAULT '', share TEXT NOT NULL DEFAULT '',
  parent TEXT NOT NULL DEFAULT '', user_folder TEXT NOT NULL DEFAULT '', severity TEXT NOT NULL,
  detail TEXT NOT NULL DEFAULT '', suggestion TEXT NOT NULL DEFAULT '', item_count INTEGER NOT NULL DEFAULT 0,
  dir_mtime INTEGER, first_seen TEXT NOT NULL, last_seen TEXT NOT NULL, last_run INTEGER NOT NULL,
  resolved_at TEXT, PRIMARY KEY(kind, path));
CREATE INDEX IF NOT EXISTS idx_anom_share ON anomalies(host, share, resolved_at);
-- Subida a Azure: qué pasó con cada archivo y por qué.
CREATE TABLE IF NOT EXISTS blob_state(
  path TEXT PRIMARY KEY, file_id INTEGER NOT NULL, box_key TEXT NOT NULL, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
  target TEXT NOT NULL DEFAULT '', status TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '', attempts INTEGER NOT NULL DEFAULT 0,
  next_try INTEGER NOT NULL DEFAULT 0, sql_status TEXT NOT NULL DEFAULT '', current INTEGER NOT NULL DEFAULT 1,
  updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

/// Columnas añadidas después de la primera versión: se agregan a bases SQLite ya existentes.
const MIGRATIONS: &[(&str, &str, &str)] = &[
    ("locations", "host", "TEXT NOT NULL DEFAULT ''"),
    ("locations", "share", "TEXT NOT NULL DEFAULT ''"),
    ("locations", "box_mtime", "INTEGER"),
    ("boxes", "share", "TEXT NOT NULL DEFAULT ''"),
];

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).with_context(|| format!("creando {}", p.display()))?;
        }
        let mut conn = Connection::open(path).with_context(|| format!("abriendo {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
        conn.execute_batch(SCHEMA)?;
        for (table, column, decl) in MIGRATIONS {
            let exists = conn
                .prepare(&format!("PRAGMA table_info({table})"))?
                .query_map([], |r| r.get::<_, String>(1))?
                .any(|c| c.is_ok_and(|c| c == *column));
            if !exists {
                conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"), [])?;
            }
        }
        Ok(Self { conn })
    }

    /// Cuánto esperar a que otro termine de escribir (10 s por defecto). El agente espera más: sincroniza
    /// y sube a la vez sobre la misma base.
    pub fn wait_for_lock(&self, wait: std::time::Duration) -> Result<()> {
        Ok(self.conn.busy_timeout(wait)?)
    }

    // ───── escaneo ─────

    pub fn begin_run(&self) -> Result<i64> {
        self.conn.execute("INSERT INTO runs(started_at) VALUES (?1)", params![now_str()])?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Caché `ruta → (tamaño, mtime, páginas)` solo de archivos ya contados con éxito.
    pub fn load_cache(&self) -> Result<HashMap<String, (u64, i64, u32)>> {
        let mut st = self.conn.prepare("SELECT path, size, mtime, pages FROM files WHERE pages IS NOT NULL AND error IS NULL")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)?, r.get::<_, i64>(3)? as u32)))?;
        let mut map = HashMap::new();
        for r in rows {
            let (p, s, m, n) = r?;
            map.insert(p, (s, m, n));
        }
        Ok(map)
    }

    pub fn write_files(&mut self, run_id: i64, items: &[FileResult]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO files(path, loc_path, size, mtime, pages, method, error, last_run) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(path) DO UPDATE SET loc_path=excluded.loc_path, size=excluded.size, mtime=excluded.mtime,
                   pages=excluded.pages,
                   method=CASE WHEN excluded.method = 'cache' THEN files.method ELSE excluded.method END,
                   error=excluded.error, last_run=excluded.last_run",
            )?;
            for f in items {
                st.execute(params![f.path, f.loc_path, f.size as i64, f.mtime, f.pages, f.method, f.error, run_id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn write_locations(&mut self, run_id: i64, items: &[LocationRow]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO locations(path, box_key, box_name, user, last_run, host, share, box_mtime) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(path) DO UPDATE SET box_key=excluded.box_key, box_name=excluded.box_name, user=excluded.user,
                   last_run=excluded.last_run, host=excluded.host, share=excluded.share, box_mtime=excluded.box_mtime",
            )?;
            for l in items {
                st.execute(params![l.path, l.box_key, l.box_name, l.user, run_id, l.host, l.share, l.mtime])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Cierra el escaneo. Si fue completo calcula los agregados por caja.
    pub fn finish_run(&mut self, run_id: i64, completed: bool) -> Result<RunInfo> {
        if completed {
            self.aggregate(run_id)?;
        }
        let (boxes, files, pages, errors) = if completed {
            self.conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(files_count),0), COALESCE(SUM(pages_total),0), COALESCE(SUM(error_files),0) FROM boxes",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)),
            )?
        } else {
            (0, 0, 0, 0)
        };
        self.conn.execute(
            "UPDATE runs SET finished_at=?1, status=?2, boxes=?3, files=?4, pages=?5, errors=?6 WHERE id=?7",
            params![now_str(), if completed { "COMPLETED" } else { "CANCELLED" }, boxes, files, pages, errors, run_id],
        )?;
        self.run_info(run_id)
    }

    fn aggregate(&mut self, run_id: i64) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM boxes", [])?;
        tx.execute(
            "INSERT INTO boxes(box_key, box_name, primary_path, user, share, is_duplicate, locations_count, files_count,
                               pages_total, error_files, size_bytes, other_paths, run_id)
             SELECT r.box_key, r.box_name, r.path, r.user, r.share, r.cnt > 1, r.cnt,
                    COUNT(f.path), COALESCE(SUM(f.pages), 0),
                    COALESCE(SUM(CASE WHEN f.error IS NOT NULL OR f.pages IS NULL THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(f.size), 0),
                    COALESCE((SELECT group_concat(l.path, ' | ') FROM locations l
                              WHERE l.box_key = r.box_key AND l.last_run = ?1 AND l.path <> r.path), ''),
                    ?1
             FROM (SELECT box_key, box_name, path, user, share,
                          ROW_NUMBER() OVER (PARTITION BY box_key ORDER BY lower(user), lower(path)) AS rn,
                          COUNT(*) OVER (PARTITION BY box_key) AS cnt
                   FROM locations WHERE last_run = ?1) r
             LEFT JOIN files f ON f.loc_path = r.path AND f.last_run = ?1
             WHERE r.rn = 1
             GROUP BY r.box_key",
            params![run_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn run_info(&self, run_id: i64) -> Result<RunInfo> {
        Ok(self.conn.query_row(
            "SELECT id, started_at, finished_at, status, boxes, files, pages, errors FROM runs WHERE id=?1",
            params![run_id],
            map_run,
        )?)
    }

    pub fn last_completed_run(&self) -> Result<Option<RunInfo>> {
        let mut st = self.conn.prepare(
            "SELECT id, started_at, finished_at, status, boxes, files, pages, errors FROM runs WHERE status='COMPLETED' ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = st.query_map([], map_run)?;
        Ok(rows.next().transpose()?)
    }

    // ───── consulta ─────

    pub fn list_boxes(&self) -> Result<Vec<BoxRow>> {
        let mut st = self.conn.prepare(
            "SELECT box_key, box_name, primary_path, user, is_duplicate, locations_count, files_count, pages_total,
                    error_files, size_bytes, other_paths, share FROM boxes ORDER BY box_key",
        )?;
        let rows = st.query_map([], |r| {
            Ok(BoxRow {
                box_key: r.get(0)?,
                box_name: r.get(1)?,
                primary_path: r.get(2)?,
                user: r.get(3)?,
                is_duplicate: r.get::<_, i64>(4)? != 0,
                locations_count: r.get(5)?,
                files_count: r.get(6)?,
                pages_total: r.get(7)?,
                error_files: r.get(8)?,
                size_bytes: r.get(9)?,
                other_paths: r.get(10)?,
                share: r.get(11)?,
            })
        })?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    pub fn list_files(&self, loc_path: &str) -> Result<Vec<FileRow>> {
        let mut st = self.conn.prepare("SELECT path, size, pages, method, error FROM files WHERE loc_path=?1 ORDER BY path")?;
        let rows = st.query_map(params![loc_path], |r| {
            Ok(FileRow { path: r.get(0)?, size: r.get(1)?, pages: r.get(2)?, method: r.get(3)?, error: r.get(4)? })
        })?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    // ───── revisiones ─────

    pub fn save_review(&mut self, run_id: Option<i64>, rows: &[ReviewRow]) -> Result<i64> {
        let tx = self.conn.transaction()?;
        tx.execute("INSERT INTO reviews(created_at, run_id) VALUES (?1, ?2)", params![now_str(), run_id])?;
        let id = tx.last_insert_rowid();
        {
            let mut st = tx.prepare(
                "INSERT INTO review_rows(review_id, box_key, box_name, path, user, is_duplicate, files_count, pages_total,
                   result_id, empresa_id, db_status, sample_percent, before_files, before_items, new_files, new_items,
                   action, reason, selected) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
            )?;
            for r in rows {
                st.execute(params![
                    id, r.box_key, r.box_name, r.path, r.user, r.is_duplicate, r.files_count, r.pages_total, r.result_id,
                    r.empresa_id, r.db_status, r.sample_percent, r.before_files, r.before_items, r.new_files, r.new_items,
                    r.action.as_str(), r.reason, r.selected
                ])?;
            }
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn load_review(&self, review_id: i64) -> Result<Vec<ReviewRow>> {
        let mut st = self.conn.prepare(
            "SELECT box_key, box_name, path, user, is_duplicate, files_count, pages_total, result_id, empresa_id, db_status,
                    sample_percent, before_files, before_items, new_files, new_items, action, reason, selected
             FROM review_rows WHERE review_id=?1 ORDER BY rowid",
        )?;
        let rows = st.query_map(params![review_id], |r| {
            Ok(ReviewRow {
                box_key: r.get(0)?,
                box_name: r.get(1)?,
                path: r.get(2)?,
                user: r.get(3)?,
                is_duplicate: r.get::<_, i64>(4)? != 0,
                files_count: r.get(5)?,
                pages_total: r.get(6)?,
                result_id: r.get(7)?,
                empresa_id: r.get(8)?,
                db_status: r.get(9)?,
                sample_percent: r.get(10)?,
                before_files: r.get(11)?,
                before_items: r.get(12)?,
                new_files: r.get(13)?,
                new_items: r.get(14)?,
                action: Action::parse(&r.get::<_, String>(15)?),
                reason: r.get(16)?,
                selected: r.get::<_, i64>(17)? != 0,
                items_factor: None,
                db_pages: None,
                file_pages: None,
            })
        })?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    // ───── aplicaciones ─────

    pub fn save_application(
        &mut self,
        review_id: Option<i64>,
        db_user: &str,
        kind: &str,
        ref_application: Option<i64>,
        note: &str,
        rows: &[ApplicationRow],
    ) -> Result<i64> {
        let ok = rows.iter().filter(|r| r.outcome == "APLICADA").count() as i64;
        let skipped = rows.len() as i64 - ok;
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO applications(review_id, applied_at, db_user, kind, ref_application, rows_ok, rows_skipped, note)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![review_id, now_str(), db_user, kind, ref_application, ok, skipped, note],
        )?;
        let id = tx.last_insert_rowid();
        {
            let mut st = tx.prepare(
                "INSERT INTO application_rows(application_id, result_id, empresa_id, box_key, before_files, before_items,
                   new_files, new_items, after_files, after_items, outcome, detail) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            )?;
            for r in rows {
                st.execute(params![
                    id, r.result_id, r.empresa_id, r.box_key, r.before_files, r.before_items, r.new_files, r.new_items,
                    r.after_files, r.after_items, r.outcome, r.detail
                ])?;
            }
        }
        tx.commit()?;
        Ok(id)
    }

    pub fn list_applications(&self) -> Result<Vec<ApplicationInfo>> {
        let mut st = self.conn.prepare(
            "SELECT id, review_id, applied_at, db_user, kind, ref_application, rows_ok, rows_skipped, note FROM applications ORDER BY id DESC",
        )?;
        let rows = st.query_map([], |r| {
            Ok(ApplicationInfo {
                id: r.get(0)?,
                review_id: r.get(1)?,
                applied_at: r.get(2)?,
                db_user: r.get(3)?,
                kind: r.get(4)?,
                ref_application: r.get(5)?,
                rows_ok: r.get(6)?,
                rows_skipped: r.get(7)?,
                note: r.get(8)?,
            })
        })?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    pub fn load_application_rows(&self, application_id: i64) -> Result<Vec<ApplicationRow>> {
        let mut st = self.conn.prepare(
            "SELECT result_id, empresa_id, box_key, before_files, before_items, new_files, new_items, after_files, after_items, outcome, detail
             FROM application_rows WHERE application_id=?1 ORDER BY rowid",
        )?;
        let rows = st.query_map(params![application_id], |r| {
            Ok(ApplicationRow {
                result_id: r.get(0)?,
                empresa_id: r.get(1)?,
                box_key: r.get(2)?,
                before_files: r.get(3)?,
                before_items: r.get(4)?,
                new_files: r.get(5)?,
                new_items: r.get(6)?,
                after_files: r.get(7)?,
                after_items: r.get(8)?,
                outcome: r.get(9)?,
                detail: r.get(10)?,
            })
        })?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    /// ¿Esta aplicación ya fue revertida por otra?
    pub fn is_reverted(&self, application_id: i64) -> Result<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM applications WHERE kind='REVERTIR' AND ref_application=?1",
            params![application_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }
}

fn map_run(r: &rusqlite::Row<'_>) -> rusqlite::Result<RunInfo> {
    Ok(RunInfo {
        id: r.get(0)?,
        started_at: r.get(1)?,
        finished_at: r.get(2)?,
        status: r.get(3)?,
        boxes: r.get(4)?,
        files: r.get(5)?,
        pages: r.get(6)?,
        errors: r.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_ocupada_se_reconoce_y_se_espera() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("t.db");
        let s = Store::open(&path).unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        s.wait_for_lock(std::time::Duration::ZERO).unwrap();
        assert!(is_busy(&s.set_meta("k", "v").unwrap_err()));
        s.wait_for_lock(std::time::Duration::from_secs(30)).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            other.execute_batch("COMMIT").unwrap();
        });
        s.set_meta("k", "v").unwrap();
        release.join().unwrap();
        assert!(!is_busy(&anyhow::anyhow!("otra cosa")));
    }

    fn file(path: &str, loc: &str, size: u64, pages: Option<u32>, err: Option<&str>) -> FileResult {
        FileResult {
            path: path.into(),
            loc_path: loc.into(),
            size,
            mtime: 100,
            pages,
            method: pages.map(|_| "tail".to_string()),
            error: err.map(String::from),
        }
    }

    #[test]
    fn agrega_por_caja_con_duplicadas_y_errores() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::open(&dir.path().join("t.db")).unwrap();
        let run = s.begin_run().unwrap();
        s.write_locations(run, &[
            LocationRow { path: "/b/N1".into(), box_key: "N1".into(), box_name: "N1".into(), user: "bob".into(), ..Default::default() },
            LocationRow { path: "/a/N1".into(), box_key: "N1".into(), box_name: "N1".into(), user: "alice".into(), ..Default::default() },
            LocationRow { path: "/a/N2".into(), box_key: "N2".into(), box_name: "N2".into(), user: "alice".into(), ..Default::default() },
        ]).unwrap();
        s.write_files(run, &[
            file("/a/N1/1.pdf", "/a/N1", 10, Some(3), None),
            file("/a/N1/2.pdf", "/a/N1", 20, Some(4), None),
            file("/b/N1/1.pdf", "/b/N1", 10, Some(3), None),
            file("/a/N2/1.pdf", "/a/N2", 5, Some(2), None),
            file("/a/N2/2.pdf", "/a/N2", 0, None, Some("archivo vacío")),
        ]).unwrap();
        let info = s.finish_run(run, true).unwrap();
        assert_eq!((info.boxes, info.files, info.pages, info.errors), (2, 4, 9, 1));

        let boxes = s.list_boxes().unwrap();
        let n1 = &boxes[0];
        assert_eq!(n1.primary_path, "/a/N1"); // alice antes que bob
        assert!(n1.is_duplicate);
        assert_eq!((n1.files_count, n1.pages_total, n1.error_files), (2, 7, 0));
        assert_eq!(n1.other_paths, "/b/N1");
        let n2 = &boxes[1];
        assert_eq!((n2.files_count, n2.pages_total, n2.error_files), (2, 2, 1));
        assert_eq!(s.list_files("/a/N1").unwrap().len(), 2);
    }

    #[test]
    fn cache_y_archivos_desaparecidos() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::open(&dir.path().join("t.db")).unwrap();
        let r1 = s.begin_run().unwrap();
        s.write_locations(r1, &[LocationRow { path: "/a/N1".into(), box_key: "N1".into(), box_name: "N1".into(), user: "u".into(), ..Default::default() }]).unwrap();
        s.write_files(r1, &[file("/a/N1/1.pdf", "/a/N1", 10, Some(3), None), file("/a/N1/2.pdf", "/a/N1", 10, Some(5), None)]).unwrap();
        s.finish_run(r1, true).unwrap();
        let cache = s.load_cache().unwrap();
        assert_eq!(cache["/a/N1/1.pdf"], (10, 100, 3));

        // segundo escaneo: el archivo 2 ya no existe
        let r2 = s.begin_run().unwrap();
        s.write_locations(r2, &[LocationRow { path: "/a/N1".into(), box_key: "N1".into(), box_name: "N1".into(), user: "u".into(), ..Default::default() }]).unwrap();
        s.write_files(r2, &[file("/a/N1/1.pdf", "/a/N1", 10, Some(3), None)]).unwrap();
        let info = s.finish_run(r2, true).unwrap();
        assert_eq!((info.files, info.pages), (1, 3));
        assert_eq!(s.last_completed_run().unwrap().unwrap().id, r2);
    }

    #[test]
    fn revision_y_aplicacion_se_guardan() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::open(&dir.path().join("t.db")).unwrap();
        let rows = vec![ReviewRow {
            box_key: "N1".into(), box_name: "N1".into(), path: "/a".into(), user: "u".into(), is_duplicate: false,
            files_count: 2, pages_total: 9, result_id: Some(7), empresa_id: Some(1), db_status: Some("COMPLETED".into()),
            sample_percent: None, before_files: None, before_items: Some(1), new_files: Some(2), new_items: Some(9),
            action: Action::Update, reason: String::new(), selected: true, items_factor: None, db_pages: None, file_pages: None,
        }];
        let id = s.save_review(Some(1), &rows).unwrap();
        let back = s.load_review(id).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].action, Action::Update);
        assert_eq!(back[0].before_files, None);
        assert_eq!(back[0].before_items, Some(1));

        let app = s.save_application(Some(id), "sa", "APLICAR", None, "", &[ApplicationRow {
            result_id: 7, empresa_id: 1, box_key: "N1".into(), before_files: None, before_items: Some(1),
            new_files: Some(2), new_items: Some(9), after_files: Some(2), after_items: Some(9),
            outcome: "APLICADA".into(), detail: String::new(),
        }]).unwrap();
        assert!(!s.is_reverted(app).unwrap());
        s.save_application(Some(id), "sa", "REVERTIR", Some(app), "", &[]).unwrap();
        assert!(s.is_reverted(app).unwrap());
        let apps = s.list_applications().unwrap();
        assert_eq!(apps.len(), 2);
        assert_eq!(apps.iter().find(|a| a.id == app).unwrap().rows_ok, 1);
        assert_eq!(s.load_application_rows(app).unwrap()[0].after_items, Some(9));
    }
}
