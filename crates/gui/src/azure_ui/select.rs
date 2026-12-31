//! «Qué subir»: cajas PYS con casillas, rango desde–hasta e interruptor de duplicadas.
//! Las casillas son un borrador: nada cambia en el agente hasta «Aplicar selección» y confirmar.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use desd_core::azure_plan::{plan, pys_folder, NasFile, Planimetria};
use desd_core::config::{agent_config_path, agent_sqlite_path, Config};
use desd_core::selection::{box_rows, pys_range, BoxRow, Selection};
use desd_core::store::Store;
use desd_core::upload::{check_duplicates, plan_options, UploadDb};
use eframe::egui;
use egui_extras::{Column, TableBuilder};

use super::{sql_client, Ask, AzureMsg};
use crate::app::{App, JobMsg};
use crate::tabs::{n, AMBER, RED};
use crate::widgets::toggle;

/// Foto de SQL de la empresa elegida.
pub struct Snapshot {
    pub empresa: i32,
    pub files: Vec<NasFile>,
    pub planimetria: Vec<Planimetria>,
}

#[derive(Default)]
pub struct SelectUi {
    data: Option<Snapshot>,
    loading: bool,
    error: String,
    rows: Vec<BoxRow>,
    /// Cuándo se armaron las filas y si las duplicadas estaban activadas.
    built: Option<(Instant, bool)>,
    pub draft: Selection,
    from: String,
    to: String,
    search: String,
    range_error: String,
    /// Última casilla pulsada, para marcar un tramo con Shift.
    last_click: Option<String>,
}

impl SelectUi {
    /// Descarta la foto de SQL y la selección en borrador (al cargar o al cambiar de empresa).
    pub fn reset(&mut self, draft: Selection) {
        *self = SelectUi { draft, ..Default::default() };
    }

    pub fn invalidate(&mut self) {
        self.built = None;
    }

    pub fn loaded(&mut self, result: Result<Snapshot, String>) {
        self.loading = false;
        self.built = None;
        match result {
            Ok(s) => self.data = Some(s),
            Err(e) => self.error = e,
        }
    }
}

fn size(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GB", bytes as f64 / f64::from(1 << 30))
    } else {
        format!("{} MB", n(bytes.div_ceil(1 << 20) as i64))
    }
}

fn matches(row: &BoxRow, search: &str) -> bool {
    search.is_empty()
        || row.pys.as_deref().is_some_and(|p| p.contains(search))
        || row.procs.iter().any(|p| p.to_lowercase().contains(search))
}

