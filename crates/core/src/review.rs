//! Cruce entre lo hallado en disco y las filas de `result_status`: construye la revisión ANTES → DESPUÉS.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::config::{Config, ItemsMode};
use crate::store::BoxRow;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    /// Se actualizará.
    Update,
    /// El valor en BD ya coincide.
    NoChange,
    /// Hay fila en BD pero se omite (ver `reason`).
    Skipped,
    /// Caja en disco sin fila en `result_status`.
    NoDbRow,
    /// Fila en BD sin carpeta en disco.
    NoDisk,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Update => "ACTUALIZAR",
            Action::NoChange => "SIN_CAMBIO",
            Action::Skipped => "OMITIDA",
            Action::NoDbRow => "SIN_FILA_EN_BD",
            Action::NoDisk => "SIN_CARPETA_EN_DISCO",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "ACTUALIZAR" => Action::Update,
            "SIN_CAMBIO" => Action::NoChange,
            "SIN_FILA_EN_BD" => Action::NoDbRow,
            "SIN_CARPETA_EN_DISCO" => Action::NoDisk,
            _ => Action::Skipped,
        }
    }

    fn order(self) -> u8 {
        match self {
            Action::Update => 0,
            Action::Skipped => 1,
            Action::NoChange => 2,
            Action::NoDbRow => 3,
            Action::NoDisk => 4,
        }
    }
}

/// Fila de `result_status` con las cajas (`result_file.carpeta`) que referencia.
#[derive(Debug, Clone, Default)]
pub struct DbRow {
    pub result_id: i32,
    pub empresa_id: i32,
    pub status: String,
    pub total_files: Option<i32>,
    pub total_items: Option<i32>,
    pub sample_percent: Option<i32>,
    /// Columna `result_status.models` (lista de modelos; cada página genera un item por modelo).
    pub models: Option<String>,
    /// Columna `result_status.total_pages`.
    pub total_pages: Option<i32>,
    /// Filas de `result_file` del result y suma de su `pages` (lo que midió el worker de DESD).
    pub file_rows: Option<i64>,
    pub file_pages: Option<i64>,
    /// Cajas distintas (normalizadas) de los archivos del result.
    pub box_keys: Vec<String>,
}

