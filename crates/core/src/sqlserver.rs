//! Acceso a SQL Server (tiberius): lectura de `result_status`, aplicación y reversión con guarda optimista.

use std::collections::{BTreeMap, HashMap};

use anyhow::{anyhow, Context, Result};
use tiberius::{AuthMethod, Client, Config as TdsConfig, EncryptionLevel, ToSql};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::azure_plan::{NasFile, Planimetria};
use crate::config::SqlConfig;
use crate::normalize_box;
use crate::review::DbRow;
use crate::upload::BlobMark;

/// Credenciales del admin de la BD: solo viven en memoria.
#[derive(Clone)]
pub struct Credentials {
    pub user: String,
    pub password: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials").field("user", &self.user).field("password", &"***").finish()
    }
}

/// Cambio a escribir, con el valor que se espera encontrar (guarda contra cambios concurrentes).
#[derive(Debug, Clone)]
pub struct UpdateReq {
    pub result_id: i32,
    pub empresa_id: i32,
    pub guard_files: Option<i32>,
    pub guard_items: Option<i32>,
    pub set_files: Option<i32>,
    pub set_items: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    Applied,
    /// El valor en BD no era el esperado (cambió desde la revisión): no se tocó.
    Conflict,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct UpdateOutcome {
    pub result_id: i32,
    pub empresa_id: i32,
    pub after_files: Option<i32>,
    pub after_items: Option<i32>,
    pub status: UpdateStatus,
}

pub type Values = (Option<i32>, Option<i32>);

/// Operaciones de BD que usa el servicio (permite probar la lógica con una BD falsa).
pub trait Db {
    fn can_update(&mut self) -> Result<bool>;
    fn fetch_rows(&mut self, empresa: Option<i32>) -> Result<Vec<DbRow>>;
    fn fetch_current(&mut self, ids: &[(i32, i32)]) -> Result<HashMap<(i32, i32), Values>>;
    fn apply(&mut self, reqs: &[UpdateReq], on_progress: &mut dyn FnMut(usize, usize)) -> Result<Vec<UpdateOutcome>>;
}

impl Db for SqlClient {
    fn can_update(&mut self) -> Result<bool> {
        SqlClient::can_update(self)
    }
    fn fetch_rows(&mut self, empresa: Option<i32>) -> Result<Vec<DbRow>> {
        SqlClient::fetch_rows(self, empresa)
    }
    fn fetch_current(&mut self, ids: &[(i32, i32)]) -> Result<HashMap<(i32, i32), Values>> {
        SqlClient::fetch_current(self, ids)
    }
    fn apply(&mut self, reqs: &[UpdateReq], on_progress: &mut dyn FnMut(usize, usize)) -> Result<Vec<UpdateOutcome>> {
        SqlClient::apply(self, reqs, |a, b| on_progress(a, b))
    }
}

pub struct SqlClient {
    rt: tokio::runtime::Runtime,
    client: Client<Compat<TcpStream>>,
}

const CHUNK: usize = 250; // 6 parámetros por fila → 1500 < 2100

impl SqlClient {
    pub fn connect(cfg: &SqlConfig, creds: &Credentials) -> Result<Self> {
        if cfg.host.trim().is_empty() {
            return Err(anyhow!("falta el servidor SQL"));
        }
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let mut c = TdsConfig::new();
        c.host(cfg.host.trim());
        c.port(cfg.port);
        if !cfg.database.trim().is_empty() {
            c.database(cfg.database.trim());
        }
        c.authentication(AuthMethod::sql_server(creds.user.clone(), creds.password.clone()));
        c.application_name("desd-extractor");
        if cfg.trust_cert {
            c.trust_cert();
        }
        c.encryption(if cfg.encrypt { EncryptionLevel::Required } else { EncryptionLevel::NotSupported });
        let client = rt.block_on(async {
            let tcp = TcpStream::connect(c.get_addr()).await.context("no se pudo conectar al servidor SQL")?;
            tcp.set_nodelay(true)?;
            Client::connect(c, tcp.compat_write()).await.context("login SQL rechazado o error TLS")
        })?;
        Ok(Self { rt, client })
    }

