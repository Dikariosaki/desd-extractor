//! Anomalías: todo lo que en la red se sale de la estructura esperada
//! (`recurso\USUARIO\PGNDDHH\CAJA\*.pdf`). Aquí viven los tipos y los clasificadores puros (sin acceso a disco).

use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AnomalyKind {
    /// Carpeta hermana parecida a la carpeta objetivo (`PGNDHH`, `PGNDDHH_`…).
    NombrePgnddhhMal,
    /// Carpeta dentro del objetivo que se parece a una caja pero está mal escrita (`N-2205`, `N 2205`…).
    CajaNombreMal,
    /// Carpeta dentro del objetivo que no se parece a una caja.
    CarpetaFueraPatron,
    /// La misma caja (clave normalizada) en más de una ruta.
    CajaDuplicada,
    /// PDF que no se pudo leer.
    PdfIlegible,
    /// PDF con 0 páginas.
    PdfSinPaginas,
    /// Carpeta de usuario sin carpeta objetivo.
    SinPgnddhh,
    /// Nivel de más: objetivo a otra profundidad, o subcarpeta dentro de una caja.
    NivelExtra,
    /// Caja sin ningún PDF.
    CajaVacia,
    /// PDF suelto fuera de una caja.
    PdfSuelto,
    /// Carpeta sin ninguna entrada.
    CarpetaVacia,
    /// Archivos que no son PDF dentro de una caja.
    ArchivoNoPdf,
    /// Nombre correcto pero con otra capitalización.
    NombreMayusculas,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Alta,
    Media,
    Baja,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Alta => "alta",
            Severity::Media => "media",
            Severity::Baja => "baja",
        }
    }
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "alta" => Some(Severity::Alta),
            "media" => Some(Severity::Media),
            "baja" => Some(Severity::Baja),
            _ => None,
        }
    }
}

impl AnomalyKind {
    pub const ALL: [AnomalyKind; 13] = [
        AnomalyKind::NombrePgnddhhMal,
        AnomalyKind::CajaNombreMal,
        AnomalyKind::CarpetaFueraPatron,
        AnomalyKind::CajaDuplicada,
        AnomalyKind::PdfIlegible,
        AnomalyKind::PdfSinPaginas,
        AnomalyKind::SinPgnddhh,
        AnomalyKind::NivelExtra,
        AnomalyKind::CajaVacia,
        AnomalyKind::PdfSuelto,
        AnomalyKind::CarpetaVacia,
        AnomalyKind::ArchivoNoPdf,
        AnomalyKind::NombreMayusculas,
    ];

    pub fn code(self) -> &'static str {
        match self {
            AnomalyKind::NombrePgnddhhMal => "NOMBRE_PGNDDHH_MAL",
            AnomalyKind::CajaNombreMal => "CAJA_NOMBRE_MAL",
            AnomalyKind::CarpetaFueraPatron => "CARPETA_FUERA_PATRON",
            AnomalyKind::CajaDuplicada => "CAJA_DUPLICADA",
            AnomalyKind::PdfIlegible => "PDF_ILEGIBLE",
            AnomalyKind::PdfSinPaginas => "PDF_SIN_PAGINAS",
            AnomalyKind::SinPgnddhh => "SIN_PGNDDHH",
            AnomalyKind::NivelExtra => "NIVEL_EXTRA",
            AnomalyKind::CajaVacia => "CAJA_VACIA",
            AnomalyKind::PdfSuelto => "PDF_SUELTO",
            AnomalyKind::CarpetaVacia => "CARPETA_VACIA",
            AnomalyKind::ArchivoNoPdf => "ARCHIVO_NO_PDF",
            AnomalyKind::NombreMayusculas => "NOMBRE_MAYUSCULAS",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.code() == code)
    }

    pub fn severity(self) -> Severity {
        match self {
            AnomalyKind::NombrePgnddhhMal | AnomalyKind::CajaNombreMal | AnomalyKind::CajaDuplicada | AnomalyKind::PdfIlegible | AnomalyKind::PdfSinPaginas => {
                Severity::Alta
            }
            AnomalyKind::CarpetaFueraPatron | AnomalyKind::SinPgnddhh | AnomalyKind::NivelExtra | AnomalyKind::CajaVacia | AnomalyKind::PdfSuelto => Severity::Media,
            AnomalyKind::CarpetaVacia | AnomalyKind::ArchivoNoPdf | AnomalyKind::NombreMayusculas => Severity::Baja,
        }
    }

    /// Descripción corta para listados.
    pub fn label(self) -> &'static str {
        match self {
            AnomalyKind::NombrePgnddhhMal => "Carpeta objetivo mal nombrada",
            AnomalyKind::CajaNombreMal => "Caja mal nombrada",
            AnomalyKind::CarpetaFueraPatron => "Carpeta que no es una caja",
            AnomalyKind::CajaDuplicada => "Caja duplicada",
            AnomalyKind::PdfIlegible => "PDF ilegible",
            AnomalyKind::PdfSinPaginas => "PDF con 0 páginas",
            AnomalyKind::SinPgnddhh => "Usuario sin carpeta objetivo",
            AnomalyKind::NivelExtra => "Nivel de más",
            AnomalyKind::CajaVacia => "Caja sin PDFs",
            AnomalyKind::PdfSuelto => "PDF fuera de una caja",
            AnomalyKind::CarpetaVacia => "Carpeta vacía",
            AnomalyKind::ArchivoNoPdf => "Archivos que no son PDF",
            AnomalyKind::NombreMayusculas => "Mayúsculas distintas",
        }
    }
}

