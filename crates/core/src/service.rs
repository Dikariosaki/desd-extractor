//! Flujo revisar → aplicar → revertir, independiente de la interfaz (la usan la GUI y el CLI).

use anyhow::{anyhow, bail, Result};

use crate::config::Config;
use crate::review::{build_review, Action, ReviewRow};
use crate::sqlserver::{Db, UpdateReq, UpdateStatus};
use crate::store::{ApplicationRow, Store};

#[derive(Debug, Clone)]
pub struct ApplyReport {
    pub application_id: i64,
    pub applied: usize,
    pub skipped: usize,
    pub rows: Vec<ApplicationRow>,
}

/// Etapa 1 — Revisar (solo lectura en la BD): guarda los valores ANTES y calcula los DESPUÉS.
pub fn review(store: &mut Store, db: &mut dyn Db, cfg: &Config) -> Result<(i64, Vec<ReviewRow>)> {
    let run = store.last_completed_run()?.ok_or_else(|| anyhow!("no hay un escaneo completo: ejecuta primero el escaneo"))?;
    let boxes = store.list_boxes()?;
    let db_rows = db.fetch_rows(cfg.empresa_id)?;
    let rows = build_review(&boxes, &db_rows, cfg);
    let id = store.save_review(Some(run.id), &rows)?;
    Ok((id, rows))
}