    /// `true` si el login puede hacer UPDATE sobre `result_status`.
    pub fn can_update(&mut self) -> Result<bool> {
        let Self { rt, client } = self;
        rt.block_on(async {
            let row = client
                .simple_query("SELECT CAST(ISNULL(HAS_PERMS_BY_NAME('dbo.result_status', 'OBJECT', 'UPDATE'), 0) AS int)")
                .await?
                .into_row()
                .await?;
            Ok(row.and_then(|r| r.get::<i32, _>(0)).unwrap_or(0) == 1)
        })
    }

    pub fn server_info(&mut self) -> Result<String> {
        let Self { rt, client } = self;
        rt.block_on(async {
            let row = client
                .simple_query("SELECT CAST(DB_NAME() AS nvarchar(128)), CAST(SUSER_SNAME() AS nvarchar(128))")
                .await?
                .into_row()
                .await?
                .ok_or_else(|| anyhow!("sin respuesta"))?;
            Ok(format!("BD {} · usuario {}", row.get::<&str, _>(0).unwrap_or("?"), row.get::<&str, _>(1).unwrap_or("?")))
        })
    }

    /// Filas de `result_status` con las cajas (`result_file.carpeta`) de cada result. Solo lectura.
    pub fn fetch_rows(&mut self, empresa: Option<i32>) -> Result<Vec<DbRow>> {
        let Self { rt, client } = self;
        let sql = "SELECT s.result_id, s.empresa_id, CAST(s.[status] AS nvarchar(16)), s.total_files, s.total_items_expected,
                          s.sample_percent, CAST(f.carpeta AS nvarchar(50)),
                          CAST(s.models AS nvarchar(250)), s.total_pages, t.n, t.p
                   FROM dbo.result_status s
                   JOIN dbo.[result] r ON r.id = s.result_id AND r.empresa_id = s.empresa_id AND r.deleted_at IS NULL
                   LEFT JOIN (SELECT result_id, empresa_id, CAST(COUNT(*) AS bigint) AS n, CAST(SUM(CAST(pages AS bigint)) AS bigint) AS p
                              FROM dbo.result_file GROUP BY result_id, empresa_id) t
                          ON t.result_id = s.result_id AND t.empresa_id = s.empresa_id
                   LEFT JOIN (SELECT DISTINCT result_id, empresa_id, UPPER(LTRIM(RTRIM(carpeta))) AS carpeta
                              FROM dbo.result_file
                              WHERE carpeta IS NOT NULL AND LTRIM(RTRIM(carpeta)) <> N'') f
                          ON f.result_id = s.result_id AND f.empresa_id = s.empresa_id
                   WHERE (@P1 IS NULL OR s.empresa_id = @P1)";
        rt.block_on(async {
            let stream = client.query(sql, &[&empresa]).await?;
            let rows = stream.into_first_result().await?;
            let mut map: BTreeMap<(i32, i32), DbRow> = BTreeMap::new();
            for row in rows {
                let rid: i32 = row.get(0).ok_or_else(|| anyhow!("result_id nulo"))?;
                let eid: i32 = row.get(1).ok_or_else(|| anyhow!("empresa_id nulo"))?;
                let e = map.entry((rid, eid)).or_insert_with(|| DbRow {
                    result_id: rid,
                    empresa_id: eid,
                    status: row.get::<&str, _>(2).unwrap_or("").to_string(),
                    total_files: row.get(3),
                    total_items: row.get(4),
                    sample_percent: row.get(5),
                    models: row.get::<&str, _>(7).map(str::to_string),
                    total_pages: row.get(8),
                    file_rows: row.get(9),
                    file_pages: row.get(10),
                    box_keys: Vec::new(),
                });
                if let Some(c) = row.get::<&str, _>(6) {
                    let k = normalize_box(c);
                    if !k.is_empty() && !e.box_keys.contains(&k) {
                        e.box_keys.push(k);
                    }
                }
            }
            Ok(map.into_values().collect())
        })
    }