/// Una anomalía encontrada en la red.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anomaly {
    pub kind: AnomalyKind,
    pub host: String,
    pub share: String,
    /// Carpeta o archivo afectado (ruta completa).
    pub path: String,
    pub parent: String,
    pub user_folder: String,
    pub detail: String,
    /// Nombre probable (solo para nombres mal escritos).
    pub suggestion: String,
    /// Elementos afectados debajo (PDFs, archivos o carpetas, según el tipo).
    pub item_count: u32,
    pub dir_mtime: Option<i64>,
}

impl Anomaly {
    pub fn new(kind: AnomalyKind, host: &str, share: &str, path: impl Into<String>) -> Self {
        Self {
            kind,
            host: host.to_string(),
            share: share.to_string(),
            path: path.into(),
            parent: String::new(),
            user_folder: String::new(),
            detail: String::new(),
            suggestion: String::new(),
            item_count: 0,
            dir_mtime: None,
        }
    }
    pub fn severity(&self) -> Severity {
        self.kind.severity()
    }
}

/// Reglas del detector (ver `[anomalies]` en la configuración).
#[derive(Debug, Clone)]
pub struct AnomalyRules {
    /// Profundidad de la carpeta que contiene a la carpeta objetivo: 1 = la carpeta del usuario.
    pub expected_target_depth: usize,
    pub fuzzy_distance: usize,
    /// Nombres de archivo que se ignoran dentro de las cajas (en minúsculas).
    pub ignore_files: Vec<String>,
    /// Tope de entradas que se cuentan debajo de una carpeta sospechosa.
    pub count_cap: usize,
}

impl Default for AnomalyRules {
    fn default() -> Self {
        Self { expected_target_depth: 1, fuzzy_distance: 2, ignore_files: vec!["thumbs.db".into(), "desktop.ini".into()], count_cap: 5000 }
    }
}

/// Sección `[anomalies]` del archivo de configuración.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AnomalyConfig {
    pub enabled: bool,
    pub expected_target_depth: usize,
    pub fuzzy_distance: usize,
    pub ignore_files: Vec<String>,
    pub count_cap: usize,
}

impl Default for AnomalyConfig {
    fn default() -> Self {
        let r = AnomalyRules::default();
        Self { enabled: true, expected_target_depth: r.expected_target_depth, fuzzy_distance: r.fuzzy_distance, ignore_files: r.ignore_files, count_cap: r.count_cap }
    }
}

impl AnomalyConfig {
    pub fn rules(&self) -> Option<AnomalyRules> {
        self.enabled.then(|| AnomalyRules {
            expected_target_depth: self.expected_target_depth,
            fuzzy_distance: self.fuzzy_distance,
            ignore_files: self.ignore_files.iter().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect(),
            count_cap: self.count_cap.max(1),
        })
    }
}

// ───── clasificadores de nombres ─────

/// Distancia de edición (Levenshtein) entre dos cadenas.
pub fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Minúsculas y solo letras/dígitos: `"PGN DDHH_"` → `"pgnddhh"`.
pub fn squash(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// ¿Se parece `name` a la carpeta objetivo sin ser exactamente ella?
pub fn target_like(name: &str, target: &str, max_dist: usize) -> bool {
    let t = squash(target);
    let a = squash(name);
    if t.len() < 4 || a.is_empty() {
        return false;
    }
    levenshtein(&a, &t) <= max_dist
}

fn box_like_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*(?:caja[\s\-_.]*)?([A-Za-z])[\s\-_.]*([0-9OoIil]{4,9})(?:[^0-9A-Za-z]|$)").unwrap())
}

