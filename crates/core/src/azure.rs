//! Azure Blob Storage: lectura de la cadena de conexión y subida «solo crear» (`If-None-Match: *`).
//! Los errores salen sin claves ni firmas, para poder mostrarlos y guardarlos.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use futures_util::TryStreamExt;
use object_store::azure::{AzureConfigKey, MicrosoftAzure, MicrosoftAzureBuilder};
use object_store::path::Path;
use object_store::{Attribute, Attributes, ClientOptions, ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload};

use crate::upload::{BlobError, BlobStore, Created};

#[derive(Clone, PartialEq, Eq)]
pub struct Connection {
    pub account: String,
    pub endpoint: String,
    key: Option<String>,
    sas: Option<String>,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection").field("account", &self.account).field("endpoint", &self.endpoint).finish_non_exhaustive()
    }
}

impl Connection {
    fn loopback(&self) -> bool {
        is_loopback(&self.endpoint)
    }

    /// Fecha de vencimiento del SAS, si la conexión usa uno.
    pub fn sas_expiry(&self) -> Option<String> {
        let sas = self.sas.as_ref()?;
        let se = sas.trim_start_matches('?').split('&').find_map(|p| p.strip_prefix("se="))?;
        Some(se.replace("%3A", ":").replace("%3a", ":"))
    }

    pub fn kind(&self) -> &'static str {
        if self.key.is_some() { "clave de cuenta" } else { "SAS" }
    }
}

fn is_loopback(endpoint: &str) -> bool {
    let rest = endpoint.split_once("://").map_or(endpoint, |x| x.1);
    let host = rest.split(['/', ':']).next().unwrap_or("");
    host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost")
}

/// Convierte una URL SAS pegada tal cual (`https://cuenta.blob…/contenedor?sv=…&sig=…`) en cadena de
/// conexión; lo demás lo devuelve igual. El contenedor de la URL no se usa: se elige en su campo.
pub fn connection_string(text: &str) -> String {
    let text = text.trim();
    let url = text.strip_prefix("https://").and_then(|rest| rest.split_once('?'));
    match url {
        Some((path, sas)) => {
            let host = path.split('/').next().unwrap_or(path);
            format!("BlobEndpoint=https://{host};SharedAccessSignature={sas}")
        }
        None => text.to_string(),
    }
}

pub fn parse_connection_string(text: &str) -> Result<Connection> {
    let mut parts: HashMap<String, String> = HashMap::new();
    for part in connection_string(text).split(';').map(str::trim).filter(|p| !p.is_empty()) {
        let (k, v) = part.split_once('=').ok_or_else(|| anyhow!("la cadena de conexión tiene un trozo sin «=»"))?;
        parts.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }
    let get = |k: &str| parts.get(k).filter(|v| !v.is_empty()).cloned();
    let endpoint = get("blobendpoint").map(|e| e.trim_end_matches('/').to_string());
    let account = get("accountname").or_else(|| {
        let e = endpoint.as_deref()?;
        let rest = e.split_once("://")?.1;
        if is_loopback(e) { rest.split('/').nth(1).map(str::to_string) } else { rest.split('.').next().map(str::to_string) }
    });
    let Some(account) = account.filter(|a| !a.is_empty()) else { bail!("la cadena de conexión no trae AccountName ni BlobEndpoint") };
    let endpoint = match endpoint {
        Some(e) => e,
        None => {
            let suffix = get("endpointsuffix").unwrap_or_else(|| "core.windows.net".into());
            format!("https://{account}.blob.{suffix}")
        }
    };
    if !endpoint.starts_with("https://") && !(endpoint.starts_with("http://") && is_loopback(&endpoint)) {
        bail!("el punto de conexión debe ser https://");
    }
    let (key, sas) = (get("accountkey"), get("sharedaccesssignature"));
    if key.is_none() && sas.is_none() {
        bail!("la cadena de conexión no trae AccountKey ni SharedAccessSignature");
    }
    if key.is_none() && !sas.as_deref().is_some_and(|s| s.trim_start_matches('?').split('&').any(|p| p.strip_prefix("sig=").is_some_and(|v| !v.is_empty()))) {
        bail!("la firma está incompleta: falta lo que va después de «sig=»");
    }
    Ok(Connection { account, endpoint, key, sas })
}

/// Quita claves y firmas de un mensaje de error.
pub fn redact(text: &str) -> String {
    let mut out = text.to_string();
    for marker in ["sig=", "AccountKey=", "SharedAccessSignature="] {
        let mut from = 0;
        while let Some(i) = out[from..].find(marker) {
            let start = from + i + marker.len();
            let end = out[start..].find([';', '"', '\'', ' ', ')', '&', '\n']).map_or(out.len(), |j| start + j);
            out.replace_range(start..end, "***");
            from = start + 3;
        }
    }
    out
}

pub struct AzureBlobs {
    rt: tokio::runtime::Runtime,
    store: MicrosoftAzure,
}

fn error(e: object_store::Error) -> BlobError {
    let full = redact(&e.to_string());
    // Se busca en el mensaje entero: con la URL delante, el código puede quedar pasado el recorte.
    let no_container = full.contains("ContainerNotFound");
    let msg: String = full.chars().take(300).collect();
    match e {
        object_store::Error::PermissionDenied { .. } | object_store::Error::Unauthenticated { .. } => {
            BlobError::Fatal(format!("Azure rechazó el acceso (clave o permisos): {msg}"))
        }
        _ if no_container => BlobError::Fatal("el contenedor no existe".into()),
        _ => BlobError::Other(msg),
    }
}