    /// Valores actuales de `(total_files, total_items_expected)` para los `(result_id, empresa_id)` dados.
    pub fn fetch_current(&mut self, ids: &[(i32, i32)]) -> Result<HashMap<(i32, i32), Values>> {
        let Self { rt, client } = self;
        let mut out = HashMap::new();
        for chunk in ids.chunks(1000) {
            // Solo enteros: se pueden incrustar sin riesgo de inyección.
            let list: String = chunk.iter().map(|(r, _)| r.to_string()).collect::<Vec<_>>().join(",");
            let sql = format!("SELECT result_id, empresa_id, total_files, total_items_expected FROM dbo.result_status WHERE result_id IN ({list})");
            rt.block_on(async {
                let rows = client.simple_query(&sql).await?.into_first_result().await?;
                for row in rows {
                    let rid: i32 = row.get(0).unwrap_or_default();
                    let eid: i32 = row.get(1).unwrap_or_default();
                    out.insert((rid, eid), (row.get::<i32, _>(2), row.get::<i32, _>(3)));
                }
                Ok::<_, anyhow::Error>(())
            })?;
        }
        Ok(out)
    }

    /// Aplica los cambios por lotes, cada uno en su transacción y con guarda de valor anterior.
    pub fn apply(&mut self, reqs: &[UpdateReq], mut on_progress: impl FnMut(usize, usize)) -> Result<Vec<UpdateOutcome>> {
        let mut outcomes = Vec::with_capacity(reqs.len());
        let total = reqs.len();
        for chunk in reqs.chunks(CHUNK) {
            let res = self.apply_chunk(chunk);
            let ids: Vec<(i32, i32)> = chunk.iter().map(|r| (r.result_id, r.empresa_id)).collect();
            let after = self.fetch_current(&ids).unwrap_or_default();
            for r in chunk {
                let cur = after.get(&(r.result_id, r.empresa_id)).copied();
                let (af, ai) = cur.unwrap_or((None, None));
                let status = match (&res, cur) {
                    (Err(e), _) => UpdateStatus::Error(format!("{e:#}")),
                    (Ok(()), Some((f, i))) if f == r.set_files && i == r.set_items => UpdateStatus::Applied,
                    (Ok(()), _) => UpdateStatus::Conflict,
                };
                outcomes.push(UpdateOutcome { result_id: r.result_id, empresa_id: r.empresa_id, after_files: af, after_items: ai, status });
            }
            on_progress(outcomes.len(), total);
        }
        Ok(outcomes)
    }

    fn apply_chunk(&mut self, chunk: &[UpdateReq]) -> Result<()> {
        let Self { rt, client } = self;
        let values: String = (0..chunk.len())
            .map(|i| {
                let b = i * 6;
                format!("(@P{},@P{},@P{},@P{},@P{},@P{})", b + 1, b + 2, b + 3, b + 4, b + 5, b + 6)
            })
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "UPDATE s SET s.total_files = v.nf, s.total_items_expected = v.ni
             FROM dbo.result_status s
             JOIN (VALUES {values}) AS v(rid, eid, gf, gi, nf, ni) ON s.result_id = v.rid AND s.empresa_id = v.eid
             WHERE (s.total_files = v.gf OR (s.total_files IS NULL AND v.gf IS NULL))
               AND (s.total_items_expected = v.gi OR (s.total_items_expected IS NULL AND v.gi IS NULL))"
        );
        let mut params: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() * 6);
        for r in chunk {
            params.extend_from_slice(&[&r.result_id as &dyn ToSql, &r.empresa_id, &r.guard_files, &r.guard_items, &r.set_files, &r.set_items]);
        }
        rt.block_on(async {
            client.simple_query("BEGIN TRAN").await?.into_results().await?;
            match client.execute(sql, &params).await {
                Ok(_) => {
                    client.simple_query("COMMIT").await?.into_results().await?;
                    Ok(())
                }
                Err(e) => {
                    let _ = client.simple_query("IF @@TRANCOUNT > 0 ROLLBACK").await;
                    Err(anyhow!(e))
                }
            }
        })
    }
}

