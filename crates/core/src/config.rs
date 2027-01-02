use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub use crate::anomaly::AnomalyConfig;
pub use crate::selection::Selection;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SqlConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    /// Usuario sugerido en el diálogo de login (la clave nunca se guarda).
    pub user: String,
    pub encrypt: bool,
    pub trust_cert: bool,
}

impl Default for SqlConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 1433,
            database: String::new(),
            user: String::new(),
            encrypt: true,
            trust_cert: true,
        }
    }
}

/// Parámetros del agente residente (servicio) que mantiene las tablas NAS al día.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Cada cuántos minutos se vuelve a revisar la red.
    pub interval_minutes: u64,
    /// Los PDFs modificados hace menos de estos segundos se dejan para el ciclo siguiente (copias a medias).
    pub settle_seconds: u64,
    /// No se desactiva nada si lo desaparecido de un recurso supera este porcentaje de lo activo.
    pub max_deactivate_pct: u32,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self { interval_minutes: 10, settle_seconds: 60, max_deactivate_pct: 20 }
    }
}

/// Búsqueda de versiones nuevas en GitHub (repositorio público, sin token).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    /// Revisar al abrir la aplicación y cada `check_hours` horas.
    pub auto_check: bool,
    pub check_hours: u64,
    /// `dueño/repositorio` de GitHub.
    pub repo: String,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self { auto_check: true, check_hours: 6, repo: crate::update::DEFAULT_REPO.to_string() }
    }
}

/// Subida pedida a mano desde la aplicación: el agente la hace una sola vez, con estas cajas.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ManualUpload {
    /// Momento (unix) del pedido.
    pub id: u64,
    /// Cajas PYS a 6 dígitos. Vacío = cancelada.
    pub boxes: std::collections::BTreeSet<String>,
    /// Destino y opciones que se confirmaron (`AzureConfig::fingerprint`): si cambian, no se sube.
    pub confirmed: String,
}

impl AzureConfig {
    /// Lo que decide a dónde va cada PDF y cuáles entran.
    pub fn fingerprint(&self) -> String {
        format!("{}|{}|{}|{}|{}", self.container.trim(), self.empresa_id.unwrap_or(0), self.prefix.trim_matches(['/', ' ']), self.upload_duplicates, self.settle_minutes)
    }

    /// La configuración con la que se hace la subida manual: solo sus cajas, sin importar la automática.
    pub fn manual_job(&self) -> AzureConfig {
        AzureConfig { selection: Selection { marked: self.manual.boxes.clone(), ..Default::default() }, ..self.clone() }
    }
}

/// Subida de los PDFs a Azure Blob Storage. Apagada por defecto; la cadena de conexión no va aquí
/// (se guarda en el Credential Manager, ver `cred`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AzureConfig {
    /// Se guarda como `activa`: un agente anterior a la selección de cajas no la ve y no sube nada.
    #[serde(rename = "activa")]
    pub enabled: bool,
    pub container: String,
    /// Empresa cuya `planimetria` da el número de caja PYS.
    pub empresa_id: Option<i32>,
    /// Primera carpeta dentro del contenedor (normalmente el nombre de la empresa).
    pub prefix: String,
    /// Un PDF se sube cuando lleva estos minutos sin cambiar.
    pub settle_minutes: u64,
    /// Subidas simultáneas.
    pub concurrency: usize,
    /// Los PDFs más grandes que esto no se suben.
    pub max_file_mb: u64,
    /// Subir las cajas que están en más de una carpeta (gana la copia con más PDFs).
    pub upload_duplicates: bool,
    /// Momento (unix) en que se pidió comprobar en Azure lo subido; el agente la hace una vez.
    pub recheck: u64,
    /// Cajas PYS elegidas. Va al final: en TOML es una subtabla.
    pub selection: Selection,
    /// Subida a mano pendiente o hecha (también subtabla).
    pub manual: ManualUpload,
}

