//! Estado local (SQLite del agente) de la subida a Azure: qué pasó con cada archivo y por qué.

use std::collections::HashMap;

use anyhow::Result;
use rusqlite::{params, OptionalExtension};

use crate::store::{now_str, Store};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlobStatus {
    #[default]
    Pendiente,
    Subido,
    YaEstaba,
    Diferente,
    CambioDespues,
    Retenido,
    Error,
}

impl BlobStatus {
    pub const ALL: [BlobStatus; 7] = [Self::Pendiente, Self::Subido, Self::YaEstaba, Self::Diferente, Self::CambioDespues, Self::Retenido, Self::Error];

    pub fn code(self) -> &'static str {
        match self {
            Self::Pendiente => "PENDIENTE",
            Self::Subido => "SUBIDO",
            Self::YaEstaba => "YA_ESTABA",
            Self::Diferente => "DIFERENTE",
            Self::CambioDespues => "CAMBIO_DESPUES",
            Self::Retenido => "RETENIDO",
            Self::Error => "ERROR",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pendiente => "Pendiente",
            Self::Subido => "Subido",
            Self::YaEstaba => "Ya estaba (mismo tamaño)",
            Self::Diferente => "En Azure hay uno diferente",
            Self::CambioDespues => "Cambió después de subir",
            Self::Retenido => "Retenido",
            Self::Error => "Error",
        }
    }

    pub fn from_code(c: &str) -> Self {
        Self::ALL.into_iter().find(|s| s.code() == c).unwrap_or_default()
    }

    /// Hay un blob en Azure para este archivo.
    pub fn in_azure(self) -> bool {
        matches!(self, Self::Subido | Self::YaEstaba | Self::Diferente | Self::CambioDespues)
    }
}

#[derive(Debug, Clone, Default)]
pub struct BlobState {
    pub path: String,
    pub file_id: i64,
    pub box_key: String,
    pub size: u64,
    pub mtime: i64,
    /// `contenedor/ruta`.
    pub target: String,
    pub status: BlobStatus,
    pub detail: String,
    pub attempts: u32,
    pub next_try: i64,
}

impl Store {
    pub fn blob_states(&self) -> Result<HashMap<String, BlobState>> {
        let mut st = self.conn.prepare("SELECT path, file_id, box_key, size, mtime, target, status, detail, attempts, next_try FROM blob_state")?;
        let rows = st.query_map([], |r| {
            Ok(BlobState {
                path: r.get(0)?,
                file_id: r.get(1)?,
                box_key: r.get(2)?,
                size: r.get::<_, i64>(3)? as u64,
                mtime: r.get(4)?,
                target: r.get(5)?,
                status: BlobStatus::from_code(&r.get::<_, String>(6)?),
                detail: r.get(7)?,
                attempts: r.get(8)?,
                next_try: r.get(9)?,
            })
        })?;
        let mut out = HashMap::new();
        for r in rows {
            let r = r?;
            out.insert(r.path.clone(), r);
        }
        Ok(out)
    }

    /// Guarda la foto de una pasada: `rows` son los archivos vigentes. Los que ya no lo son se olvidan,
    /// salvo los que están en Azure (queda su historial, fuera de los contadores).
    pub fn blob_save_plan(&mut self, rows: &[BlobState]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("UPDATE blob_state SET current = 0", [])?;
        for r in rows {
            upsert(&tx, r)?;
        }
        tx.execute("DELETE FROM blob_state WHERE current = 0 AND status NOT IN ('SUBIDO','YA_ESTABA','DIFERENTE','CAMBIO_DESPUES')", [])?;
        tx.commit()?;
        Ok(())
    }

    pub fn blob_save(&mut self, row: &BlobState) -> Result<()> {
        upsert(&self.conn, row)
    }

