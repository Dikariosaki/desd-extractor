//! Qué cajas PYS quiere subir el usuario, y el resumen por caja que muestra la aplicación.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};

use crate::azure_plan::{pys_folder, Decision, Hold, Planned};
use crate::normalize_box;
use crate::upload_store::{BlobState, BlobStatus};

/// Cajas PYS elegidas (siempre a 6 dígitos).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Selection {
    /// Subir también las cajas que aparezcan después (las que no están en ninguna de las dos listas).
    pub new_boxes: bool,
    pub marked: BTreeSet<String>,
    pub unmarked: BTreeSet<String>,
}

impl Selection {
    pub fn includes(&self, pys: &str) -> bool {
        self.marked.contains(pys) || (self.new_boxes && !self.unmarked.contains(pys))
    }

    pub fn set(&mut self, pys: &str, on: bool) {
        let (add, remove) = if on { (&mut self.marked, &mut self.unmarked) } else { (&mut self.unmarked, &mut self.marked) };
        remove.remove(pys);
        add.insert(pys.to_string());
    }

    /// Anota cada caja que ya existe según lo guardado, para que `new_boxes` solo afecte a las que lleguen después.
    pub fn pin<'a>(&mut self, saved: &Selection, existing: impl IntoIterator<Item = &'a str>) {
        for pys in existing {
            if !self.marked.contains(pys) && !self.unmarked.contains(pys) {
                self.set(pys, saved.includes(pys));
            }
        }
    }

    /// `true` si con esto no se puede subir ninguna caja.
    pub fn is_empty(&self) -> bool {
        !self.new_boxes && self.marked.is_empty()
    }
}

/// Números de caja PYS de un texto pegado (una columna de Excel, comas, espacios…).
/// Devuelve los números y cuántos trozos no eran un número de caja.
pub fn pys_list(text: &str) -> (BTreeSet<String>, usize) {
    let mut found = BTreeSet::new();
    let mut other = 0;
    for token in text.split(|c: char| c.is_whitespace() || c == ',' || c == ';').filter(|t| !t.is_empty()) {
        match pys_folder(token) {
            Some(pys) => {
                found.insert(pys);
            }
            None => other += 1,
        }
    }
    (found, other)
}

/// Rango de cajas PYS escrito por el usuario (`121` y `000121` son la misma), en cualquier orden.
pub fn pys_range(from: &str, to: &str) -> Option<RangeInclusive<u64>> {
    let number = |s: &str| pys_folder(s)?.parse::<u64>().ok();
    let (a, b) = (number(from)?, number(to)?);
    Some(a.min(b)..=a.max(b))
}

/// Cómo está una caja, para darle color en la tabla.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    /// Falta subirla.
    Pending,
    /// Ya está en Azure.
    InAzure,
    /// Toda o parte de la caja no se sube.
    Held,
    /// Hay archivos distintos de los que están en Azure.
    Problem,
}

/// Una fila de la tabla «qué subir»: una caja PYS, o una caja del NAS que todavía no tiene número PYS.
#[derive(Debug, Clone)]
pub struct BoxRow {
    pub pys: Option<String>,
    /// Cajas del NAS (Proc) que la componen.
    pub procs: Vec<String>,
    /// PDFs que se subirían si está marcada (sin número PYS: todos los que tiene).
    pub files: usize,
    pub bytes: u64,
    pub duplicated: bool,
    /// Una de sus cajas del NAS que está en más de una carpeta (para ir a compararlas).
    pub duplicated_proc: Option<String>,
    pub note: String,
    pub kind: RowKind,
}

#[derive(Default)]
struct Acc {
    procs: BTreeSet<String>,
    folders: HashMap<String, BTreeSet<String>>,
    total: (usize, u64),
    up: (usize, u64),
    up_in_azure: usize,
    up_different: usize,
    in_azure: usize,
    held: usize,
    reason: Option<Hold>,
    dup_hold: bool,
    dup_hold_proc: Option<String>,
}

