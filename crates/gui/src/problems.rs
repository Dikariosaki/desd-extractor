//! Pestaña Problemas: cajas duplicadas (todas sus rutas), carpetas mal nombradas y el resto de anomalías.
//! Solo lectura: nunca se renombra ni se mueve nada en el NAS.

use desd_core::anomaly::AnomalyKind;
use desd_core::anomaly_store::AnomalyRow;
use desd_core::export;
use desd_core::upload_store::DuplicateCopy;
use eframe::egui;
use egui_extras::{Column, TableBuilder};

use crate::app::{App, ProblemView};
use crate::tabs::{n, open_folder, stamp, AMBER, GRAY, GREEN};

fn date(secs: i64) -> String {
    match chrono::DateTime::from_timestamp(secs, 0) {
        Some(d) if secs > 0 => d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string(),
        _ => "—".into(),
    }
}

fn path_buttons(ui: &mut egui::Ui, path: &str, copied: &mut bool) {
    if ui.small_button("Abrir").on_hover_text("Abrir la carpeta en el Explorador").clicked() {
        open_folder(std::path::Path::new(path));
    }
    if ui.small_button("Copiar").on_hover_text("Copiar la ruta completa").clicked() {
        ui.ctx().copy_text(path.to_string());
        *copied = true;
    }
}

/// Carpeta correcta propuesta: la sugerencia en el mismo sitio que la mal nombrada.
fn suggested_path(r: &AnomalyRow) -> String {
    if r.suggestion.is_empty() {
        return String::new();
    }
    match r.path.rfind(['\\', '/']) {
        Some(i) => format!("{}{}", &r.path[..=i], r.suggestion),
        None => r.suggestion.clone(),
    }
}