// ───────────────────────── tablas NAS_BOX / NAS_FILE ─────────────────────────

fn id_list(ids: &[i32]) -> String {
    // Solo enteros: se pueden incrustar sin riesgo de inyección.
    ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")
}

fn values_rows(rows: usize, cols: usize) -> String {
    (0..rows)
        .map(|i| format!("({})", (1..=cols).map(|c| format!("@P{}", i * cols + c)).collect::<Vec<_>>().join(",")))
        .collect::<Vec<_>>()
        .join(",")
}

impl SqlClient {
    /// Ejecuta una sentencia de escritura dentro de una transacción.
    fn tran_exec(&mut self, sql: String, params: &[&dyn ToSql]) -> Result<()> {
        let Self { rt, client } = self;
        rt.block_on(async {
            client.simple_query("BEGIN TRAN").await?.into_results().await?;
            match client.execute(sql, params).await {
                Ok(_) => {
                    client.simple_query("COMMIT").await?.into_results().await?;
                    Ok(())
                }
                Err(e) => {
                    let _ = client.simple_query("IF @@TRANCOUNT > 0 ROLLBACK").await;
                    Err(anyhow!(e))
                }
            }
        })
    }
}

// ───────────────────────── subida a Azure ─────────────────────────

impl SqlClient {
    /// Empresas activas `(id, nombre)`, para elegir de cuál es la planimetría.
    pub fn empresas(&mut self) -> Result<Vec<(i32, String)>> {
        let Self { rt, client } = self;
        rt.block_on(async {
            let rows = client.simple_query("SELECT id, nombre FROM dbo.empresa WHERE is_active = 1 ORDER BY nombre").await?.into_first_result().await?;
            Ok(rows.iter().map(|r| (r.get::<i32, _>(0).unwrap_or_default(), r.get::<&str, _>(1).unwrap_or_default().to_string())).collect())
        })
    }

    /// Permisos que le faltan a este usuario para subir a Azure (vacío = todo bien).
    pub fn upload_missing_permissions(&mut self) -> Result<Vec<String>> {
        let mut missing = Vec::new();
        for (table, perm) in [("planimetria", "SELECT"), ("empresa", "SELECT"), ("NAS_BOX", "SELECT"), ("NAS_FILE", "SELECT"), ("NAS_FILE", "UPDATE")] {
            let sql = format!("SELECT CAST(ISNULL(HAS_PERMS_BY_NAME('dbo.{table}', 'OBJECT', '{perm}'), 0) AS int)");
            let Self { rt, client } = self;
            let ok = rt.block_on(async {
                let row = client.simple_query(sql).await?.into_row().await?;
                Ok::<_, anyhow::Error>(row.and_then(|r| r.get::<i32, _>(0)) == Some(1))
            })?;
            if !ok {
                missing.push(format!("{perm} en dbo.{table}"));
            }
        }
        Ok(missing)
    }
}