    /// Estados que todavía no se anotaron en SQL Server: `(NAS_FILE_ID, ruta del blob, estado, ruta local)`.
    pub fn blob_unsynced(&self) -> Result<Vec<(i64, String, String, String)>> {
        let mut st = self.conn.prepare(
            "SELECT file_id, target, status, path FROM blob_state
             WHERE current = 1 AND status IN ('SUBIDO','YA_ESTABA','DIFERENTE','CAMBIO_DESPUES') AND sql_status <> status",
        )?;
        let rows = st.query_map([], |r| {
            let target: String = r.get(1)?;
            let blob = target.split_once('/').map(|(_, b)| b.to_string()).unwrap_or(target);
            Ok((r.get(0)?, blob, r.get(2)?, r.get(3)?))
        })?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    pub fn blob_mark_synced(&mut self, rows: &[(i64, String, String, String)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (_, _, status, path) in rows {
            tx.execute("UPDATE blob_state SET sql_status = ?2 WHERE path = ?1", params![path, status])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// `(estado, archivos, bytes)` de lo vigente.
    pub fn blob_counts(&self) -> Result<Vec<(BlobStatus, u64, u64)>> {
        let mut st = self.conn.prepare("SELECT status, COUNT(*), IFNULL(SUM(size), 0) FROM blob_state WHERE current = 1 GROUP BY status")?;
        let rows = st.query_map([], |r| Ok((BlobStatus::from_code(&r.get::<_, String>(0)?), r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64)))?;
        rows.collect::<std::result::Result<_, _>>().map_err(Into::into)
    }

    /// Lo que no está bien en Azure (pendiente, retenido, diferente, con error…), con su motivo.
    pub fn blob_problems(&self, limit: usize) -> Result<Vec<BlobState>> {
        let mut all: Vec<BlobState> = self
            .blob_current()?
            .into_iter()
            .filter(|r| !matches!(r.status, BlobStatus::Subido | BlobStatus::YaEstaba))
            .collect();
        all.sort_by(|a, b| (a.status.code(), &a.detail, &a.path).cmp(&(b.status.code(), &b.detail, &b.path)));
        all.truncate(limit);
        Ok(all)
    }

    fn blob_current(&self) -> Result<Vec<BlobState>> {
        let mut st = self.conn.prepare("SELECT path FROM blob_state WHERE current = 1")?;
        let current: std::collections::HashSet<String> = st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
        Ok(self.blob_states()?.into_values().filter(|r| current.contains(&r.path)).collect())
    }

    /// Cuándo toca el próximo reintento de lo que falló y aún no agotó `max_attempts`.
    pub fn blob_next_retry(&self, max_attempts: u32) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT MIN(next_try) FROM blob_state WHERE current = 1 AND status = 'ERROR' AND attempts < ?1",
            params![max_attempts],
            |r| r.get(0),
        )?)
    }

    /// Corrige el estado sin devolver a los contadores un registro del historial.
    pub fn blob_correct(&mut self, path: &str, status: BlobStatus, detail: &str) -> Result<()> {
        self.conn.execute("UPDATE blob_state SET status = ?2, detail = ?3 WHERE path = ?1", params![path, status.code(), detail])?;
        Ok(())
    }

    /// El blob ya no está en Azure: vuelve a quedar pendiente (y se anotará de nuevo en SQL al subirlo).
    pub fn blob_lost(&mut self, path: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE blob_state SET status = 'PENDIENTE', sql_status = '', detail = 'Ya no estaba en Azure', attempts = 0, next_try = 0 WHERE path = ?1",
            params![path],
        )?;
        Ok(())
    }

    /// Vuelve a escribir en SQL el estado de todo lo subido (por si allí se cambió a mano).
    pub fn blob_resync(&mut self) -> Result<()> {
        self.conn.execute("UPDATE blob_state SET sql_status = ''", [])?;
        Ok(())
    }

    /// Lo que falló se puede reintentar ya, contando de cero (lo pide una subida manual).
    pub fn blob_retry_now(&mut self) -> Result<()> {
        self.conn.execute("UPDATE blob_state SET next_try = 0, attempts = 0 WHERE status = 'ERROR'", [])?;
        Ok(())
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get(0)).optional()?)
    }
}

