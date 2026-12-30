//! Credencial SQL del agente en el Credential Manager de Windows (de la cuenta con la que corre el agente).
//! La clave nunca va a `config.toml`, a SQLite ni a los registros.

use anyhow::{anyhow, bail, Result};
use crate::sqlserver::Credentials;

const SERVICE: &str = "DESD-Extractor-Agent";
/// Solo para pruebas y ejecuciones puntuales: si existe, se usa en lugar del Credential Manager.
const ENV_PASSWORD: &str = "DESD_AGENT_SQL_PASSWORD";

fn entry(user: &str) -> Result<keyring::Entry> {
    if user.trim().is_empty() {
        bail!("falta `sql.user` en la configuración (usuario SQL del agente)");
    }
    keyring::Entry::new(SERVICE, user.trim()).map_err(|e| anyhow!("Credential Manager: {e}"))
}

pub fn load(user: &str) -> Result<Credentials> {
    if let Ok(p) = std::env::var(ENV_PASSWORD) {
        if !p.is_empty() {
            return Ok(Credentials { user: user.trim().to_string(), password: p });
        }
    }
    let password = entry(user)?.get_password().map_err(|e| {
        anyhow!("no hay clave guardada para «{user}» en el Credential Manager de esta cuenta ({e}); usa el asistente de la app o `desd-agent set-credential` con la cuenta del agente")
    })?;
    Ok(Credentials { user: user.trim().to_string(), password })
}

pub fn store(user: &str, password: &str) -> Result<()> {
    entry(user)?.set_password(password).map_err(|e| anyhow!("no se pudo guardar la credencial: {e}"))
}

pub fn delete(user: &str) -> Result<()> {
    entry(user)?.delete_credential().map_err(|e| anyhow!("no se pudo borrar la credencial: {e}"))
}

/// `true` si ya hay una clave guardada para ese usuario en esta cuenta de Windows.
pub fn exists(user: &str) -> bool {
    entry(user).and_then(|e| e.get_password().map_err(|e| anyhow!("{e}"))).is_ok()
}

// ───── cadena de conexión de Azure Blob ─────

const AZURE_SERVICE: &str = "DESD-Extractor-Azure";
/// Solo para pruebas: si existe, se usa en lugar del Credential Manager.
const ENV_AZURE: &str = "DESD_AZURE_CONNECTION";

fn azure_entry() -> Result<keyring::Entry> {
    keyring::Entry::new(AZURE_SERVICE, "blob").map_err(|e| anyhow!("Credential Manager: {e}"))
}

pub fn load_azure() -> Result<String> {
    if let Ok(c) = std::env::var(ENV_AZURE) {
        if !c.is_empty() {
            return Ok(c);
        }
    }
    azure_entry()?.get_password().map_err(|_| anyhow!("no hay cadena de conexión de Azure guardada en esta cuenta de Windows (guárdala en la pestaña Azure)"))
}

pub fn store_azure(connection: &str) -> Result<()> {
    azure_entry()?.set_password(connection.trim()).map_err(|e| anyhow!("no se pudo guardar la cadena de conexión: {e}"))
}

pub fn delete_azure() -> Result<()> {
    azure_entry()?.delete_credential().map_err(|e| anyhow!("no se pudo borrar la cadena de conexión: {e}"))
}

pub fn azure_exists() -> bool {
    load_azure().is_ok()
}