impl AzureBlobs {
    pub fn new(conn: &Connection, container: &str) -> Result<Self> {
        if container.trim().is_empty() {
            bail!("falta el nombre del contenedor");
        }
        let options = ClientOptions::new().with_timeout(Duration::from_secs(900)).with_connect_timeout(Duration::from_secs(30));
        let mut b = MicrosoftAzureBuilder::new()
            .with_account(&conn.account)
            .with_container_name(container.trim())
            .with_endpoint(conn.endpoint.clone())
            .with_client_options(options)
            .with_allow_http(conn.loopback());
        b = match (&conn.key, &conn.sas) {
            (Some(key), _) => b.with_access_key(key),
            (None, Some(sas)) => b.with_config(AzureConfigKey::SasKey, sas),
            (None, None) => bail!("la conexión no trae credenciales"),
        };
        let store = b.build().map_err(|e| anyhow!("Azure: {}", redact(&e.to_string())))?;
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        Ok(Self { rt, store })
    }

    /// Comprueba clave, contenedor y permiso de listar.
    pub fn check(&self) -> Result<()> {
        match self.list("__comprobacion__") {
            Ok(_) => Ok(()),
            Err(BlobError::Fatal(m) | BlobError::Other(m)) => Err(anyhow!(m)),
        }
    }
}

impl BlobStore for AzureBlobs {
    fn list(&self, folder: &str) -> Result<HashMap<String, u64>, BlobError> {
        let prefix = Path::parse(folder).map_err(|e| BlobError::Other(format!("ruta no válida: {e}")))?;
        self.rt
            .block_on(self.store.list(Some(&prefix)).map_ok(|m| (m.location.to_string(), m.size)).try_collect())
            // Listar una carpeta vacía no da «no encontrado»: si ocurre, falta el contenedor.
            .map_err(|e| match e {
                object_store::Error::NotFound { .. } => BlobError::Fatal("el contenedor no existe".into()),
                e => error(e),
            })
    }

    fn create(&self, path: &str, data: Vec<u8>) -> Result<Created, BlobError> {
        let path = Path::parse(path).map_err(|e| BlobError::Other(format!("ruta no válida: {e}")))?;
        let mut attributes = Attributes::new();
        attributes.insert(Attribute::ContentType, "application/pdf".into());
        let options = PutOptions { mode: PutMode::Create, attributes, ..Default::default() };
        self.rt.block_on(async {
            match self.store.put_opts(&path, PutPayload::from(data), options).await {
                Ok(_) => Ok(Created::Yes),
                Err(object_store::Error::AlreadyExists { .. }) => Ok(Created::Exists(self.store.head(&path).await.ok().map(|m| m.size))),
                Err(e) => Err(error(e)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cadena_con_clave_de_cuenta() {
        let c = parse_connection_string("DefaultEndpointsProtocol=https;AccountName=cuenta;AccountKey=YWJjZA==;EndpointSuffix=core.windows.net").unwrap();
        assert_eq!((c.account.as_str(), c.endpoint.as_str(), c.kind()), ("cuenta", "https://cuenta.blob.core.windows.net", "clave de cuenta"));
        assert!(AzureBlobs::new(&c, "expedientes").is_ok());
        assert!(!format!("{c:?}").contains("YWJj"));
    }

    #[test]
    fn cadena_con_sas() {
        let c = parse_connection_string("BlobEndpoint=https://cuenta.blob.core.windows.net/;SharedAccessSignature=sv=2022-11-02&se=2027-01-01T00%3A00%3A00Z&sig=abc%3D").unwrap();
        assert_eq!((c.account.as_str(), c.kind()), ("cuenta", "SAS"));
        assert_eq!(c.sas_expiry().as_deref(), Some("2027-01-01T00:00:00Z"));
        assert!(AzureBlobs::new(&c, "expedientes").is_ok());
    }

    #[test]
    fn url_sas_de_contenedor_pegada_tal_cual() {
        let url = " https://cuenta.blob.core.windows.net/expedientes?sv=2025-07-05&spr=https&si=politica&sr=c&sig=abc%3D ";
        assert_eq!(connection_string(url), "BlobEndpoint=https://cuenta.blob.core.windows.net;SharedAccessSignature=sv=2025-07-05&spr=https&si=politica&sr=c&sig=abc%3D");
        let c = parse_connection_string(url).unwrap();
        assert_eq!((c.account.as_str(), c.endpoint.as_str(), c.kind()), ("cuenta", "https://cuenta.blob.core.windows.net", "SAS"));
        assert!(AzureBlobs::new(&c, "expedientes").is_ok());
        assert!(parse_connection_string("https://cuenta.blob.core.windows.net/expedientes?sv=2025-07-05&sig=").is_err());
    }

    #[test]
    fn cadenas_malas_y_secretos_ocultos() {
        assert!(parse_connection_string("AccountName=a").is_err());
        assert!(parse_connection_string("hola").is_err());
        assert!(parse_connection_string("BlobEndpoint=http://a.blob.core.windows.net;SharedAccessSignature=sig=x").is_err());
        assert_eq!(redact("GET https://x/y?se=1&sig=SECRETO&sv=2 falló"), "GET https://x/y?se=1&sig=***&sv=2 falló");
        assert_eq!(redact("AccountKey=SECRETO;x"), "AccountKey=***;x");
    }
}