impl App {
    fn select_load(&mut self, empresa: i32) {
        self.azure.select.loading = true;
        self.azure.select.error.clear();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let r = (|| -> anyhow::Result<Snapshot> {
                let mut db = sql_client(&Config::load(&agent_config_path())?)?;
                Ok(Snapshot { empresa, files: db.nas_files()?, planimetria: db.planimetria(empresa)? })
            })();
            let _ = tx.send(JobMsg::Azure(AzureMsg::Boxes(empresa, r.map_err(|e| format!("{e:#}")))));
        });
    }

    /// Rearma las filas cuando hay datos nuevos, cambia el interruptor o pasan unos segundos (avance).
    fn select_rows(&mut self) {
        let dup = self.azure.form.upload_duplicates;
        let sel = &mut self.azure.select;
        let Some(data) = &sel.data else { return };
        if sel.built.is_some_and(|(t, d)| d == dup && t.elapsed() < Duration::from_secs(15)) {
            return;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let mut planned = plan(&data.files, &data.planimetria, &plan_options(&self.azure.form, now));
        let db = agent_sqlite_path();
        let store = db.exists().then(|| Store::open(&db).ok()).flatten();
        // Las duplicadas que solo conoce el escaneo local, igual que las ve el agente.
        check_duplicates(&mut planned, &store.as_ref().and_then(|s| s.duplicate_copies().ok()).unwrap_or_default(), dup);
        let states = store.and_then(|s| s.blob_states().ok()).unwrap_or_default();
        sel.rows = box_rows(&planned, &states, &self.azure.form.container, dup);
        sel.draft.pin(&self.azure.form.selection, sel.rows.iter().filter_map(|r| r.pys.as_deref()));
        sel.built = Some((Instant::now(), dup));
    }

    pub(super) fn ui_select(&mut self, ui: &mut egui::Ui) {
        let Some(empresa) = self.azure.form.empresa_id else {
            ui.label("Elige la empresa en «Conexión y destino» (pulsa «Guardar y probar conexión» para cargar la lista).");
            return;
        };

        let dup = self.azure.form.upload_duplicates;
        ui.horizontal_wrapped(|ui| {
            if toggle(ui, dup).clicked() {
                if dup {
                    // Apagar es inmediato; encender pasa por el simulacro.
                    self.azure.form.upload_duplicates = false;
                    if self.azure_save() {
                        self.toast = Some((true, "Las cajas duplicadas ya no se suben.".into()));
                    }
                } else {
                    let mut cfg = self.azure.form.clone();
                    cfg.upload_duplicates = true;
                    self.azure_dry_run(Ask::Apply, cfg);
                }
            }
            ui.strong("Subir cajas duplicadas");
            ui.weak(if dup { "Sube la copia con más PDF." } else { "Apagado: ninguna caja duplicada se sube." });
        });

        let sel = &self.azure.select;
        if !sel.loading && sel.error.is_empty() && sel.data.as_ref().is_none_or(|d| d.empresa != empresa) {
            self.select_load(empresa);
        }
        self.select_rows();

        let mut reload = false;
        let sel = &mut self.azure.select;
        if sel.loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Leyendo las cajas de SQL…");
            });
        }
        if !sel.error.is_empty() {
            ui.colored_label(RED, format!("No se pudieron leer las cajas: {}", sel.error));
        }

        // Sin las cajas delante no se cambia nada de la selección.
        let has_data = sel.data.is_some();
        let mut range = None;
        ui.horizontal(|ui| {
            ui.add_enabled_ui(has_data, |ui| {
                ui.horizontal(|ui| {
            ui.label("Caja PYS desde");
            let a = ui.add(egui::TextEdit::singleline(&mut sel.from).desired_width(80.0).hint_text("000121"));
            ui.label("hasta");
            let b = ui.add(egui::TextEdit::singleline(&mut sel.to).desired_width(80.0).hint_text("000125"));
            if a.changed() || b.changed() {
                sel.range_error.clear();
            }
            if ui.button("Marcar rango").clicked() {
                range = Some(true);
            }
            if ui.button("Quitar rango").clicked() {
                range = Some(false);
            }
                });
            });
        });
        if let Some(on) = range {
            match pys_range(&sel.from, &sel.to) {
                Some(r) => {
                    let inside = |p: &str| pys_folder(p).and_then(|p| p.parse::<u64>().ok()).is_some_and(|v| r.contains(&v));
                    for pys in sel.rows.iter().filter_map(|row| row.pys.as_deref()).filter(|p| inside(p)) {
                        sel.draft.set(pys, on);
                    }
                    sel.range_error.clear();
                }
                None => sel.range_error = "Escribe dos números de caja PYS, por ejemplo 000121 y 000125.".into(),
            }
        }
        if !sel.range_error.is_empty() {
            ui.colored_label(RED, &sel.range_error);
        }

        let mut all = None;
        ui.horizontal(|ui| {
            ui.label("Buscar");
            ui.add(egui::TextEdit::singleline(&mut sel.search).desired_width(180.0).hint_text("caja PYS o Proc"));
            if ui.add_enabled(has_data, egui::Button::new("Marcar todas")).clicked() {
                all = Some(true);
            }
            if ui.add_enabled(has_data, egui::Button::new("Ninguna")).clicked() {
                all = Some(false);
            }
            reload = ui.button("Recargar").clicked();
        });
        let search = sel.search.trim().to_lowercase();
        let visible: Vec<usize> = (0..sel.rows.len()).filter(|&i| matches(&sel.rows[i], &search)).collect();
        if let Some(on) = all {
            for pys in visible.iter().filter_map(|&i| sel.rows[i].pys.as_deref()) {
                sel.draft.set(pys, on);
            }
        }

        ui.add_enabled(has_data, egui::Checkbox::new(&mut sel.draft.new_boxes, "Subir también las cajas nuevas que aparezcan"));

        let marked: Vec<&BoxRow> = sel.rows.iter().filter(|r| r.pys.as_deref().is_some_and(|p| sel.draft.includes(p))).collect();
        let (boxes, files, bytes) = (marked.len(), marked.iter().map(|r| r.files).sum::<usize>(), marked.iter().map(|r| r.bytes).sum::<u64>());
        let saved = &self.azure.form.selection;
        let dirty = sel.data.is_some()
            && (sel.draft.new_boxes != saved.new_boxes || sel.rows.iter().filter_map(|r| r.pys.as_deref()).any(|p| sel.draft.includes(p) != saved.includes(p)));
        let ready = sel.data.is_some() && self.azure.working.is_none();
        let mut apply = false;
        ui.horizontal(|ui| {
            ui.strong(format!("Marcadas: {} cajas PYS · {} PDF · {}", n(boxes as i64), n(files as i64), size(bytes)));
            apply = ui.add_enabled(ready, egui::Button::new("Aplicar selección")).clicked();
            if dirty {
                ui.colored_label(AMBER, "Sin aplicar");
            }
        });

        let mut click = None;
        let (rows, draft) = (&sel.rows, &sel.draft);
        TableBuilder::new(ui)
            .id_salt("azure_boxes")
            .striped(true)
            .resizable(true)
            .min_scrolled_height(160.0)
            .column(Column::exact(28.0))
            .column(Column::auto().at_least(80.0))
            .column(Column::initial(130.0).at_least(70.0).clip(true))
            .column(Column::auto().at_least(50.0))
            .column(Column::auto().at_least(70.0))
            .column(Column::remainder().clip(true))
            .header(20.0, |mut h| {
                for t in ["", "Caja PYS ▲", "Proc", "PDFs", "Tamaño", "Estado"] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(22.0, visible.len(), |mut row| {
                    let i = visible[row.index()];
                    let r = &rows[i];
                    row.col(|ui| match &r.pys {
                        Some(pys) => {
                            let mut on = draft.includes(pys);
                            if ui.checkbox(&mut on, "").changed() {
                                click = Some((i, on));
                            }
                        }
                        None => {
                            ui.add_enabled(false, egui::Checkbox::without_text(&mut false));
                        }
                    });
                    row.col(|ui| {
                        ui.label(r.pys.as_deref().unwrap_or("—"));
                    });
                    row.col(|ui| {
                        let procs = r.procs.join(", ");
                        ui.label(&procs).on_hover_text(&procs);
                    });
                    row.col(|ui| {
                        ui.label(n(r.files as i64));
                    });
                    row.col(|ui| {
                        ui.label(size(r.bytes));
                    });
                    row.col(|ui| {
                        ui.label(&r.note).on_hover_text(&r.note);
                    });
                });
            });

        if let Some((i, on)) = click {
            let shift = ui.input(|inp| inp.modifiers.shift);
            let anchor = sel.last_click.as_ref().filter(|_| shift);
            let from = anchor.and_then(|a| sel.rows.iter().position(|r| r.pys.as_ref() == Some(a))).unwrap_or(i);
            for &j in visible.iter().filter(|&&j| j >= from.min(i) && j <= from.max(i)) {
                if let Some(pys) = &sel.rows[j].pys {
                    sel.draft.set(pys, on);
                }
            }
            sel.last_click = sel.rows[i].pys.clone();
        }
        if reload {
            self.select_load(empresa);
        }
        if apply {
            let cfg = self.azure.form.clone();
            self.azure_dry_run(Ask::Apply, cfg);
        }
    }
}