impl App {
    pub fn ui_problems(&mut self, ui: &mut egui::Ui) {
        let misnamed_codes = [AnomalyKind::CajaNombreMal.code(), AnomalyKind::NombrePgnddhhMal.code()];
        let misnamed: Vec<AnomalyRow> = self.anoms.iter().filter(|r| r.active() && misnamed_codes.contains(&r.kind.as_str())).cloned().collect();
        let mut keys: Vec<&str> = self.duplicates.iter().map(|c| c.box_key.as_str()).collect();
        keys.dedup();
        let (boxes, names) = (keys.len(), misnamed.len());

        ui.horizontal(|ui| {
            ui.heading("Problemas");
            let prev = self.anom_agent;
            ui.selectable_value(&mut self.anom_agent, true, "Según el agente");
            ui.selectable_value(&mut self.anom_agent, false, "Según el último escaneo de la app");
            if prev != self.anom_agent || ui.button("Recargar").clicked() {
                self.anoms_dirty = true;
            }
        });
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.problem_view, ProblemView::Duplicates, format!("Cajas duplicadas ({})", n(boxes as i64)));
            ui.selectable_value(&mut self.problem_view, ProblemView::Misnamed, format!("Mal nombradas ({})", n(names as i64)));
            ui.selectable_value(&mut self.problem_view, ProblemView::Others, "Todas las anomalías");
        });
        ui.separator();
        match self.problem_view {
            ProblemView::Duplicates => self.ui_duplicates(ui),
            ProblemView::Misnamed => self.ui_misnamed(ui, misnamed),
            ProblemView::Others => self.ui_anomalies(ui),
        }
    }

    fn search(&mut self, ui: &mut egui::Ui) -> String {
        ui.label("Buscar:");
        ui.add(egui::TextEdit::singleline(&mut self.problem_text).desired_width(220.0).hint_text("caja, ruta o usuario"));
        self.problem_text.trim().to_lowercase()
    }

    fn export_anomalies(&mut self, rows: &[AnomalyRow], name: &str) {
        let p = self.exports_dir().join(format!("{name}_{}.csv", stamp()));
        self.toast = Some(match export::anomalies_csv(rows, &p) {
            Ok(()) => (true, format!("Exportado: {} ({} filas)", p.display(), rows.len())),
            Err(e) => (false, format!("{e:#}")),
        });
        open_folder(&self.exports_dir());
    }

    fn ui_duplicates(&mut self, ui: &mut egui::Ui) {
        let dup = self.overview(ui).azure.is_some_and(|a| a.upload_duplicates);
        ui.weak(if dup {
            "La misma caja en más de una carpeta. A Azure sube la copia con más PDF (marcada «se sube»), si su caja PYS está marcada; si empatan en PDF y fecha con contenidos distintos, ninguna."
        } else {
            "La misma caja en más de una carpeta. No se suben a Azure: «Subir cajas duplicadas» está apagado (pestaña Azure). «elegida» es la copia que subiría al encenderlo."
        });
        let mut export = false;
        let mut f = String::new();
        ui.horizontal(|ui| {
            f = self.search(ui);
            export = ui.button("Exportar CSV").clicked();
        });
        let hit = |c: &DuplicateCopy| f.is_empty() || [&c.box_key, &c.path, &c.user].iter().any(|s| s.to_lowercase().contains(&f));
        // Si una ruta coincide, se muestran todas las de esa caja.
        let keys: std::collections::HashSet<&str> = self.duplicates.iter().filter(|c| hit(c)).map(|c| c.box_key.as_str()).collect();
        let rows: Vec<DuplicateCopy> = self.duplicates.iter().filter(|c| keys.contains(c.box_key.as_str())).cloned().collect();
        if export {
            let wanted: std::collections::HashSet<&str> = rows.iter().map(|c| c.path.as_str()).collect();
            let csv: Vec<AnomalyRow> =
                self.anoms.iter().filter(|r| r.active() && r.kind == AnomalyKind::CajaDuplicada.code() && wanted.contains(r.path.as_str())).cloned().collect();
            self.export_anomalies(&csv, "cajas_duplicadas");
        }
        if rows.is_empty() {
            ui.add_space(12.0);
            ui.label("No hay cajas duplicadas.");
            return;
        }
        let tied: std::collections::HashSet<&str> = rows.iter().map(|c| c.box_key.as_str()).filter(|k| !rows.iter().any(|c| c.box_key == *k && c.chosen)).collect();
        let mut copied = false;
        TableBuilder::new(ui)
            .id_salt("duplicates")
            .striped(true)
            .resizable(true)
            .column(Column::auto().at_least(80.0))
            .column(Column::auto().at_least(75.0))
            .column(Column::auto().at_least(110.0))
            .column(Column::auto().at_least(50.0))
            .column(Column::auto().at_least(120.0))
            .column(Column::auto().at_least(90.0))
            .column(Column::remainder().clip(true))
            .header(20.0, |mut h| {
                for t in ["Caja", "Azure", "", "PDFs", "Último PDF", "Usuario", "Ruta"] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(22.0, rows.len(), |mut row| {
                    let i = row.index();
                    let c = &rows[i];
                    row.col(|ui| {
                        if i == 0 || rows[i - 1].box_key != c.box_key {
                            ui.strong(&c.box_key);
                        }
                    });
                    row.col(|ui| {
                        if c.chosen {
                            ui.colored_label(if dup { GREEN } else { GRAY }, if dup { "se sube" } else { "elegida" });
                        } else if tied.contains(c.box_key.as_str()) {
                            ui.colored_label(AMBER, "empate");
                        } else {
                            ui.colored_label(GRAY, "no");
                        }
                    });
                    row.col(|ui| path_buttons(ui, &c.path, &mut copied));
                    row.col(|ui| {
                        ui.label(n(c.files as i64));
                    });
                    row.col(|ui| {
                        ui.label(date(c.newest));
                    });
                    row.col(|ui| {
                        ui.label(&c.user);
                    });
                    row.col(|ui| {
                        ui.label(&c.path).on_hover_text(&c.path);
                    });
                });
            });
        if copied {
            self.toast = Some((true, "Ruta copiada".into()));
        }
    }

    fn ui_misnamed(&mut self, ui: &mut egui::Ui, all: Vec<AnomalyRow>) {
        ui.weak("Carpetas que parecen una caja (o PGNDDHH) pero están mal escritas: sus PDFs no se cuentan ni se suben hasta corregir el nombre.");
        let mut export = false;
        let mut f = String::new();
        ui.horizontal(|ui| {
            f = self.search(ui);
            export = ui.button("Exportar CSV").clicked();
        });
        let rows: Vec<AnomalyRow> =
            all.into_iter().filter(|r| f.is_empty() || [&r.path, &r.user_folder, &r.suggestion].iter().any(|s| s.to_lowercase().contains(&f))).collect();
        if export {
            self.export_anomalies(&rows, "carpetas_mal_nombradas");
        }
        if rows.is_empty() {
            ui.add_space(12.0);
            ui.label("No hay carpetas mal nombradas.");
            return;
        }
        let mut copied = false;
        TableBuilder::new(ui)
            .id_salt("misnamed")
            .striped(true)
            .resizable(true)
            .column(Column::auto().at_least(110.0))
            .column(Column::auto().at_least(50.0))
            .column(Column::auto().at_least(90.0))
            .column(Column::initial(520.0).at_least(200.0).clip(true))
            .column(Column::remainder().clip(true))
            .header(20.0, |mut h| {
                for t in ["", "PDFs", "Usuario", "Ruta actual", "Debería llamarse"] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(22.0, rows.len(), |mut row| {
                    let r = &rows[row.index()];
                    row.col(|ui| path_buttons(ui, &r.path, &mut copied));
                    row.col(|ui| {
                        ui.label(n(r.item_count as i64));
                    });
                    row.col(|ui| {
                        ui.label(&r.user_folder);
                    });
                    row.col(|ui| {
                        ui.label(&r.path).on_hover_text(&r.path);
                    });
                    row.col(|ui| {
                        let s = suggested_path(r);
                        if s.is_empty() {
                            ui.weak("sin sugerencia");
                        } else {
                            ui.colored_label(GREEN, &r.suggestion).on_hover_text(s);
                        }
                    });
                });
            });
        if copied {
            self.toast = Some((true, "Ruta copiada".into()));
        }
    }
}