impl crate::upload::UploadDb for SqlClient {
    fn nas_files(&mut self) -> Result<Vec<NasFile>> {
        let sql = "SELECT f.NAS_FILE_ID, b.BOX_KEY, b.BOX_PATH, f.FILE_NAME, f.REL_PATH, f.FILE_PATH, f.SIZE_BYTES,
                          DATEDIFF_BIG(SECOND, '19700101', f.FILE_MTIME), f.PAGES, f.COUNT_ERROR
                   FROM dbo.NAS_FILE f
                   JOIN dbo.NAS_BOX b ON b.NAS_BOX_ID = f.NAS_BOX_ID
                   WHERE f.ACTIVO = 1 AND b.ACTIVO = 1";
        let Self { rt, client } = self;
        rt.block_on(async {
            let rows = client.simple_query(sql).await?.into_first_result().await?;
            let text = |r: &tiberius::Row, i: usize| r.get::<&str, _>(i).unwrap_or_default().to_string();
            Ok(rows
                .iter()
                .map(|r| NasFile {
                    id: r.get::<i64, _>(0).unwrap_or_default(),
                    box_key: text(r, 1),
                    box_path: text(r, 2),
                    name: text(r, 3),
                    rel_path: text(r, 4),
                    path: text(r, 5),
                    size: r.get::<i64, _>(6).unwrap_or_default().max(0) as u64,
                    mtime: r.get::<i64, _>(7).unwrap_or_default(),
                    pages: r.get::<i32, _>(8),
                    error: r.get::<&str, _>(9).map(str::to_string),
                })
                .collect())
        })
    }

    fn planimetria(&mut self, empresa: i32) -> Result<Vec<Planimetria>> {
        let Self { rt, client } = self;
        rt.block_on(async {
            let sql = "SELECT CAST(archivo_central AS nvarchar(50)), CAST(pys_box AS nvarchar(50)) FROM dbo.planimetria WHERE empresa_id = @P1";
            let rows = client.query(sql, &[&empresa]).await?.into_first_result().await?;
            Ok(rows
                .iter()
                .map(|r| Planimetria { archivo_central: r.get::<&str, _>(0).unwrap_or_default().to_string(), pys_box: r.get::<&str, _>(1).unwrap_or_default().to_string() })
                .collect())
        })
    }

    fn has_blob_columns(&mut self) -> Result<bool> {
        let Self { rt, client } = self;
        rt.block_on(async {
            let row = client.simple_query("SELECT CASE WHEN COL_LENGTH('dbo.NAS_FILE', 'BLOB_STATUS') IS NULL THEN 0 ELSE 1 END").await?.into_row().await?;
            Ok(row.and_then(|r| r.get::<i32, _>(0)) == Some(1))
        })
    }

    fn clear_blob_status(&mut self, ids: &[i64]) -> Result<()> {
        for chunk in ids.chunks(500) {
            let marks = (1..=chunk.len()).map(|i| format!("@P{i}")).collect::<Vec<_>>().join(",");
            let sql = format!("UPDATE dbo.NAS_FILE SET BLOB_PATH = NULL, BLOB_STATUS = NULL, BLOB_UPLOADED_AT = NULL WHERE NAS_FILE_ID IN ({marks})");
            let params: Vec<&dyn ToSql> = chunk.iter().map(|id| id as &dyn ToSql).collect();
            self.tran_exec(sql, &params)?;
        }
        Ok(())
    }

    fn set_blob_status(&mut self, rows: &[BlobMark]) -> Result<()> {
        for chunk in rows.chunks(500) {
            let sql = format!(
                "UPDATE f SET BLOB_PATH = v.p, BLOB_STATUS = v.s,
                        BLOB_UPLOADED_AT = CASE WHEN v.s = 'SUBIDO' AND (f.BLOB_UPLOADED_AT IS NULL OR ISNULL(f.BLOB_PATH, '') <> v.p) THEN SYSUTCDATETIME() ELSE f.BLOB_UPLOADED_AT END
                 FROM dbo.NAS_FILE f
                 JOIN (VALUES {}) AS v(id, p, s) ON f.NAS_FILE_ID = v.id",
                values_rows(chunk.len(), 3)
            );
            let mut params: Vec<&dyn ToSql> = Vec::with_capacity(chunk.len() * 3);
            for r in chunk {
                params.extend_from_slice(&[&r.id as &dyn ToSql, &r.blob, &r.status]);
            }
            self.tran_exec(sql, &params)?;
        }
        Ok(())
    }
}

