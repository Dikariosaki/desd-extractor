//! Decide qué PDFs se suben a Azure, con qué nombre, y por qué no se suben los demás.
//! Es lógica pura (sin red ni disco): el agente y el simulacro de la aplicación usan exactamente esta.

use std::collections::{BTreeMap, HashMap};

use crate::normalize_box;

/// Fila activa de `NAS_FILE` (con los datos de su caja).
#[derive(Debug, Clone)]
pub struct NasFile {
    pub id: i64,
    pub box_key: String,
    pub box_path: String,
    pub name: String,
    pub rel_path: String,
    pub path: String,
    pub size: u64,
    /// Segundos Unix (UTC).
    pub mtime: i64,
    pub pages: Option<i32>,
    pub error: Option<String>,
}

/// Fila de `planimetria` de la empresa elegida.
#[derive(Debug, Clone)]
pub struct Planimetria {
    pub archivo_central: String,
    pub pys_box: String,
}

#[derive(Debug, Clone)]
pub struct PlanOptions {
    pub prefix: String,
    /// «Ahora» en segundos Unix.
    pub now: i64,
    pub settle_seconds: u64,
    pub max_file_bytes: u64,
    /// Subir las cajas duplicadas (la copia con más PDFs). Si no, se retienen.
    pub upload_duplicates: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Hold {
    SinPlanimetria,
    PysInvalido,
    DuplicadaNoElegida,
    DuplicadaApagada,
    DuplicadaEmpate,
    Subcarpeta,
    Ilegible,
    Reciente,
    MuyGrande,
    NombreInvalido,
    Colision,
    PlanimetriaAmbigua,
}

impl Hold {
    pub fn label(self) -> &'static str {
        match self {
            Hold::SinPlanimetria => "La caja no está en planimetría",
            Hold::PysInvalido => "La caja PYS de planimetría está vacía o no es un número",
            Hold::DuplicadaNoElegida => "Caja duplicada: se sube la copia con más PDF",
            Hold::DuplicadaApagada => "Caja duplicada: la subida de duplicadas está apagada",
            Hold::DuplicadaEmpate => "Caja duplicada: las copias empatan, resuélvela",
            Hold::Subcarpeta => "Está en una subcarpeta de la caja",
            Hold::Ilegible => "PDF ilegible o sin páginas",
            Hold::Reciente => "Modificado hace poco: esperando",
            Hold::MuyGrande => "Supera el tamaño máximo",
            Hold::NombreInvalido => "Nombre de archivo no válido",
            Hold::Colision => "Dos archivos caerían en la misma ruta de Azure",
            Hold::PlanimetriaAmbigua => "La caja tiene dos cajas PYS distintas en planimetría",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Ruta dentro del contenedor.
    Upload(String),
    Hold(Hold),
}

#[derive(Debug, Clone)]
pub struct Planned {
    pub file: NasFile,
    pub decision: Decision,
    /// Caja PYS a 6 dígitos, si planimetría la da sin ambigüedad.
    pub pys: Option<String>,
}

/// Número de caja PYS a 6 dígitos (`3` y `000003` son la misma). `None` si no es un número.
pub fn pys_folder(pys: &str) -> Option<String> {
    let t = pys.trim();
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = t.trim_start_matches('0');
    (!n.is_empty()).then(|| format!("{n:0>6}"))
}

/// Ruta del blob: `<prefijo>/<pys>/<nombre sin extensión>.pdf`.
fn blob_path(prefix: &str, pys: &str, name: &str) -> Option<String> {
    let cut = name.len().checked_sub(4)?;
    let stem = name.get(..cut)?;
    if !name.get(cut..)?.eq_ignore_ascii_case(".pdf") || stem.trim().is_empty() || name.chars().any(|c| c == '/' || c == '\\' || c.is_control()) {
        return None;
    }
    let prefix = prefix.trim().trim_matches('/');
    Some(if prefix.is_empty() { format!("{pys}/{stem}.pdf") } else { format!("{prefix}/{pys}/{stem}.pdf") })
}

/// Una copia de una caja duplicada: su carpeta y sus PDFs `(ruta relativa sin .pdf, tamaño, mtime)`.
pub type Copy<'a> = (&'a str, Vec<(String, u64, i64)>);

/// Entre varias carpetas de una misma caja, la que tiene más PDFs; a igualdad, la del PDF más reciente.
/// `None` = empate entre copias distintas.
pub fn winning_copy<'a>(copies: &[Copy<'a>]) -> Option<&'a str> {
    let newest = |v: &[(String, u64, i64)]| v.iter().map(|f| f.2).max().unwrap_or(i64::MIN);
    let rank = |v: &[(String, u64, i64)]| (v.len(), newest(v));
    let top = copies.iter().map(|c| rank(&c.1)).max()?;
    let mut tied: Vec<&Copy> = copies.iter().filter(|c| rank(&c.1) == top).collect();
    tied.sort_by_key(|c| c.0);
    let contents = |v: &[(String, u64, i64)]| {
        let mut c: Vec<(String, u64)> = v.iter().map(|f| (f.0.to_lowercase(), f.1)).collect();
        c.sort();
        c
    };
    let first = contents(&tied[0].1);
    tied.iter().all(|c| contents(&c.1) == first).then_some(tied[0].0)
}