/// Nº de modelos de una lista (`a,b;c|d`); 0 si está vacía.
pub fn models_count(models: Option<&str>) -> i32 {
    models
        .map(|m| m.split([',', ';', '|']).filter(|s| !s.trim().is_empty()).count() as i32)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewRow {
    pub box_key: String,
    pub box_name: String,
    pub path: String,
    pub user: String,
    pub is_duplicate: bool,
    pub files_count: i64,
    pub pages_total: i64,
    pub result_id: Option<i32>,
    pub empresa_id: Option<i32>,
    pub db_status: Option<String>,
    pub sample_percent: Option<i32>,
    pub before_files: Option<i32>,
    pub before_items: Option<i32>,
    pub new_files: Option<i32>,
    pub new_items: Option<i32>,
    pub action: Action,
    pub reason: String,
    pub selected: bool,
    /// Items por página usados para calcular `new_items` (nº de modelos).
    #[serde(default)]
    pub items_factor: Option<i32>,
    /// `result_status.total_pages` de la BD (solo informativo / verificación).
    #[serde(default)]
    pub db_pages: Option<i32>,
    /// Suma de `result_file.pages` de la BD (solo informativo / verificación).
    #[serde(default)]
    pub file_pages: Option<i64>,
}

impl ReviewRow {
    fn from_box(b: &BoxRow) -> Self {
        Self {
            box_key: b.box_key.clone(),
            box_name: b.box_name.clone(),
            path: b.primary_path.clone(),
            user: b.user.clone(),
            is_duplicate: b.is_duplicate,
            files_count: b.files_count,
            pages_total: b.pages_total,
            result_id: None,
            empresa_id: None,
            db_status: None,
            sample_percent: None,
            before_files: None,
            before_items: None,
            new_files: None,
            new_items: None,
            action: Action::NoDbRow,
            reason: String::new(),
            selected: false,
            items_factor: None,
            db_pages: None,
            file_pages: None,
        }
    }

    fn attach(&mut self, r: &DbRow) {
        self.result_id = Some(r.result_id);
        self.empresa_id = Some(r.empresa_id);
        self.db_status = Some(r.status.clone());
        self.sample_percent = r.sample_percent;
        self.before_files = r.total_files;
        self.before_items = r.total_items;
        self.db_pages = r.total_pages;
        self.file_pages = r.file_pages;
    }

    /// Diferencia de páginas (nuevo − actual), si hay ambos valores.
    pub fn delta_items(&self) -> Option<i64> {
        Some(self.new_items? as i64 - self.before_items.unwrap_or(0) as i64)
    }
}

/// Construye la revisión. `boxes` viene de SQLite (último escaneo completo), `db` de SQL Server.
pub fn build_review(boxes: &[BoxRow], db: &[DbRow], cfg: &Config) -> Vec<ReviewRow> {
    let disk: HashMap<&str, &BoxRow> = boxes.iter().map(|b| (b.box_key.as_str(), b)).collect();
    let skip: Vec<String> = cfg.skip_statuses.iter().map(|s| s.trim().to_uppercase()).collect();

    let mut out: Vec<ReviewRow> = Vec::new();
    let mut by_box: BTreeMap<&str, Vec<&DbRow>> = BTreeMap::new();

    for r in db {
        if cfg.empresa_id.is_some_and(|e| e != r.empresa_id) {
            continue;
        }
        match r.box_keys.len() {
            0 => {}
            1 => by_box.entry(r.box_keys[0].as_str()).or_default().push(r),
            _ => {
                let first = disk.get(r.box_keys[0].as_str());
                let mut row = match first {
                    Some(b) => ReviewRow::from_box(b),
                    None => empty_row(&r.box_keys[0]),
                };
                row.attach(r);
                row.action = Action::Skipped;
                row.reason = format!("el result referencia varias cajas: {}", r.box_keys.join(", "));
                out.push(row);
            }
        }
    }

    for b in boxes {
        let Some(results) = by_box.get(b.box_key.as_str()) else {
            let mut row = ReviewRow::from_box(b);
            row.reason = "no hay fila en result_status para esta caja".into();
            out.push(row);
            continue;
        };
        for r in results {
            let mut row = ReviewRow::from_box(b);
            row.attach(r);
            let new_files = i32::try_from(b.files_count).ok();
            // items esperados = páginas × nº de modelos (cada página se procesa una vez por modelo).
            let factor = match cfg.items_mode {
                ItemsMode::Pages => Some(1),
                ItemsMode::PagesTimesModels => Some(models_count(r.models.as_deref())).filter(|&k| k > 0),
            };
            let new_items = factor.and_then(|k| b.pages_total.checked_mul(k as i64)).and_then(|v| i32::try_from(v).ok());
            row.items_factor = factor;
            row.new_files = new_files;
            row.new_items = new_items;
            let pages_mismatch = if !cfg.verify_pages {
                None
            } else if let Some(p) = r.total_pages.filter(|&p| p > 0 && p as i64 != b.pages_total) {
                Some(format!("result_status.total_pages = {p} ≠ {} páginas contadas en disco", b.pages_total))
            } else {
                r.file_pages
                    .filter(|&p| p > 0 && p != b.pages_total)
                    .map(|p| format!("SUM(result_file.pages) = {p} ≠ {} páginas contadas en disco", b.pages_total))
            };

            let skip_reason = if results.len() > 1 {
                Some(format!("la caja tiene {} result_id (sublotes/recargas)", results.len()))
            } else if skip.contains(&r.status.trim().to_uppercase()) {
                Some(format!("estado {}: lo gestiona el worker de DESD", r.status))
            } else if cfg.skip_sampled && r.sample_percent.is_some_and(|p| p < 100) {
                Some(format!("muestreo al {}%: el valor esperado no es el total", r.sample_percent.unwrap()))
            } else if b.error_files > 0 {
                Some(format!("{} archivo(s) sin poder contar páginas", b.error_files))
            } else if b.files_count == 0 {
                Some("la carpeta no tiene PDFs".to_string())
            } else if factor.is_none() {
                Some("no se puede calcular items: la columna models está vacía".to_string())
            } else if let Some(m) = pages_mismatch {
                Some(m)
            } else if new_files.is_none() || new_items.is_none() {
                Some("el total excede el rango de int".to_string())
            } else {
                None
            };

            match skip_reason {
                Some(reason) => {
                    row.action = Action::Skipped;
                    row.reason = reason;
                }
                None if row.before_files == row.new_files && row.before_items == row.new_items => {
                    row.action = Action::NoChange;
                }
                None => {
                    row.action = Action::Update;
                    row.selected = true;
                }
            }
            out.push(row);
        }
    }

    for (key, results) in &by_box {
        if disk.contains_key(key) {
            continue;
        }
        for r in results {
            let mut row = empty_row(key);
            row.attach(r);
            row.action = Action::NoDisk;
            row.reason = "no se encontró la carpeta de la caja en disco".into();
            out.push(row);
        }
    }

    out.sort_by(|a, b| (a.action.order(), &a.box_key, a.result_id).cmp(&(b.action.order(), &b.box_key, b.result_id)));
    out
}

fn empty_row(key: &str) -> ReviewRow {
    ReviewRow {
        box_key: key.to_string(),
        box_name: key.to_string(),
        path: String::new(),
        user: String::new(),
        is_duplicate: false,
        files_count: 0,
        pages_total: 0,
        result_id: None,
        empresa_id: None,
        db_status: None,
        sample_percent: None,
        before_files: None,
        before_items: None,
        new_files: None,
        new_items: None,
        action: Action::NoDisk,
        reason: String::new(),
        selected: false,
        items_factor: None,
        db_pages: None,
        file_pages: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(key: &str, files: i64, pages: i64, errors: i64) -> BoxRow {
        BoxRow {
            box_key: key.into(),
            box_name: key.into(),
            primary_path: format!(r"\\srv\u\PGNDDHH\{key}"),
            user: "u".into(),
            share: String::new(),
            is_duplicate: false,
            locations_count: 1,
            files_count: files,
            pages_total: pages,
            error_files: errors,
            size_bytes: 0,
            other_paths: String::new(),
        }
    }

    fn dbr(id: i32, status: &str, f: Option<i32>, i: Option<i32>, boxes: &[&str]) -> DbRow {
        DbRow {
            result_id: id,
            empresa_id: 1,
            status: status.into(),
            total_files: f,
            total_items: i,
            sample_percent: None,
            models: Some("m1".into()),
            box_keys: boxes.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn items_son_paginas_por_modelos() {
        let cfg = Config::default();
        let mut a = dbr(1, "COMPLETED", None, Some(150), &["A1"]);
        a.models = Some("cude, rode,legibility ,tilde,dup".into());
        let mut b = dbr(2, "COMPLETED", None, None, &["B1"]);
        b.models = None;
        let mut c = dbr(3, "COMPLETED", Some(1), Some(10), &["C1"]);
        c.total_pages = Some(7); // la BD dice 7 páginas y en disco hay 10 → omitida
        let mut d = dbr(4, "COMPLETED", None, None, &["D1"]);
        d.file_pages = Some(9); // suma result_file distinta → omitida
        let mut e = dbr(5, "COMPLETED", None, None, &["E1"]);
        e.total_pages = Some(10);
        e.file_pages = Some(10);
        e.models = Some("x,y".into());
        let boxes = vec![bx("A1", 22, 30, 0), bx("B1", 1, 5, 0), bx("C1", 1, 10, 0), bx("D1", 1, 10, 0), bx("E1", 1, 10, 0)];
        let rows = build_review(&boxes, &[a, b, c, d, e], &cfg);
        let get = |k: &str| rows.iter().find(|r| r.box_key == k).unwrap();
        assert_eq!(get("A1").new_items, Some(150)); // 30 × 5 modelos
        assert_eq!(get("A1").items_factor, Some(5));
        assert_eq!(get("A1").action, Action::Update);
        assert_eq!(get("B1").action, Action::Skipped);
        assert!(get("B1").reason.contains("models"));
        assert_eq!(get("C1").action, Action::Skipped);
        assert!(get("C1").reason.contains("total_pages"));
        assert_eq!(get("D1").action, Action::Skipped);
        assert!(get("D1").reason.contains("result_file"));
        assert_eq!(get("E1").new_items, Some(20));
        assert_eq!(get("E1").action, Action::Update);

        // modo «solo páginas» y sin verificación: comportamiento anterior
        let mut cfg2 = Config::default();
        cfg2.items_mode = ItemsMode::Pages;
        cfg2.verify_pages = false;
        let rows = build_review(&boxes, &[dbr(1, "COMPLETED", None, None, &["A1"]), dbr(3, "COMPLETED", None, None, &["C1"])], &cfg2);
        assert_eq!(rows.iter().find(|r| r.box_key == "A1").unwrap().new_items, Some(30));
    }

    fn actions(rows: &[ReviewRow]) -> Vec<(String, Action)> {
        rows.iter().map(|r| (r.box_key.clone(), r.action)).collect()
    }

    #[test]
    fn clasifica_casos() {
        let cfg = Config::default();
        let boxes = vec![
            bx("A1", 3, 30, 0),      // actualizar
            bx("B1", 2, 20, 0),      // sin cambio
            bx("C1", 1, 5, 0),       // en BD con 2 results → omitida
            bx("D1", 1, 5, 2),       // errores de conteo
            bx("E1", 1, 5, 0),       // estado RUNNING
            bx("F1", 1, 5, 0),       // sin fila en BD
        ];
        let mut sampled = dbr(8, "COMPLETED", None, None, &["G1"]);
        sampled.sample_percent = Some(20);
        let db = vec![
            dbr(1, "COMPLETED", Some(3), Some(0), &["A1"]),
            dbr(2, "COMPLETED", Some(2), Some(20), &["B1"]),
            dbr(3, "COMPLETED", None, None, &["C1"]),
            dbr(4, "COMPLETED", None, None, &["C1"]),
            dbr(5, "COMPLETED", None, None, &["D1"]),
            dbr(6, "RUNNING", None, None, &["E1"]),
            dbr(7, "COMPLETED", None, None, &["Z9"]), // sin carpeta en disco
            sampled,
            dbr(9, "COMPLETED", None, None, &["A1", "B1"]), // varias cajas
            dbr(10, "COMPLETED", None, None, &[]),          // sin caja: se ignora
        ];
        let rows = build_review(&boxes, &db, &cfg);
        let get = |key: &str, id: Option<i32>| rows.iter().find(|r| r.box_key == key && r.result_id == id).unwrap();

        assert_eq!(get("A1", Some(1)).action, Action::Update);
        assert!(get("A1", Some(1)).selected);
        assert_eq!(get("A1", Some(1)).new_items, Some(30));
        assert_eq!(get("A1", Some(1)).delta_items(), Some(30));
        assert_eq!(get("B1", Some(2)).action, Action::NoChange);
        assert_eq!(get("C1", Some(3)).action, Action::Skipped);
        assert_eq!(get("C1", Some(4)).action, Action::Skipped);
        assert_eq!(get("D1", Some(5)).action, Action::Skipped);
        assert_eq!(get("E1", Some(6)).action, Action::Skipped);
        assert_eq!(get("F1", None).action, Action::NoDbRow);
        assert_eq!(get("Z9", Some(7)).action, Action::NoDisk);
        assert_eq!(get("G1", Some(8)).action, Action::NoDisk);
        assert_eq!(get("A1", Some(9)).action, Action::Skipped);
        assert!(rows.iter().all(|r| r.result_id != Some(10)));
        // las acciones ACTUALIZAR van primero
        assert_eq!(actions(&rows)[0], ("A1".to_string(), Action::Update));
    }

    #[test]
    fn filtro_empresa() {
        let mut cfg = Config::default();
        cfg.empresa_id = Some(2);
        let rows = build_review(&[bx("A1", 1, 1, 0)], &[dbr(1, "COMPLETED", None, None, &["A1"])], &cfg);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].action, Action::NoDbRow);
    }
}
