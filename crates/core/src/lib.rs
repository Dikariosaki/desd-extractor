//! Núcleo de `desd-extractor`: escaneo de red, conteo de páginas PDF,
//! almacén SQLite local y sincronización con SQL Server.

pub mod anomaly;
pub mod anomaly_store;
pub mod azure;
pub mod azure_plan;
pub mod config;
#[cfg(windows)]
pub mod cred;
pub mod export;
pub mod nas;
pub mod pdf;
pub mod pipeline;
pub mod review;
pub mod scanner;
pub mod selection;
pub mod service;
#[cfg(windows)]
pub mod setup;
pub mod sqlserver;
pub mod store;
pub mod update;
pub mod update_key;
pub mod upload;
pub mod upload_store;

/// Normaliza el nombre de una carpeta de caja: mayúsculas, sin espacios y sin el prefijo `CAJA `.
pub fn normalize_box(name: &str) -> String {
    let t = name.trim().to_uppercase();
    let t = t.strip_prefix("CAJA ").map(str::trim).unwrap_or(&t);
    t.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normaliza_cajas() {
        assert_eq!(normalize_box(" n2205 "), "N2205");
        assert_eq!(normalize_box("Caja  x12"), "X12");
        assert_eq!(normalize_box("CAJA N2205"), "N2205");
    }
}