/// Nombre probable de una caja mal escrita: `N-2205`, `n 2205`, `N2205 copia`, `N22O5`, `CAJA N2205`…
/// Solo devuelve algo si el resultado cumple el patrón de caja configurado.
pub fn suggest_box(name: &str, box_re: &Regex) -> Option<String> {
    let caps = box_like_re().captures(name)?;
    let letter = caps.get(1)?.as_str().to_uppercase();
    let raw = caps.get(2)?.as_str();
    let digits: String = raw
        .chars()
        .map(|c| match c {
            'O' | 'o' => '0',
            'I' | 'i' | 'l' => '1',
            c => c,
        })
        .collect();
    if raw.chars().filter(char::is_ascii_digit).count() < 3 {
        return None;
    }
    let cand = format!("{letter}{digits}");
    box_re.is_match(&cand).then_some(cand)
}

/// ¿Tiene una racha de 4 o más dígitos (señal de que quiso ser una caja)?
pub fn has_digit_run(name: &str) -> bool {
    let mut run = 0;
    for c in name.chars() {
        if c.is_ascii_digit() {
            run += 1;
            if run >= 4 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// Clasifica una carpeta dentro del objetivo que no cumple el patrón de caja.
pub fn classify_non_box(name: &str, box_re: &Regex) -> (AnomalyKind, String) {
    if let Some(s) = suggest_box(name, box_re) {
        (AnomalyKind::CajaNombreMal, s)
    } else if has_digit_run(name) {
        (AnomalyKind::CajaNombreMal, String::new())
    } else {
        (AnomalyKind::CarpetaFueraPatron, String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn re() -> Regex {
        Regex::new(r"^[A-Za-z]\d{4,9}$").unwrap()
    }

    #[test]
    fn levenshtein_basico() {
        assert_eq!(levenshtein("pgnddhh", "pgnddhh"), 0);
        assert_eq!(levenshtein("pgndhh", "pgnddhh"), 1);
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(levenshtein("kitten", "sitting"), 3);
    }

    #[test]
    fn carpeta_objetivo_parecida() {
        for n in ["PGNDHH", "PGNDDHH_", "PGN DDHH", "pgnddhh ", "PGNDDH", "PGNDDDHH", "PGMDDHH", "PGNDDHH2"] {
            assert!(target_like(n, "PGNDDHH", 2), "{n}");
        }
        for n in ["juan", "OTRA", "N2205", "documentos", "PGN"] {
            assert!(!target_like(n, "PGNDDHH", 2), "{n}");
        }
    }

    #[test]
    fn sugerencias_de_caja() {
        let r = re();
        for (n, s) in [
            ("N-2205", "N2205"),
            ("N 2205", "N2205"),
            ("n2205 ", "N2205"),
            ("n2205", "N2205"),
            ("N2205 copia", "N2205"),
            ("N2205 (1)", "N2205"),
            ("N22O5", "N2205"),
            ("CAJA N2205", "N2205"),
            ("Caja-N_2205", "N2205"),
            ("N_2205", "N2205"),
        ] {
            assert_eq!(suggest_box(n, &r).as_deref(), Some(s), "{n}");
        }
        assert_eq!(suggest_box("2205", &r), None);
        assert_eq!(suggest_box("OTRA", &r), None);
        assert_eq!(suggest_box("Nolina", &r), None);
        assert_eq!(suggest_box("N123", &r), None, "muy corta");
    }

    #[test]
    fn clasifica_carpetas_que_no_son_caja() {
        let r = re();
        assert_eq!(classify_non_box("N-2205", &r), (AnomalyKind::CajaNombreMal, "N2205".into()));
        assert_eq!(classify_non_box("2205", &r), (AnomalyKind::CajaNombreMal, String::new()), "sin letra: no se puede sugerir");
        assert_eq!(classify_non_box("scans viejos", &r), (AnomalyKind::CarpetaFueraPatron, String::new()));
    }

    #[test]
    fn codigos_ida_y_vuelta_y_gravedad() {
        for k in AnomalyKind::ALL {
            assert_eq!(AnomalyKind::from_code(k.code()), Some(k));
            assert_eq!(Severity::from_str(k.severity().as_str()), Some(k.severity()));
        }
        assert_eq!(AnomalyKind::from_code("nada"), None);
        assert!(AnomalyKind::CajaNombreMal.severity() < AnomalyKind::CajaVacia.severity());
    }

    #[test]
    fn reglas_desde_config() {
        let mut c = AnomalyConfig::default();
        c.ignore_files = vec![" Thumbs.DB ".into(), "".into()];
        let r = c.rules().unwrap();
        assert_eq!(r.ignore_files, vec!["thumbs.db".to_string()]);
        c.enabled = false;
        assert!(c.rules().is_none());
    }
}