/// Resume el plan por caja. Las filas con número PYS van primero y en orden numérico.
pub fn box_rows(planned: &[Planned], states: &HashMap<String, BlobState>, container: &str, upload_duplicates: bool) -> Vec<BoxRow> {
    let mut acc: BTreeMap<(bool, u64, String), (Option<String>, Acc)> = BTreeMap::new();
    for p in planned {
        let proc = normalize_box(&p.file.box_key);
        let key = match &p.pys {
            Some(n) => (false, n.parse().unwrap_or(u64::MAX), n.clone()),
            None => (true, 0, proc.clone()),
        };
        let a = &mut acc.entry(key).or_insert_with(|| (p.pys.clone(), Acc::default())).1;
        if matches!(p.decision, Decision::Hold(Hold::DuplicadaNoElegida | Hold::DuplicadaEmpate | Hold::DuplicadaApagada)) {
            a.dup_hold_proc.get_or_insert_with(|| proc.clone());
        }
        a.procs.insert(proc.clone());
        a.folders.entry(proc).or_default().insert(p.file.box_path.clone());
        a.total = (a.total.0 + 1, a.total.1 + p.file.size);
        let in_azure = states.get(&p.file.path).is_some_and(|s| s.status.in_azure());
        a.in_azure += usize::from(in_azure);
        match &p.decision {
            Decision::Upload(blob) => {
                a.up = (a.up.0 + 1, a.up.1 + p.file.size);
                // Solo cuenta lo que ya está en el destino actual.
                let target = format!("{}/{blob}", container.trim());
                match states.get(&p.file.path).filter(|s| s.target == target).map(|s| s.status) {
                    Some(BlobStatus::Diferente) => a.up_different += 1,
                    Some(s) if s.in_azure() => a.up_in_azure += 1,
                    _ => {}
                }
            }
            Decision::Hold(h) => {
                if matches!(h, Hold::DuplicadaNoElegida | Hold::DuplicadaEmpate | Hold::DuplicadaApagada) {
                    a.dup_hold = true;
                }
                // La copia que pierde de una duplicada no es algo «que no se sube»: sube la otra.
                if *h != Hold::DuplicadaNoElegida {
                    a.held += 1;
                    a.reason.get_or_insert(*h);
                }
            }
        }
    }
    acc.into_values()
        .map(|(pys, a)| {
            let duplicated = a.dup_hold || a.folders.values().any(|f| f.len() > 1);
            let shared = a.folders.iter().filter(|(_, f)| f.len() > 1).map(|(proc, _)| proc).min();
            let duplicated_proc = shared.cloned().or(a.dup_hold_proc.clone());
            let reason = a.reason.map_or("", Hold::label);
            let note = if pys.is_none() {
                reason.to_string()
            } else if duplicated && !upload_duplicates && a.up.0 == 0 {
                "Duplicada: no se sube (interruptor apagado)".to_string()
            } else {
                let mut note = if a.up.0 == 0 {
                    if a.in_azure > 0 { "Ya en Azure".to_string() } else { reason.to_string() }
                } else {
                    let mut s = match a.up_in_azure {
                        0 => "Pendiente".to_string(),
                        n if n == a.up.0 => "Ya en Azure".to_string(),
                        n => format!("En Azure {n} de {}", a.up.0),
                    };
                    if a.up_different > 0 {
                        s.push_str(&format!(" · {} distintos en Azure", a.up_different));
                    }
                    if a.held > 0 {
                        s.push_str(&format!(" · {} retenidos", a.held));
                    }
                    s
                };
                if duplicated {
                    note = format!("{} · {note}", if upload_duplicates { "Duplicada" } else { "Duplicada en parte" });
                }
                note
            };
            let kind = if a.up_different > 0 {
                RowKind::Problem
            } else if pys.is_none() || a.held > 0 || (duplicated && !upload_duplicates) || (a.up.0 == 0 && a.in_azure == 0) {
                RowKind::Held
            } else if a.up_in_azure == a.up.0 {
                RowKind::InAzure
            } else {
                RowKind::Pending
            };
            let (files, bytes) = if pys.is_some() { a.up } else { a.total };
            BoxRow { pys, procs: a.procs.into_iter().collect(), files, bytes, duplicated, duplicated_proc, note, kind }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::azure_plan::{plan, NasFile, PlanOptions, Planimetria};

    #[test]
    fn marcar_desmarcar_y_cajas_nuevas() {
        let mut s = Selection::default();
        assert!(s.is_empty() && !s.includes("000121"));
        s.set("000121", true);
        assert!(s.includes("000121") && !s.includes("000122"));
        s.pin(&s.clone(), ["000121", "000122"]);
        s.new_boxes = true;
        assert!(s.includes("000121") && !s.includes("000122") && s.includes("000999"));
        s.set("000122", true);
        assert!(s.includes("000122") && s.unmarked.is_empty());
    }

    #[test]
    fn el_rango_es_por_numero_de_caja_pys() {
        assert_eq!(pys_range("000125", "121"), Some(121..=125));
        assert_eq!(pys_range("A12", "121"), None);
        assert_eq!(pys_range("", "121"), None);
    }

    #[test]
    fn las_filas_van_por_caja_pys_y_no_por_proc() {
        let file = |proc: &str, user: &str, name: &str| NasFile {
            id: 1,
            box_key: proc.into(),
            box_path: format!(r"\\s\{user}\{proc}"),
            name: name.into(),
            rel_path: name.trim_end_matches(".pdf").into(),
            path: format!(r"\\s\{user}\{proc}\{name}"),
            size: 10,
            mtime: 0,
            pages: Some(1),
            error: None,
        };
        let inv = |a: &str, p: &str| Planimetria { archivo_central: a.into(), pys_box: p.into() };
        let files = [file("A0001", "u", "a.pdf"), file("A0002", "u", "b.pdf"), file("A0002", "v", "c.pdf"), file("A0002", "v", "d.pdf"), file("A0003", "u", "e.pdf")];
        let opts = PlanOptions { prefix: "E".into(), now: 10_000, settle_seconds: 60, max_file_bytes: 1000, upload_duplicates: false };
        let inventory = [inv("A0001", "200"), inv("A0002", "100")];
        let rows = box_rows(&plan(&files, &inventory, &opts), &HashMap::new(), "c", false);
        assert_eq!(rows.iter().map(|r| r.pys.as_deref()).collect::<Vec<_>>(), vec![Some("000100"), Some("000200"), None]);
        assert_eq!((rows[0].files, rows[0].duplicated), (0, true));
        assert_eq!((rows[1].files, rows[1].note.as_str()), (1, "Pendiente"));
        assert_eq!(rows[2].procs, vec!["A0003".to_string()]);
        assert_eq!(rows.iter().map(|r| r.kind).collect::<Vec<_>>(), vec![RowKind::Held, RowKind::Pending, RowKind::Held]);
        let on = PlanOptions { upload_duplicates: true, ..opts };
        let rows = box_rows(&plan(&files, &inventory, &on), &HashMap::new(), "c", true);
        assert_eq!((rows[0].files, rows[0].note.as_str()), (2, "Duplicada · Pendiente"));
    }
}

#[cfg(test)]
mod list_tests {
    use super::pys_list;

    #[test]
    fn lee_una_columna_pegada() {
        let (found, other) = pys_list("Caja PYS\r\n000009\r\n9\t20002394, 20002396;\n\nC2835");
        assert_eq!(found.into_iter().collect::<Vec<_>>(), ["000009", "20002394", "20002396"]);
        assert_eq!(other, 3);
    }
}