#[cfg(test)]
impl SqlClient {
    /// Solo para pruebas de integración: primer valor entero de la primera fila.
    pub(crate) fn test_scalar(&mut self, sql: &str) -> Result<Option<i64>> {
        let Self { rt, client } = self;
        rt.block_on(async {
            let row = client.simple_query(sql).await?.into_row().await?;
            Ok(row.and_then(|r| r.try_get::<i64, _>(0).ok().flatten().or_else(|| r.try_get::<i32, _>(0).ok().flatten().map(i64::from))))
        })
    }
}

impl crate::nas::NasDb for SqlClient {
    fn ensure_schema(&mut self) -> Result<()> {
        let Self { rt, client } = self;
        for batch in crate::nas::schema_batches() {
            rt.block_on(async { client.simple_query(batch).await?.into_results().await.map(|_| ()) })
                .context("creando las tablas NAS (hace falta permiso de DDL y que existan las tablas de DESD)")?;
        }
        Ok(())
    }

    fn upsert_boxes(&mut self, rows: &[crate::nas::NasBoxRow]) -> Result<Vec<(String, i32)>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "MERGE dbo.NAS_BOX WITH (HOLDLOCK) AS t
             USING (VALUES {}) AS v(c_root, c_share, c_key, c_name, c_path, c_user, c_mt)
             ON t.BOX_PATH = v.c_path
             WHEN MATCHED THEN UPDATE SET NAS_ROOT = v.c_root, NAS_SHARE = v.c_share, BOX_KEY = v.c_key, BOX_NAME = v.c_name,
                  USER_FOLDER = v.c_user, BOX_MTIME = DATEADD(SECOND, CAST(v.c_mt AS int), '19700101'),
                  ACTIVO = 1, LAST_SEEN_AT = SYSUTCDATETIME(), UPDATED_AT = SYSUTCDATETIME()
             WHEN NOT MATCHED THEN INSERT (NAS_ROOT, NAS_SHARE, BOX_KEY, BOX_NAME, BOX_PATH, USER_FOLDER, BOX_MTIME, LAST_SEEN_AT, UPDATED_AT)
                  VALUES (v.c_root, v.c_share, v.c_key, v.c_name, v.c_path, v.c_user,
                          DATEADD(SECOND, CAST(v.c_mt AS int), '19700101'), SYSUTCDATETIME(), SYSUTCDATETIME())
             OUTPUT inserted.BOX_PATH, inserted.NAS_BOX_ID;",
            values_rows(rows.len(), 7)
        );
        let mut params: Vec<&dyn ToSql> = Vec::with_capacity(rows.len() * 7);
        for r in rows {
            params.extend_from_slice(&[&r.root as &dyn ToSql, &r.share, &r.key, &r.name, &r.path, &r.user, &r.mtime]);
        }
        let Self { rt, client } = self;
        rt.block_on(async {
            client.simple_query("BEGIN TRAN").await?.into_results().await?;
            let res: Result<Vec<(String, i32)>> = async {
                let stream = client.query(sql, &params).await?;
                let found = stream.into_first_result().await?;
                Ok(found.iter().map(|r| (r.get::<&str, _>(0).unwrap_or_default().to_string(), r.get::<i32, _>(1).unwrap_or_default())).collect())
            }
            .await;
            match res {
                Ok(v) => {
                    client.simple_query("COMMIT").await?.into_results().await?;
                    Ok(v)
                }
                Err(e) => {
                    let _ = client.simple_query("IF @@TRANCOUNT > 0 ROLLBACK").await;
                    Err(e)
                }
            }
        })
    }

    fn touch_boxes(&mut self, ids: &[i32]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let sql = format!("UPDATE dbo.NAS_BOX SET LAST_SEEN_AT = SYSUTCDATETIME() WHERE NAS_BOX_ID IN ({}) AND ACTIVO = 1", id_list(ids));
        self.tran_exec(sql, &[])
    }

    fn upsert_files(&mut self, rows: &[crate::nas::NasFileRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let sql = format!(
            "MERGE dbo.NAS_FILE WITH (HOLDLOCK) AS t
             USING (VALUES {}) AS v(c_box, c_name, c_rel, c_path, c_pages, c_method, c_err, c_size, c_mt)
             ON t.NAS_BOX_ID = v.c_box AND t.REL_PATH = v.c_rel
             WHEN MATCHED THEN UPDATE SET FILE_NAME = v.c_name, FILE_PATH = v.c_path, PAGES = v.c_pages, PAGE_METHOD = v.c_method,
                  COUNT_ERROR = v.c_err, SIZE_BYTES = v.c_size, FILE_MTIME = DATEADD(SECOND, CAST(v.c_mt AS int), '19700101'),
                  ACTIVO = 1, UPDATED_AT = SYSUTCDATETIME()
             WHEN NOT MATCHED THEN INSERT (NAS_BOX_ID, FILE_NAME, REL_PATH, FILE_PATH, PAGES, PAGE_METHOD, COUNT_ERROR, SIZE_BYTES, FILE_MTIME)
                  VALUES (v.c_box, v.c_name, v.c_rel, v.c_path, v.c_pages, v.c_method, v.c_err, v.c_size,
                          DATEADD(SECOND, CAST(v.c_mt AS int), '19700101'));",
            values_rows(rows.len(), 9)
        );
        let mut params: Vec<&dyn ToSql> = Vec::with_capacity(rows.len() * 9);
        for r in rows {
            params.extend_from_slice(&[&r.box_id as &dyn ToSql, &r.name, &r.rel_path, &r.path, &r.pages, &r.method, &r.error, &r.size, &r.mtime]);
        }
        self.tran_exec(sql, &params)
    }

    fn deactivate_files(&mut self, keys: &[(i32, String)]) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let sql = format!(
            "UPDATE f SET ACTIVO = 0, UPDATED_AT = SYSUTCDATETIME()
             FROM dbo.NAS_FILE f JOIN (VALUES {}) AS v(c_box, c_rel) ON f.NAS_BOX_ID = v.c_box AND f.REL_PATH = v.c_rel
             WHERE f.ACTIVO = 1",
            values_rows(keys.len(), 2)
        );
        let mut params: Vec<&dyn ToSql> = Vec::with_capacity(keys.len() * 2);
        for (b, r) in keys {
            params.extend_from_slice(&[b as &dyn ToSql, r]);
        }
        self.tran_exec(sql, &params)
    }

    fn deactivate_boxes(&mut self, ids: &[i32]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let sql = format!("UPDATE dbo.NAS_BOX SET ACTIVO = 0, UPDATED_AT = SYSUTCDATETIME() WHERE NAS_BOX_ID IN ({}) AND ACTIVO = 1", id_list(ids));
        self.tran_exec(sql, &[])
    }

    fn inactive_files(&mut self) -> Result<Vec<(i32, String)>> {
        let Self { rt, client } = self;
        rt.block_on(async {
            let rows = client.simple_query("SELECT NAS_BOX_ID, REL_PATH FROM dbo.NAS_FILE WHERE ACTIVO = 0").await?.into_first_result().await?;
            Ok(rows.iter().map(|r| (r.get::<i32, _>(0).unwrap_or_default(), r.get::<&str, _>(1).unwrap_or_default().to_string())).collect())
        })
    }

    fn inactive_boxes(&mut self) -> Result<Vec<i32>> {
        let Self { rt, client } = self;
        rt.block_on(async {
            let rows = client.simple_query("SELECT NAS_BOX_ID FROM dbo.NAS_BOX WHERE ACTIVO = 0").await?.into_first_result().await?;
            Ok(rows.iter().filter_map(|r| r.get::<i32, _>(0)).collect())
        })
    }

    fn recompute_boxes(&mut self, ids: &[i32]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let sql = format!(
            "UPDATE b SET TOTAL_FILES = x.n,
                          TOTAL_PAGES = CONVERT(int, CASE WHEN x.p > 2147483647 THEN 2147483647 ELSE x.p END),
                          TOTAL_SIZE_BYTES = x.sz, ERROR_FILES = x.e, LAST_FILE_MTIME = x.mt, UPDATED_AT = SYSUTCDATETIME()
             FROM dbo.NAS_BOX b
             OUTER APPLY (SELECT COUNT(*) AS n, ISNULL(SUM(CONVERT(bigint, f.PAGES)), 0) AS p, ISNULL(SUM(f.SIZE_BYTES), 0) AS sz,
                                 ISNULL(SUM(CASE WHEN f.PAGES IS NULL THEN 1 ELSE 0 END), 0) AS e, MAX(f.FILE_MTIME) AS mt
                          FROM dbo.NAS_FILE f WHERE f.NAS_BOX_ID = b.NAS_BOX_ID AND f.ACTIVO = 1) x
             WHERE b.NAS_BOX_ID IN ({})",
            id_list(ids)
        );
        self.tran_exec(sql, &[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marcadores_de_valores() {
        assert_eq!(values_rows(2, 3), "(@P1,@P2,@P3),(@P4,@P5,@P6)");
        assert_eq!(id_list(&[1, 20, 300]), "1,20,300");
    }

    #[test]
    fn credenciales_no_se_imprimen() {
        let c = Credentials { user: "sa".into(), password: "secreto".into() };
        let s = format!("{c:?}");
        assert!(!s.contains("secreto"));
    }

    /// Prueba de integración opcional contra SQL Server real (DESD_TEST_SQL_HOST/USER/PASSWORD/DB).
    /// Crea `dbo.result_status` mínima si no existe — SOLO usar en una base de pruebas.
    #[test]
    #[ignore]
    fn integracion_apply_y_revert() {
        let host = std::env::var("DESD_TEST_SQL_HOST").unwrap();
        let cfg = SqlConfig {
            host,
            port: std::env::var("DESD_TEST_SQL_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(1433),
            database: std::env::var("DESD_TEST_SQL_DB").unwrap(),
            user: String::new(),
            encrypt: false,
            trust_cert: true,
        };
        let creds = Credentials { user: std::env::var("DESD_TEST_SQL_USER").unwrap(), password: std::env::var("DESD_TEST_SQL_PASSWORD").unwrap() };
        let mut c = SqlClient::connect(&cfg, &creds).unwrap();
        assert!(c.can_update().unwrap());
        let rows = c.fetch_rows(None).unwrap();
        assert!(!rows.is_empty(), "la base de pruebas debe tener filas");
        let r = &rows[0];
        let ids = [(r.result_id, r.empresa_id)];
        let before = c.fetch_current(&ids).unwrap()[&ids[0]];
        let req = UpdateReq {
            result_id: r.result_id,
            empresa_id: r.empresa_id,
            guard_files: before.0,
            guard_items: before.1,
            set_files: Some(123),
            set_items: Some(456),
        };
        let out = c.apply(&[req.clone()], |_, _| {}).unwrap();
        assert_eq!(out[0].status, UpdateStatus::Applied);
        // guarda: con el guard viejo y otro valor destino no se escribe y se reporta conflicto
        let stale = UpdateReq { set_files: Some(777), set_items: Some(888), ..req };
        let out2 = c.apply(&[stale], |_, _| {}).unwrap();
        assert_eq!(out2[0].status, UpdateStatus::Conflict);
        assert_eq!((out2[0].after_files, out2[0].after_items), (Some(123), Some(456)));
        let back = UpdateReq {
            result_id: r.result_id,
            empresa_id: r.empresa_id,
            guard_files: Some(123),
            guard_items: Some(456),
            set_files: before.0,
            set_items: before.1,
        };
        let out3 = c.apply(&[back], |_, _| {}).unwrap();
        assert_eq!(out3[0].status, UpdateStatus::Applied);
        assert_eq!((out3[0].after_files, out3[0].after_items), before);
    }
}