impl Default for AzureConfig {
    fn default() -> Self {
        Self { enabled: false, container: "expedientes".into(), empresa_id: None, prefix: String::new(), settle_minutes: 30, concurrency: 4, max_file_mb: 1024, upload_duplicates: false, recheck: 0, selection: Selection::default(), manual: ManualUpload::default() }
    }
}

/// Una raíz efectiva a escanear: `host\share`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootSpec {
    pub host: String,
    pub share: String,
    pub path: PathBuf,
}

/// Cómo se calcula `total_items_expected` a partir de las páginas contadas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ItemsMode {
    /// páginas × nº de modelos de `result_status.models` (cada página genera un item por modelo).
    #[default]
    PagesTimesModels,
    /// Solo las páginas.
    Pages,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Servidor que expone los recursos, p. ej. `\\servidor`.
    pub network_host: String,
    /// Recursos del servidor a escanear a la vez, p. ej. `digitalizacion_g1` … `digitalizacion_g4`.
    pub shares: Vec<String>,
    /// Patrón para descubrir recursos del servidor (p. ej. `^digitalizacion_g\d+$`). Vacío = solo la lista explícita.
    pub share_pattern: String,
    /// Ruta única (UNC o local), p. ej. `\\servidor\digitalizacion_g1`. Solo se usa si no hay host+recursos.
    pub network_root: String,
    /// Carpeta que contiene las cajas (p. ej. `PGNDDHH`). Vacío = las cajas cuelgan de la raíz.
    pub target_folder: String,
    pub max_depth: usize,
    /// Patrón del nombre de una carpeta de caja.
    pub box_regex: String,
    pub scan_threads: usize,
    pub pdf_threads: usize,
    pub sqlite_path: String,
    pub empresa_id: Option<i32>,
    /// Estados de `result_status` que se omiten (los gestiona el worker de DESD).
    pub skip_statuses: Vec<String>,
    /// Omitir filas con `sample_percent < 100`.
    pub skip_sampled: bool,
    /// Fórmula de `total_items_expected`.
    pub items_mode: ItemsMode,
    /// Omitir filas cuyas páginas en disco no coinciden con `result_status.total_pages` / `SUM(result_file.pages)`.
    pub verify_pages: bool,
    pub agent: AgentConfig,
    pub azure: AzureConfig,
    pub anomalies: AnomalyConfig,
    pub update: UpdateConfig,
    pub sql: SqlConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            network_host: String::new(),
            shares: Vec::new(),
            share_pattern: String::new(),
            network_root: String::new(),
            target_folder: "PGNDDHH".into(),
            max_depth: 4,
            box_regex: r"^[A-Za-z]\d{4,9}$".into(),
            scan_threads: 16,
            pdf_threads: 64,
            sqlite_path: default_dir().join("extractor.db").to_string_lossy().into_owned(),
            empresa_id: None,
            skip_statuses: vec!["UPLOADING".into(), "RUNNING".into(), "PENDING".into()],
            skip_sampled: true,
            items_mode: ItemsMode::default(),
            verify_pages: true,
            agent: AgentConfig::default(),
            azure: AzureConfig::default(),
            anomalies: AnomalyConfig::default(),
            update: UpdateConfig::default(),
            sql: SqlConfig::default(),
        }
    }
}

/// Carpeta de datos de la aplicación (`%LOCALAPPDATA%\desd-extractor`).
pub fn default_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("desd-extractor")
}

pub fn default_config_path() -> PathBuf {
    default_dir().join("config.toml")
}