/// Etapa 2 — Aplicar solo las filas seleccionadas de la revisión, verificando antes que la BD no cambió.
pub fn apply(
    store: &mut Store,
    db: &mut dyn Db,
    review_id: Option<i64>,
    rows: &[ReviewRow],
    db_user: &str,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<ApplyReport> {
    if !db.can_update()? {
        bail!("el usuario de BD no tiene permiso UPDATE sobre result_status (se requiere el admin)");
    }
    let candidates: Vec<&ReviewRow> = rows.iter().filter(|r| r.selected && r.action == Action::Update && r.result_id.is_some() && r.empresa_id.is_some()).collect();
    let ids: Vec<(i32, i32)> = candidates.iter().map(|r| (r.result_id.unwrap(), r.empresa_id.unwrap())).collect();
    let current = db.fetch_current(&ids)?;

    let mut out: Vec<ApplicationRow> = Vec::new();
    let mut reqs: Vec<UpdateReq> = Vec::new();
    let mut req_rows: Vec<&ReviewRow> = Vec::new();
    for r in candidates {
        let key = (r.result_id.unwrap(), r.empresa_id.unwrap());
        let base = ApplicationRow {
            result_id: key.0,
            empresa_id: key.1,
            box_key: r.box_key.clone(),
            before_files: r.before_files,
            before_items: r.before_items,
            new_files: r.new_files,
            new_items: r.new_items,
            after_files: None,
            after_items: None,
            outcome: String::new(),
            detail: String::new(),
        };
        match current.get(&key) {
            None => out.push(ApplicationRow { outcome: "OMITIDA".into(), detail: "la fila ya no existe en la BD".into(), ..base }),
            Some(&(cf, ci)) if (cf, ci) != (r.before_files, r.before_items) => out.push(ApplicationRow {
                after_files: cf,
                after_items: ci,
                outcome: "OMITIDA".into(),
                detail: format!("cambió en la BD desde la revisión (ahora {}/{})", fmt(cf), fmt(ci)),
                ..base
            }),
            Some(_) => {
                reqs.push(UpdateReq {
                    result_id: key.0,
                    empresa_id: key.1,
                    guard_files: r.before_files,
                    guard_items: r.before_items,
                    set_files: r.new_files,
                    set_items: r.new_items,
                });
                req_rows.push(r);
            }
        }
    }

    let outcomes = db.apply(&reqs, progress)?;
    for (o, r) in outcomes.iter().zip(req_rows) {
        let (outcome, detail) = match &o.status {
            UpdateStatus::Applied => ("APLICADA", String::new()),
            UpdateStatus::Conflict => ("CONFLICTO", "el valor cambió justo antes de escribir; no se modificó".to_string()),
            UpdateStatus::Error(e) => ("ERROR", e.clone()),
        };
        out.push(ApplicationRow {
            result_id: o.result_id,
            empresa_id: o.empresa_id,
            box_key: r.box_key.clone(),
            before_files: r.before_files,
            before_items: r.before_items,
            new_files: r.new_files,
            new_items: r.new_items,
            after_files: o.after_files,
            after_items: o.after_items,
            outcome: outcome.into(),
            detail,
        });
    }
    let application_id = store.save_application(review_id, db_user, "APLICAR", None, "", &out)?;
    Ok(report(application_id, out))
}

/// Revierte una aplicación: restaura los valores ANTES solo donde la BD sigue con lo que escribimos.
pub fn revert(store: &mut Store, db: &mut dyn Db, application_id: i64, db_user: &str, progress: &mut dyn FnMut(usize, usize)) -> Result<ApplyReport> {
    if store.is_reverted(application_id)? {
        bail!("esta aplicación ya fue revertida");
    }
    if !db.can_update()? {
        bail!("el usuario de BD no tiene permiso UPDATE sobre result_status (se requiere el admin)");
    }
    let applied: Vec<ApplicationRow> = store.load_application_rows(application_id)?.into_iter().filter(|r| r.outcome == "APLICADA").collect();
    if applied.is_empty() {
        bail!("la aplicación no tiene filas aplicadas que revertir");
    }
    let reqs: Vec<UpdateReq> = applied
        .iter()
        .map(|r| UpdateReq {
            result_id: r.result_id,
            empresa_id: r.empresa_id,
            guard_files: r.after_files,
            guard_items: r.after_items,
            set_files: r.before_files,
            set_items: r.before_items,
        })
        .collect();
    let outcomes = db.apply(&reqs, progress)?;
    let mut out = Vec::new();
    for (o, r) in outcomes.iter().zip(&applied) {
        let (outcome, detail) = match &o.status {
            UpdateStatus::Applied => ("APLICADA", String::new()),
            UpdateStatus::Conflict => ("CONFLICTO", "la BD ya no tenía el valor aplicado (cambió después); no se tocó".to_string()),
            UpdateStatus::Error(e) => ("ERROR", e.clone()),
        };
        out.push(ApplicationRow {
            result_id: r.result_id,
            empresa_id: r.empresa_id,
            box_key: r.box_key.clone(),
            before_files: r.after_files,
            before_items: r.after_items,
            new_files: r.before_files,
            new_items: r.before_items,
            after_files: o.after_files,
            after_items: o.after_items,
            outcome: outcome.into(),
            detail,
        });
    }
    let id = store.save_application(None, db_user, "REVERTIR", Some(application_id), "", &out)?;
    Ok(report(id, out))
}

fn report(application_id: i64, rows: Vec<ApplicationRow>) -> ApplyReport {
    let applied = rows.iter().filter(|r| r.outcome == "APLICADA").count();
    ApplyReport { application_id, applied, skipped: rows.len() - applied, rows }
}

pub fn fmt(v: Option<i32>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "NULL".into())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::review::DbRow;
    use crate::sqlserver::{UpdateOutcome, Values};
    use crate::store::{FileResult, LocationRow};

    /// BD en memoria con la misma semántica de guarda que el UPDATE real.
    struct FakeDb {
        admin: bool,
        rows: HashMap<(i32, i32), (String, Values, Option<i32>, Vec<String>)>,
        /// Simula un cambio concurrente justo antes de escribir este result_id.
        sabotage: Option<i32>,
    }

    impl FakeDb {
        fn new(admin: bool) -> Self {
            Self { admin, rows: HashMap::new(), sabotage: None }
        }
        fn add(&mut self, id: i32, status: &str, vals: Values, boxes: &[&str]) {
            self.rows.insert((id, 1), (status.into(), vals, None, boxes.iter().map(|s| s.to_string()).collect()));
        }
        fn vals(&self, id: i32) -> Values {
            self.rows[&(id, 1)].1
        }
    }

    impl Db for FakeDb {
        fn can_update(&mut self) -> Result<bool> {
            Ok(self.admin)
        }
        fn fetch_rows(&mut self, _e: Option<i32>) -> Result<Vec<DbRow>> {
            Ok(self
                .rows
                .iter()
                .map(|(&(rid, eid), (st, v, sp, bx))| DbRow {
                    result_id: rid,
                    empresa_id: eid,
                    status: st.clone(),
                    total_files: v.0,
                    total_items: v.1,
                    sample_percent: *sp,
                    models: Some("m1".into()),
                    box_keys: bx.clone(),
                    ..Default::default()
                })
                .collect())
        }
        fn fetch_current(&mut self, ids: &[(i32, i32)]) -> Result<HashMap<(i32, i32), Values>> {
            Ok(ids.iter().filter_map(|k| self.rows.get(k).map(|r| (*k, r.1))).collect())
        }
        fn apply(&mut self, reqs: &[UpdateReq], on_progress: &mut dyn FnMut(usize, usize)) -> Result<Vec<UpdateOutcome>> {
            let mut out = Vec::new();
            for r in reqs {
                if self.sabotage == Some(r.result_id) {
                    self.rows.get_mut(&(r.result_id, r.empresa_id)).unwrap().1 = (Some(999), Some(999));
                }
                let row = self.rows.get_mut(&(r.result_id, r.empresa_id)).unwrap();
                if row.1 == (r.guard_files, r.guard_items) {
                    row.1 = (r.set_files, r.set_items);
                }
                let ok = row.1 == (r.set_files, r.set_items);
                out.push(UpdateOutcome {
                    result_id: r.result_id,
                    empresa_id: r.empresa_id,
                    after_files: row.1 .0,
                    after_items: row.1 .1,
                    status: if ok { UpdateStatus::Applied } else { UpdateStatus::Conflict },
                });
            }
            on_progress(out.len(), reqs.len());
            Ok(out)
        }
    }

    fn store_with_boxes() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(&d.path().join("t.db")).unwrap();
        let run = s.begin_run().unwrap();
        let mut locs = vec![];
        let mut files = vec![];
        for (key, pages) in [("A1", vec![3, 4]), ("B1", vec![10]), ("C1", vec![1])] {
            let p = format!("/x/{key}");
            locs.push(LocationRow { path: p.clone(), box_key: key.into(), box_name: key.into(), user: "u".into(), ..Default::default() });
            for (i, n) in pages.iter().enumerate() {
                files.push(FileResult { path: format!("{p}/{i}.pdf"), loc_path: p.clone(), size: 1, mtime: 1, pages: Some(*n), method: Some("tail".into()), error: None });
            }
        }
        s.write_locations(run, &locs).unwrap();
        s.write_files(run, &files).unwrap();
        s.finish_run(run, true).unwrap();
        (d, s)
    }

    #[test]
    fn flujo_completo_revisar_aplicar_revertir() {
        let (_d, mut store) = store_with_boxes();
        let mut db = FakeDb::new(true);
        db.add(1, "COMPLETED", (None, None), &["A1"]);
        db.add(2, "COMPLETED", (Some(1), Some(10)), &["B1"]); // ya coincide
        db.add(3, "RUNNING", (None, None), &["C1"]); // omitida
        let cfg = Config::default();

        let (rid, rows) = review(&mut store, &mut db, &cfg).unwrap();
        let upd: Vec<_> = rows.iter().filter(|r| r.action == Action::Update).collect();
        assert_eq!(upd.len(), 1);
        assert_eq!((upd[0].new_files, upd[0].new_items), (Some(2), Some(7)));
        // la revisión no escribe
        assert_eq!(db.vals(1), (None, None));

        let rep = apply(&mut store, &mut db, Some(rid), &rows, "sa", &mut |_, _| {}).unwrap();
        assert_eq!((rep.applied, rep.skipped), (1, 0));
        assert_eq!(db.vals(1), (Some(2), Some(7)));
        assert_eq!(db.vals(3), (None, None));
        assert_eq!(rep.rows[0].after_items, Some(7)); // DESPUÉS leído de la BD

        let back = revert(&mut store, &mut db, rep.application_id, "sa", &mut |_, _| {}).unwrap();
        assert_eq!(back.applied, 1);
        assert_eq!(db.vals(1), (None, None));
        assert!(revert(&mut store, &mut db, rep.application_id, "sa", &mut |_, _| {}).is_err());
    }

    #[test]
    fn no_pisa_cambios_concurrentes() {
        let (_d, mut store) = store_with_boxes();
        let mut db = FakeDb::new(true);
        db.add(1, "COMPLETED", (None, None), &["A1"]);
        db.add(2, "COMPLETED", (None, None), &["B1"]);
        let (rid, rows) = review(&mut store, &mut db, &Config::default()).unwrap();

        // 1) cambió entre la revisión y el aplicar → se omite sin escribir
        db.rows.get_mut(&(1, 1)).unwrap().1 = (Some(5), Some(5));
        // 2) cambia justo antes de escribir → conflicto por la guarda
        db.sabotage = Some(2);
        let rep = apply(&mut store, &mut db, Some(rid), &rows, "sa", &mut |_, _| {}).unwrap();
        assert_eq!(rep.applied, 0);
        let by = |id: i32| rep.rows.iter().find(|r| r.result_id == id).unwrap();
        assert_eq!(by(1).outcome, "OMITIDA");
        assert_eq!(by(2).outcome, "CONFLICTO");
        assert_eq!(db.vals(1), (Some(5), Some(5)));
        assert_eq!(db.vals(2), (Some(999), Some(999)));
    }

    /// Flujo completo contra SQL Server real (DESD_TEST_SQL_* + DESD_TEST_SQLITE = base con un escaneo completo).
    /// Espera los datos sembrados: N2000 (vacío), N2001 (igual), N2002 (RUNNING), N2003 (2 results),
    /// N2004 (muestreo), N2005 (10/100), CAJA N2006, y N9999 sin carpeta en disco.
    #[test]
    #[ignore]
    fn integracion_flujo_real() {
        use crate::config::SqlConfig;
        use crate::sqlserver::{Credentials, SqlClient};
        let d = tempfile::tempdir().unwrap();
        let dbp = d.path().join("copy.db");
        std::fs::copy(std::env::var("DESD_TEST_SQLITE").unwrap(), &dbp).unwrap();
        let mut store = Store::open(&dbp).unwrap();
        let mut cfg = Config::default();
        // la BD sembrada no tiene `models` ni páginas en result_file
        cfg.items_mode = crate::config::ItemsMode::Pages;
        cfg.verify_pages = false;
        let sql = SqlConfig {
            host: std::env::var("DESD_TEST_SQL_HOST").unwrap(),
            port: std::env::var("DESD_TEST_SQL_PORT").unwrap().parse().unwrap(),
            database: std::env::var("DESD_TEST_SQL_DB").unwrap(),
            user: String::new(),
            encrypt: false,
            trust_cert: true,
        };
        let creds = Credentials { user: std::env::var("DESD_TEST_SQL_USER").unwrap(), password: std::env::var("DESD_TEST_SQL_PASSWORD").unwrap() };
        let mut db = SqlClient::connect(&sql, &creds).unwrap();
        let ids: Vec<(i32, i32)> = db.fetch_rows(None).unwrap().iter().map(|r| (r.result_id, r.empresa_id)).collect();
        let original = db.fetch_current(&ids).unwrap();

        let (rid, rows) = review(&mut store, &mut db, &cfg).unwrap();
        let act = |key: &str| -> Vec<Action> { rows.iter().filter(|r| r.box_key == key).map(|r| r.action).collect() };
        assert_eq!(act("N2000"), vec![Action::Update]);
        assert_eq!(act("N2001"), vec![Action::NoChange]);
        assert_eq!(act("N2002"), vec![Action::Skipped]);
        assert_eq!(act("N2003"), vec![Action::Skipped, Action::Skipped]);
        assert_eq!(act("N2004"), vec![Action::Skipped]);
        assert_eq!(act("N2005"), vec![Action::Update]);
        assert_eq!(act("N2006"), vec![Action::Update]); // «CAJA N2006» normalizada
        assert_eq!(act("N9999"), vec![Action::NoDisk]);
        assert_eq!(act("N2010"), vec![Action::NoDbRow]);
        // revisar no escribió nada
        assert_eq!(db.fetch_current(&ids).unwrap(), original);

        let rep = apply(&mut store, &mut db, Some(rid), &rows, "sa", &mut |_, _| {}).unwrap();
        assert_eq!((rep.applied, rep.skipped), (3, 0), "{:?}", rep.rows);
        let after = db.fetch_current(&ids).unwrap();
        for r in rows.iter().filter(|r| r.action == Action::Update) {
            let k = (r.result_id.unwrap(), r.empresa_id.unwrap());
            assert_eq!(after[&k], (r.new_files, r.new_items), "caja {}", r.box_key);
        }
        // las demás filas quedaron intactas
        for r in rows.iter().filter(|r| r.action != Action::Update && r.result_id.is_some()) {
            let k = (r.result_id.unwrap(), r.empresa_id.unwrap());
            assert_eq!(after[&k], original[&k], "caja {}", r.box_key);
        }

        let back = revert(&mut store, &mut db, rep.application_id, "sa", &mut |_, _| {}).unwrap();
        assert_eq!(back.applied, 3);
        assert_eq!(db.fetch_current(&ids).unwrap(), original);
    }

    #[test]
    fn solo_aplica_filas_seleccionadas_y_exige_admin() {
        let (_d, mut store) = store_with_boxes();
        let mut db = FakeDb::new(true);
        db.add(1, "COMPLETED", (None, None), &["A1"]);
        db.add(2, "COMPLETED", (None, None), &["B1"]);
        let (rid, mut rows) = review(&mut store, &mut db, &Config::default()).unwrap();
        for r in rows.iter_mut().filter(|r| r.box_key == "B1") {
            r.selected = false;
        }
        let rep = apply(&mut store, &mut db, Some(rid), &rows, "sa", &mut |_, _| {}).unwrap();
        assert_eq!(rep.applied, 1);
        assert_eq!(db.vals(2), (None, None));

        let mut no_admin = FakeDb::new(false);
        no_admin.add(1, "COMPLETED", (None, None), &["A1"]);
        assert!(apply(&mut store, &mut no_admin, Some(rid), &rows, "x", &mut |_, _| {}).is_err());
    }
}