fn upsert(conn: &rusqlite::Connection, r: &BlobState) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO blob_state(path, file_id, box_key, size, mtime, target, status, detail, attempts, next_try, current, updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,1,?11)
         ON CONFLICT(path) DO UPDATE SET file_id=excluded.file_id, box_key=excluded.box_key, size=excluded.size,
           mtime=excluded.mtime, target=excluded.target, status=excluded.status, detail=excluded.detail,
           attempts=excluded.attempts, next_try=excluded.next_try, current=1, updated_at=excluded.updated_at,
           sql_status=CASE WHEN blob_state.target <> excluded.target OR blob_state.file_id <> excluded.file_id THEN '' ELSE blob_state.sql_status END",
    )?
    .execute(params![r.path, r.file_id, r.box_key, r.size as i64, r.mtime, r.target, r.status.code(), r.detail, r.attempts, r.next_try, now_str()])?;
    Ok(())
}

/// Una de las carpetas de una caja duplicada.
#[derive(Debug, Clone)]
pub struct DuplicateCopy {
    pub box_key: String,
    pub path: String,
    pub user: String,
    pub share: String,
    pub files: usize,
    /// PDF más reciente (segundos Unix); 0 si no tiene.
    pub newest: i64,
    /// Es la copia que se sube a Azure.
    pub chosen: bool,
}

impl Store {
    /// Todas las rutas de cada caja duplicada vigente, ordenadas por caja y de la que tiene más PDFs a la que menos.
    pub fn duplicate_copies(&self) -> Result<Vec<DuplicateCopy>> {
        let mut st = self.conn.prepare(
            "SELECT a.path, IFNULL(l.box_key, ''), a.user_folder, a.share, f.path, f.size, f.mtime
             FROM anomalies a
             LEFT JOIN locations l ON l.path = a.path
             LEFT JOIN files f ON f.loc_path = a.path AND f.last_run = l.last_run
             WHERE a.kind = 'CAJA_DUPLICADA' AND a.resolved_at IS NULL",
        )?;
        let mut copies: std::collections::BTreeMap<String, (DuplicateCopy, Vec<(String, u64, i64)>)> = Default::default();
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let path: String = r.get(0)?;
            let mut key: String = r.get(1)?;
            if key.is_empty() {
                key = crate::normalize_box(path.rsplit(['\\', '/']).next().unwrap_or(&path));
            }
            let entry = copies.entry(path.clone()).or_insert_with(|| {
                let copy = DuplicateCopy { box_key: key, path: path.clone(), user: String::new(), share: String::new(), files: 0, newest: 0, chosen: false };
                (copy, Vec::new())
            });
            entry.0.user = r.get(2)?;
            entry.0.share = r.get(3)?;
            if let Some(file) = r.get::<_, Option<String>>(4)? {
                let (size, mtime): (i64, i64) = (r.get(5)?, r.get(6)?);
                let rel = file.strip_prefix(&path).unwrap_or(&file).trim_start_matches(['\\', '/']);
                let rel = if rel.to_ascii_lowercase().ends_with(".pdf") { &rel[..rel.len() - 4] } else { rel };
                entry.1.push((rel.to_string(), size as u64, mtime));
                entry.0.files += 1;
                entry.0.newest = entry.0.newest.max(mtime);
            }
        }
        let mut chosen = std::collections::HashSet::new();
        let mut by_box: std::collections::BTreeMap<&str, Vec<crate::azure_plan::Copy>> = Default::default();
        for (path, (copy, files)) in &copies {
            by_box.entry(&copy.box_key).or_default().push((path.as_str(), files.clone()));
        }
        for list in by_box.values() {
            chosen.extend(crate::azure_plan::winning_copy(list).map(str::to_string));
        }
        let mut out: Vec<DuplicateCopy> = copies.into_values().map(|(c, _)| c).collect();
        for c in &mut out {
            c.chosen = chosen.contains(&c.path);
        }
        out.sort_by(|a, b| a.box_key.cmp(&b.box_key).then(b.files.cmp(&a.files)).then(b.newest.cmp(&a.newest)).then(a.path.cmp(&b.path)));
        Ok(out)
    }
}
