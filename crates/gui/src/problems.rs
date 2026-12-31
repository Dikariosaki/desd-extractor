//! Pestaña Problemas: cajas duplicadas (todas sus rutas), carpetas mal nombradas y el resto de anomalías.
//! Solo lectura: nunca se renombra ni se mueve nada en el NAS.

use desd_core::anomaly::AnomalyKind;
use desd_core::anomaly_store::AnomalyRow;
use desd_core::export;
use desd_core::upload_store::DuplicateCopy;
use eframe::egui::{self, RichText};
use egui_extras::{Column, TableBuilder, TableRow};

use crate::app::{App, ProblemView};
use crate::tabs::{n, open_folder, stamp};
use crate::theme::{self, pal, Tone};

fn when(secs: i64) -> Option<chrono::DateTime<chrono::Local>> {
    chrono::DateTime::from_timestamp(secs, 0).filter(|_| secs > 0).map(|d| d.with_timezone(&chrono::Local))
}

/// «21 sep 2026»; la hora va en la ayuda al pasar el ratón.
fn day(secs: i64) -> String {
    use chrono::Datelike;
    const MONTHS: [&str; 12] = ["ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic"];
    when(secs).map_or_else(|| "—".into(), |d| format!("{} {} {}", d.day(), MONTHS[d.month0() as usize], d.year()))
}