/// Carpeta de datos del agente/servicio (`%ProgramData%\desd-extractor`), común a todas las cuentas.
pub fn agent_dir() -> PathBuf {
    std::env::var_os("PROGRAMDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join("desd-extractor")
}

pub fn agent_config_path() -> PathBuf {
    agent_dir().join("config.toml")
}

pub fn agent_sqlite_path() -> PathBuf {
    agent_dir().join("agent.db")
}

impl Config {
    pub fn load(path: &std::path::Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path).with_context(|| format!("leyendo {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("config inválida: {}", path.display()))
    }

    pub fn save(&self, path: &std::path::Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Escritura atómica: el agente puede estar leyendo el archivo en ese momento.
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Cambia solo la sección `[azure]` de una configuración ya escrita (la del agente).
    pub fn set_azure_in(path: &std::path::Path, azure: &AzureConfig) -> Result<()> {
        if !path.exists() {
            anyhow::bail!("primero instala el agente (no existe {})", path.display());
        }
        let mut c = Self::load(path)?;
        c.azure = azure.clone();
        c.save(path)
    }

    /// Copia para el agente: misma configuración pero con su propio SQLite en `%ProgramData%` (nunca lleva clave).
    pub fn for_agent(&self) -> Config {
        let mut c = self.clone();
        c.sqlite_path = agent_sqlite_path().to_string_lossy().into_owned();
        c
    }

    /// Raíces efectivas: `host\share` por cada recurso; si no hay host+recursos, la ruta única `network_root`.
    pub fn roots(&self) -> Vec<RootSpec> {
        let mut host = self.network_host.trim().trim_end_matches(['\\', '/']).to_string();
        let shares: Vec<&str> = self.shares.iter().map(|s| s.trim().trim_matches(['\\', '/'])).filter(|s| !s.is_empty()).collect();
        if !host.is_empty() && !shares.is_empty() {
            if !host.starts_with(r"\\") && !host.starts_with('/') && !host.contains(':') {
                host = format!(r"\\{host}");
            }
            let mut out: Vec<RootSpec> = Vec::new();
            for s in shares {
                if !out.iter().any(|r| r.share.eq_ignore_ascii_case(s)) {
                    out.push(RootSpec { host: host.clone(), share: s.to_string(), path: PathBuf::from(format!(r"{host}\{s}")) });
                }
            }
            return out;
        }
        let legacy = self.network_root.trim();
        if legacy.is_empty() {
            return Vec::new();
        }
        let l = legacy.trim_end_matches(['\\', '/']);
        let (h, s) = match l.rfind(['\\', '/']) {
            Some(i) if i > 0 => (&l[..i], &l[i + 1..]),
            _ => ("", l),
        };
        vec![RootSpec { host: h.to_string(), share: s.to_string(), path: PathBuf::from(legacy) }]
    }

    pub fn compiled_box_regex(&self) -> Result<regex::Regex> {
        regex::Regex::new(&self.box_regex).with_context(|| format!("patrón de caja inválido: {}", self.box_regex))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_toml() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.toml");
        let mut c = Config::default();
        c.network_root = r"\\10.0.0.1\share".into();
        c.sql.host = "srv".into();
        c.save(&p).unwrap();
        let l = Config::load(&p).unwrap();
        assert_eq!(l.network_root, c.network_root);
        assert_eq!(l.sql.host, "srv");
        assert!(l.compiled_box_regex().unwrap().is_match("N2205"));
    }

    #[test]
    fn raices_host_mas_recursos_y_compatibilidad() {
        let mut c = Config::default();
        assert!(c.roots().is_empty());
        c.network_root = r"\\servidor\digitalizacion_g1".into();
        let r = c.roots();
        assert_eq!((r[0].host.as_str(), r[0].share.as_str()), (r"\\servidor", "digitalizacion_g1"));

        c.network_host = "servidor".into(); // sin \\ delante
        c.shares = vec!["digitalizacion_g1".into(), " digitalizacion_g2 ".into(), "digitalizacion_g1".into(), "".into()];
        let r = c.roots();
        assert_eq!(r.len(), 2);
        assert_eq!(r[1].path, PathBuf::from(r"\\servidor\digitalizacion_g2"));
    }

    #[test]
    fn config_parcial_usa_defaults() {
        let c: Config = toml::from_str("network_root = \"x\"").unwrap();
        assert_eq!((c.azure.enabled, c.azure.container.as_str()), (false, "expedientes"));
        assert_eq!(c.max_depth, 4);
        assert_eq!(c.sql.port, 1433);
    }
}