pub fn plan(files: &[NasFile], planimetria: &[Planimetria], opts: &PlanOptions) -> Vec<Planned> {
    // Caja → número PYS; `None` = planimetría la tiene dos veces con números distintos.
    let mut pys: HashMap<String, Option<&str>> = HashMap::new();
    for p in planimetria {
        let slot = pys.entry(normalize_box(&p.archivo_central)).or_insert(Some(p.pys_box.as_str()));
        if slot.is_some_and(|v| pys_folder(v) != pys_folder(&p.pys_box)) {
            *slot = None;
        }
    }
    let mut boxes: HashMap<String, BTreeMap<&str, Vec<&NasFile>>> = HashMap::new();
    for f in files {
        boxes.entry(normalize_box(&f.box_key)).or_default().entry(f.box_path.as_str()).or_default().push(f);
    }
    let winners: HashMap<&String, Option<&str>> = boxes
        .iter()
        .map(|(k, copies)| {
            let c: Vec<Copy> = copies.iter().map(|(path, v)| (*path, v.iter().map(|f| (f.rel_path.clone(), f.size, f.mtime)).collect())).collect();
            (k, winning_copy(&c))
        })
        .collect();

    let decide = |f: &NasFile| -> Decision {
        let key = normalize_box(&f.box_key);
        let Some(slot) = pys.get(&key) else { return Decision::Hold(Hold::SinPlanimetria) };
        let Some(raw) = slot else { return Decision::Hold(Hold::PlanimetriaAmbigua) };
        let Some(folder) = pys_folder(raw) else { return Decision::Hold(Hold::PysInvalido) };
        if boxes[&key].len() > 1 && !opts.upload_duplicates {
            return Decision::Hold(Hold::DuplicadaApagada);
        }
        match winners.get(&key).copied().flatten() {
            None => return Decision::Hold(Hold::DuplicadaEmpate),
            Some(w) if w != f.box_path => return Decision::Hold(Hold::DuplicadaNoElegida),
            Some(_) => {}
        }
        if f.rel_path.contains(['\\', '/']) {
            return Decision::Hold(Hold::Subcarpeta);
        }
        if f.error.is_some() || f.pages.is_none_or(|p| p <= 0) || f.size == 0 {
            return Decision::Hold(Hold::Ilegible);
        }
        if f.size > opts.max_file_bytes {
            return Decision::Hold(Hold::MuyGrande);
        }
        if f.mtime > opts.now - opts.settle_seconds as i64 {
            return Decision::Hold(Hold::Reciente);
        }
        match blob_path(&opts.prefix, &folder, &f.name) {
            Some(b) => Decision::Upload(b),
            None => Decision::Hold(Hold::NombreInvalido),
        }
    };
    let number = |f: &NasFile| pys.get(&normalize_box(&f.box_key)).copied().flatten().and_then(pys_folder);
    let mut out: Vec<Planned> = files.iter().map(|f| Planned { decision: decide(f), pys: number(f), file: f.clone() }).collect();

    // Azure distingue mayúsculas y Windows no: dos rutas que solo difieren en eso también se retienen.
    let mut count: HashMap<String, usize> = HashMap::new();
    for p in &out {
        if let Decision::Upload(b) = &p.decision {
            *count.entry(b.to_lowercase()).or_default() += 1;
        }
    }
    for p in &mut out {
        if matches!(&p.decision, Decision::Upload(b) if count[&b.to_lowercase()] > 1) {
            p.decision = Decision::Hold(Hold::Colision);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_000_000;

    fn file(id: i64, box_path: &str, name: &str, size: u64, mtime: i64) -> NasFile {
        let key = box_path.rsplit('\\').next().unwrap().to_string();
        NasFile {
            id,
            box_key: key,
            box_path: box_path.into(),
            name: name.rsplit('\\').next().unwrap().into(),
            rel_path: name[..name.len() - 4].into(),
            path: format!(r"{box_path}\{name}"),
            size,
            mtime,
            pages: Some(3),
            error: None,
        }
    }

    fn pl(a: &str, p: &str) -> Planimetria {
        Planimetria { archivo_central: a.into(), pys_box: p.into() }
    }

    fn opts() -> PlanOptions {
        PlanOptions { prefix: "Empresa".into(), now: NOW, settle_seconds: 1800, max_file_bytes: 1000, upload_duplicates: true }
    }

    fn decisions(files: &[NasFile], inv: &[Planimetria]) -> Vec<Decision> {
        plan(files, inv, &opts()).into_iter().map(|p| p.decision).collect()
    }

    fn up(s: &str) -> Decision {
        Decision::Upload(s.into())
    }

    #[test]
    fn la_ruta_usa_la_caja_pys_a_seis_digitos() {
        let f = [file(1, r"\\s\u\A1234", "10001.PDF", 10, 0), file(2, r"\\s\u\A1234", "10002 (2).pdf", 10, 0)];
        assert_eq!(decisions(&f, &[pl("CAJA a1234", "123")]), vec![up("Empresa/000123/10001.pdf"), up("Empresa/000123/10002 (2).pdf")]);
        assert_eq!(pys_folder("000123").as_deref(), Some("000123"));
        assert_eq!(pys_folder("0000000"), None);
        assert_eq!(pys_folder("A12"), None);
    }

    #[test]
    fn motivos_de_retencion() {
        let mut bad = file(3, r"\\s\u\A1234", "c.pdf", 10, 0);
        bad.pages = None;
        let f = [
            file(1, r"\\s\u\X1", "a.pdf", 10, 0),
            file(2, r"\\s\u\A1234", r"sub\b.pdf", 10, 0),
            bad,
            file(4, r"\\s\u\A1234", "d.pdf", 10, NOW - 10),
            file(5, r"\\s\u\A1234", "e.pdf", 2000, 0),
            file(6, r"\\s\u\I2000", "f.pdf", 10, 0),
        ];
        let h = |x| Decision::Hold(x);
        assert_eq!(
            decisions(&f, &[pl("A1234", "123"), pl("I2000", "")]),
            vec![h(Hold::SinPlanimetria), h(Hold::Subcarpeta), h(Hold::Ilegible), h(Hold::Reciente), h(Hold::MuyGrande), h(Hold::PysInvalido)]
        );
    }

    #[test]
    fn de_una_caja_duplicada_sube_la_copia_con_mas_pdf() {
        // La de ana es más reciente, pero la de beto tiene más PDFs.
        let f = [file(1, r"\\s\ana\A1234", "a.pdf", 10, 500), file(2, r"\\s\beto\A1234", "a.pdf", 11, 200), file(3, r"\\s\beto\A1234", "b.pdf", 11, 50)];
        let inv = [pl("A1234", "123")];
        assert_eq!(
            decisions(&f, &inv),
            vec![Decision::Hold(Hold::DuplicadaNoElegida), up("Empresa/000123/a.pdf"), up("Empresa/000123/b.pdf")]
        );
        let off = PlanOptions { upload_duplicates: false, ..opts() };
        assert!(plan(&f, &inv, &off).iter().all(|p| p.decision == Decision::Hold(Hold::DuplicadaApagada)));
    }

    #[test]
    fn un_empate_entre_copias_distintas_se_retiene_y_entre_iguales_no() {
        let inv = [pl("A1234", "123")];
        let distinct = [file(1, r"\\s\ana\A1234", "a.pdf", 10, 100), file(2, r"\\s\beto\A1234", "a.pdf", 11, 100)];
        assert!(decisions(&distinct, &inv).iter().all(|d| *d == Decision::Hold(Hold::DuplicadaEmpate)));
        let same = [file(1, r"\\s\ana\A1234", "a.pdf", 10, 100), file(2, r"\\s\beto\A1234", "a.pdf", 10, 100)];
        assert_eq!(decisions(&same, &inv), vec![up("Empresa/000123/a.pdf"), Decision::Hold(Hold::DuplicadaNoElegida)]);
    }

    #[test]
    fn dos_cajas_con_la_misma_pys_no_se_pisan() {
        let one = [file(9, r"\\s\u\I1", "z.pdf", 10, 0)];
        assert_eq!(decisions(&one, &[pl("I1", "3"), pl("CAJA I1", "4")]), vec![Decision::Hold(Hold::PlanimetriaAmbigua)]);
        let f = [file(1, r"\\s\u\I1", "a.pdf", 10, 0), file(2, r"\\s\u\I2", "A.pdf", 10, 0)];
        assert!(decisions(&f, &[pl("I1", "3"), pl("I2", "000003")]).iter().all(|d| *d == Decision::Hold(Hold::Colision)));
    }
}