fn path_buttons(ui: &mut egui::Ui, path: &str, copied: &mut bool) {
    ui.spacing_mut().interact_size.y = 22.0;
    ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
    if ui.button("Abrir").on_hover_text("Abrir la carpeta en el Explorador").clicked() {
        open_folder(std::path::Path::new(path));
    }
    if ui.button("Copiar").on_hover_text("Copiar la ruta completa").clicked() {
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

/// (carpeta que la contiene, nombre de la carpeta)
fn split_name(path: &str) -> (&str, &str) {
    path.rfind(['\\', '/']).map_or(("", path), |i| (&path[..i], &path[i + 1..]))
}

/// Celda con sombreado por grupo y línea donde empieza el grupo.
fn cell(row: &mut TableRow<'_, '_>, shade: bool, first: bool, add: impl FnOnce(&mut egui::Ui)) {
    row.col(|ui| {
        let p = pal();
        let gap = ui.spacing().item_spacing / 2.0;
        let area = ui.max_rect().expand2(gap);
        // Se pinta también el hueco entre columnas, fuera del recorte de la celda.
        let mut painter = ui.painter().clone();
        painter.set_clip_rect(ui.clip_rect().expand2(gap));
        if shade {
            painter.rect_filled(area, 0.0, p.bg);
        }
        if first {
            painter.hline(area.x_range(), area.top(), egui::Stroke::new(1.0, p.line));
        }
        add(ui);
    });
}

fn header(ui: &mut egui::Ui, text: &str) {
    ui.label(theme::bold(text, 12.0).color(pal().muted));
}

impl App {
    pub fn ui_problems(&mut self, ui: &mut egui::Ui) {
        let misnamed_codes = [AnomalyKind::CajaNombreMal.code(), AnomalyKind::NombrePgnddhhMal.code()];
        let misnamed: Vec<AnomalyRow> = self.anoms.iter().filter(|r| r.active() && misnamed_codes.contains(&r.kind.as_str())).cloned().collect();
        let mut keys: Vec<&str> = self.duplicates.iter().map(|c| c.box_key.as_str()).collect();
        keys.dedup();
        let (boxes, names) = (keys.len(), misnamed.len());

        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                if ui.button("Actualizar").clicked() {
                    self.anoms_dirty = true;
                }
                if theme::segmented(ui, &mut self.anom_agent, &[(false, "Último escaneo"), (true, "El agente")]) {
                    self.anoms_dirty = true;
                }
                ui.add_sized([62.0, 30.0], egui::Label::new(RichText::new("Datos de").color(pal().muted)));
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| theme::title(ui, "Problemas", "Cosas por corregir en las carpetas. La aplicación nunca mueve ni renombra nada."));
            });
        });
        ui.add_space(4.0);
        let mut export = false;
        ui.horizontal(|ui| {
            for (view, label) in [
                (ProblemView::Duplicates, format!("Cajas duplicadas {}", n(boxes as i64))),
                (ProblemView::Misnamed, format!("Mal nombradas {}", n(names as i64))),
                (ProblemView::Others, "Todas las anomalías".to_string()),
            ] {
                if theme::chip(ui, self.problem_view == view, &label).clicked() {
                    self.problem_view = view;
                }
            }
            if self.problem_view != ProblemView::Others {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    export = ui.button("Exportar CSV").clicked();
                    ui.add(egui::TextEdit::singleline(&mut self.problem_text).desired_width(230.0).margin(egui::Margin::symmetric(10, 6)).hint_text("Buscar caja, ruta o usuario"));
                });
            }
        });
        ui.add_space(4.0);
        match self.problem_view {
            ProblemView::Duplicates => self.ui_duplicates(ui, export),
            ProblemView::Misnamed => self.ui_misnamed(ui, misnamed, export),
            ProblemView::Others => self.ui_anomalies(ui),
        }
    }

    fn export_anomalies(&mut self, rows: &[AnomalyRow], name: &str) {
        let p = self.exports_dir().join(format!("{name}_{}.csv", stamp()));
        self.toast = Some(match export::anomalies_csv(rows, &p) {
            Ok(()) => (true, format!("Exportado: {} ({} filas)", p.display(), rows.len())),
            Err(e) => (false, format!("{e:#}")),
        });
        open_folder(&self.exports_dir());
    }

    fn ui_duplicates(&mut self, ui: &mut egui::Ui, export: bool) {
        let dup = self.overview(ui).azure.is_some_and(|a| a.upload_duplicates);
        if dup {
            theme::banner(ui, Tone::Blue, "A Azure sube la copia con más PDF («Se sube»), si su caja PYS está marcada.", "Si empatan en PDF y fecha con contenidos distintos, no sube ninguna.", None);
        } else if theme::banner(
            ui,
            Tone::Blue,
            "Estas cajas no se suben: «Subir cajas duplicadas» está apagado.",
            "«Elegida» es la copia que subiría al encenderlo.",
            Some("Ir a encenderlo"),
        ) {
            self.azure_show_boxes();
        }

        let f = self.problem_text.trim().to_lowercase();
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
            ui.label(if f.is_empty() { "No hay cajas duplicadas.".to_string() } else { format!("Ninguna caja duplicada coincide con «{}».", self.problem_text.trim()) });
            return;
        }
        // Copias por caja y cajas con ganadora, en una sola pasada (se pinta en cada fotograma).
        let mut copies_of: std::collections::HashMap<&str, (usize, bool)> = Default::default();
        for c in &rows {
            let e = copies_of.entry(c.box_key.as_str()).or_default();
            *e = (e.0 + 1, e.1 || c.chosen);
        }
        let tied: std::collections::HashSet<&str> = copies_of.iter().filter(|(_, v)| !v.1).map(|(k, _)| *k).collect();
        // (número de grupo, copias de la caja) para sombrear y rotular.
        let mut groups: Vec<(usize, usize)> = Vec::with_capacity(rows.len());
        let mut group = 0;
        for (i, c) in rows.iter().enumerate() {
            if i > 0 && rows[i - 1].box_key != c.box_key {
                group += 1;
            }
            groups.push((group, copies_of[c.box_key.as_str()].0));
        }
        let mut copied = false;
        ui.add_space(2.0);
        theme::card_frame().inner_margin(egui::Margin::symmetric(8, 4)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            TableBuilder::new(ui)
                .id_salt("duplicates")
                .striped(false)
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::exact(92.0).clip(true))
                .column(Column::exact(96.0).clip(true))
                .column(Column::exact(40.0).clip(true))
                .column(Column::exact(92.0).clip(true))
                .column(Column::exact(96.0).clip(true))
                .column(Column::remainder().at_least(80.0).clip(true))
                .column(Column::exact(124.0).clip(true))
                .header(30.0, |mut h| {
                    for t in ["Caja ▲", "¿Cuál subiría?", "PDF", "Último PDF", "Usuario", "Ruta", ""] {
                        h.col(|ui| header(ui, t));
                    }
                })
                .body(|body| {
                    body.rows(32.0, rows.len(), |mut row| {
                        let i = row.index();
                        let c = &rows[i];
                        let (group, copies) = groups[i];
                        let shade = group % 2 == 1;
                        let first = i == 0 || rows[i - 1].box_key != c.box_key;
                        cell(&mut row, shade, first, |ui| {
                            if first {
                                ui.label(theme::bold(&c.box_key, 14.0));
                                ui.label(RichText::new(format!("×{copies}")).size(12.0).color(pal().muted)).on_hover_text(format!("{copies} copias"));
                            }
                        });
                        cell(&mut row, shade, first, |ui| {
                            if c.chosen {
                                theme::pill(ui, if dup { Tone::Green } else { Tone::Blue }, if dup { "Se sube" } else { "Elegida" });
                            } else if tied.contains(c.box_key.as_str()) {
                                theme::pill(ui, Tone::Amber, "Empate");
                            } else {
                                theme::pill(ui, Tone::Gray, "No");
                            }
                        });
                        cell(&mut row, shade, first, |ui| {
                            ui.label(theme::bold(n(c.files as i64), 14.0));
                        });
                        cell(&mut row, shade, first, |ui| {
                            let full = when(c.newest).map_or_else(|| "Sin PDF".into(), |d| d.format("%Y-%m-%d %H:%M").to_string());
                            ui.label(day(c.newest)).on_hover_text(full);
                        });
                        cell(&mut row, shade, first, |ui| {
                            ui.label(&c.user).on_hover_text(&c.user);
                        });
                        cell(&mut row, shade, first, |ui| {
                            ui.label(RichText::new(&c.path).monospace().color(pal().muted)).on_hover_text(&c.path);
                        });
                        cell(&mut row, shade, first, |ui| path_buttons(ui, &c.path, &mut copied));
                    });
                });
        });
        if copied {
            self.toast = Some((true, "Ruta copiada".into()));
        }
    }

    fn ui_misnamed(&mut self, ui: &mut egui::Ui, all: Vec<AnomalyRow>, export: bool) {
        theme::banner(ui, Tone::Blue, "Sus PDF no se cuentan ni se suben hasta que corrijas el nombre de la carpeta en el NAS.", "", None);
        let f = self.problem_text.trim().to_lowercase();
        let rows: Vec<AnomalyRow> =
            all.into_iter().filter(|r| f.is_empty() || [&r.path, &r.user_folder, &r.suggestion].iter().any(|s| s.to_lowercase().contains(&f))).collect();
        if export {
            self.export_anomalies(&rows, "carpetas_mal_nombradas");
        }
        if rows.is_empty() {
            ui.add_space(12.0);
            ui.label(if f.is_empty() { "No hay carpetas mal nombradas.".to_string() } else { format!("Ninguna carpeta mal nombrada coincide con «{}».", self.problem_text.trim()) });
            return;
        }
        let mut copied = false;
        ui.add_space(2.0);
        theme::card_frame().inner_margin(egui::Margin::symmetric(8, 4)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            TableBuilder::new(ui)
                .id_salt("misnamed")
                .striped(false)
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::exact(90.0).clip(true))
                .column(Column::exact(40.0).clip(true))
                .column(Column::exact(128.0).clip(true))
                .column(Column::exact(20.0).clip(true))
                .column(Column::exact(128.0).clip(true))
                .column(Column::remainder().at_least(80.0).clip(true))
                .column(Column::exact(124.0).clip(true))
                .header(30.0, |mut h| {
                    for t in ["Usuario", "PDF", "Se llama", "", "Debería llamarse", "Está en", ""] {
                        h.col(|ui| header(ui, t));
                    }
                })
                .body(|body| {
                    body.rows(34.0, rows.len(), |mut row| {
                        let i = row.index();
                        let r = &rows[i];
                        let (parent, name) = split_name(&r.path);
                        let shade = i % 2 == 1;
                        cell(&mut row, shade, true, |ui| {
                            ui.label(&r.user_folder).on_hover_text(&r.user_folder);
                        });
                        cell(&mut row, shade, true, |ui| {
                            ui.label(theme::bold(n(r.item_count as i64), 14.0));
                        });
                        cell(&mut row, shade, true, |ui| {
                            theme::pill(ui, Tone::Red, name).on_hover_text(&r.path);
                        });
                        cell(&mut row, shade, true, |ui| {
                            ui.weak("→");
                        });
                        cell(&mut row, shade, true, |ui| {
                            if r.suggestion.is_empty() {
                                ui.weak("sin sugerencia");
                            } else {
                                theme::pill(ui, Tone::Green, &r.suggestion).on_hover_text(suggested_path(r));
                            }
                        });
                        cell(&mut row, shade, true, |ui| {
                            ui.label(RichText::new(parent).monospace().color(pal().muted)).on_hover_text(&r.path);
                        });
                        cell(&mut row, shade, true, |ui| path_buttons(ui, &r.path, &mut copied));
                    });
                });
        });
        if copied {
            self.toast = Some((true, "Ruta copiada".into()));
        }
    }
}
