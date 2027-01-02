//! «Qué subir»: cajas PYS con casillas, rango desde–hasta e interruptor de duplicadas.
//! Las casillas son un borrador: nada cambia en el agente hasta «Aplicar selección» y confirmar.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use desd_core::azure_plan::{plan, pys_folder, NasFile, Planimetria};
use desd_core::config::{agent_config_path, agent_sqlite_path, Config};
use desd_core::selection::{box_rows, pys_list, pys_range, BoxRow, RowKind, Selection};
use desd_core::store::Store;
use desd_core::upload::{check_duplicates, plan_options, UploadDb};
use eframe::egui::{self, RichText};
use egui_extras::{Column, TableBuilder};

use super::{sql_client, Ask, AzureMsg};
use crate::app::{App, JobMsg, ProblemView};
use crate::tabs::n;
use crate::theme::{self, pal, Tone};
use crate::widgets::toggle;

/// Qué filas enseña la tabla.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Filter {
    #[default]
    All,
    Marked,
    Trouble,
}

/// Foto de SQL de la empresa elegida.
pub struct Snapshot {
    pub empresa: i32,
    pub files: Vec<NasFile>,
    pub planimetria: Vec<Planimetria>,
}

/// Ventana «Pegar lista de cajas».
#[derive(Default)]
struct Paste {
    text: String,
    result: String,
    /// Números pegados que no salen en la tabla.
    missing: Vec<String>,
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
    filter: Filter,
    /// `true`: se está eligiendo una subida a mano. `draft` es la selección a la vista y `other` la otra.
    manual: bool,
    other: Selection,
    paste: Option<Paste>,
}

impl SelectUi {
    /// Descarta la foto de SQL y la selección en borrador (al cargar o al cambiar de empresa).
    pub fn reset(&mut self, draft: Selection) {
        *self = SelectUi { draft, ..Default::default() };
    }

    /// (marcadas, total) de cajas PYS, si ya se leyeron.
    pub fn counts(&self) -> Option<(usize, usize)> {
        self.data.as_ref().filter(|_| !self.rows.is_empty())?;
        let pys: Vec<&str> = self.rows.iter().filter_map(|r| r.pys.as_deref()).collect();
        Some((pys.iter().filter(|p| self.draft.includes(p)).count(), pys.len()))
    }

    pub fn is_manual(&self) -> bool {
        self.manual
    }

    pub fn auto_draft(&self) -> &Selection {
        if self.manual { &self.other } else { &self.draft }
    }

    fn auto_draft_mut(&mut self) -> &mut Selection {
        if self.manual { &mut self.other } else { &mut self.draft }
    }

    pub fn set_auto_draft(&mut self, selection: Selection) {
        *self.auto_draft_mut() = selection;
    }

    pub fn manual_draft(&self) -> &Selection {
        if self.manual { &self.draft } else { &self.other }
    }

    fn set_manual(&mut self, manual: bool) {
        if manual != self.manual {
            std::mem::swap(&mut self.draft, &mut self.other);
            self.manual = manual;
            self.last_click = None;
        }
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

pub(super) fn size(bytes: u64) -> String {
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
        // Solo la selección automática parte de lo guardado: la manual empieza vacía.
        let auto = if sel.manual { &mut sel.other } else { &mut sel.draft };
        auto.pin(&self.azure.form.selection, sel.rows.iter().filter_map(|r| r.pys.as_deref()));
        sel.built = Some((Instant::now(), dup));
    }

    pub(super) fn ui_select(&mut self, ui: &mut egui::Ui) {
        let Some(empresa) = self.azure.form.empresa_id else {
            theme::card(ui, |ui| {
                ui.label("Falta elegir la empresa: ve a «¿A dónde se suben?» y pulsa «Probar conexión» para cargar la lista.");
            });
            return;
        };
        let p = pal();
        let dup = self.azure.form.upload_duplicates;

        let sel = &self.azure.select;
        if !sel.loading && sel.error.is_empty() && sel.data.as_ref().is_none_or(|d| d.empresa != empresa) {
            self.select_load(empresa);
        }
        self.select_rows();

        // La barra de abajo se reserva primero para que la tabla use lo que quede.
        let mut apply = false;
        let mut discard = false;
        let mut cancel = false;
        let mut open_paste = false;
        let o = self.overview(ui);
        let pending = o.manual_pending();
        {
            let manual = self.azure.select.manual;
            let sel = &self.azure.select;
            let marked: Vec<&BoxRow> = sel.rows.iter().filter(|r| r.pys.as_deref().is_some_and(|p| sel.draft.includes(p))).collect();
            let (boxes, files, bytes) = (marked.len(), marked.iter().map(|r| r.files).sum::<usize>(), marked.iter().map(|r| r.bytes).sum::<u64>());
            let trouble = marked.iter().filter(|r| matches!(r.kind, RowKind::Held | RowKind::Problem)).count();
            let saved = &self.azure.form.selection;
            let dirty = !manual
                && sel.data.is_some()
                && (sel.draft.new_boxes != saved.new_boxes || sel.rows.iter().filter_map(|r| r.pys.as_deref()).any(|p| sel.draft.includes(p) != saved.includes(p)));
            let ready = sel.data.is_some() && self.azure.working.is_none();
            egui::Panel::bottom("azure_bar").frame(theme::card_frame().inner_margin(egui::Margin::symmetric(16, 8))).show_separator_line(false).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        let what = if manual { "elegidas" } else { "marcadas" };
                        ui.label(theme::bold(format!("{} cajas {what} · {} PDF · {}", n(boxes as i64), n(files as i64), size(bytes)), 15.0));
                        let mut notes = Vec::new();
                        if trouble > 0 {
                            notes.push(if trouble == 1 { "1 caja marcada tiene algo que no se sube o que revisar.".to_string() } else { format!("{} cajas marcadas tienen algo que no se sube o que revisar.", n(trouble as i64)) });
                        }
                        if dirty {
                            notes.push("Tienes cambios sin guardar.".to_string());
                        }
                        if let Some(k) = pending.filter(|_| manual) {
                            notes.push(format!("Subida manual en curso: {} cajas.", n(k as i64)));
                        }
                        if !notes.is_empty() {
                            ui.label(RichText::new(notes.join(" · ")).size(12.5).color(p.amber));
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let second = |text: &str| egui::Button::new(text.to_string()).min_size(egui::vec2(0.0, 36.0));
                        if !manual {
                            apply = ui.add_enabled(ready, theme::primary("Revisar y guardar →")).clicked();
                            discard = ui.add_enabled(dirty, second("Descartar")).clicked();
                        } else if pending.is_some() {
                            cancel = ui.add(second("Cancelar subida manual")).clicked();
                        } else {
                            apply = ui.add_enabled(ready && boxes > 0 && !o.agent_differs(), theme::primary("Subir ahora →")).on_disabled_hover_text("Marca alguna caja. El agente tiene que estar en la misma versión que la aplicación.").clicked();
                            discard = ui.add_enabled(boxes > 0, second("Limpiar")).clicked();
                        }
                        open_paste = ui.add_enabled(sel.data.is_some(), second("Pegar lista de cajas")).clicked();
                    });
                });
            });
        }

        ui.horizontal(|ui| {
            let mut mode = self.azure.select.manual;
            if theme::segmented(ui, &mut mode, &[(false, "Automática"), (true, "Manual: subir un rango")]) {
                self.azure.select.set_manual(mode);
            }
            let hint = if mode { "Elige las cajas y súbelas una sola vez. No cambia la automática." } else { "Mientras esté encendida, el agente sube solo lo marcado." };
            ui.add(egui::Label::new(RichText::new(hint).size(12.5).color(p.muted)).truncate());
        });
        let manual = self.azure.select.manual;

        // Interruptores: duplicadas (se guarda pasando por el simulacro) y cajas nuevas (parte del borrador).
        let has_data = self.azure.select.data.is_some();
        // En ventana baja las tarjetas quedan en una línea (la explicación pasa al ratón) y la tabla cabe.
        let short = ui.ctx().content_rect().height() < 700.0;
        ui.columns(2, |col| {
            theme::card(&mut col[0], |ui| {
                ui.horizontal(|ui| {
                    if toggle(ui, dup).clicked() {
                        if dup {
                            // Apagar es inmediato; encender pasa por el simulacro.
                            if self.azure_patch(|a| a.upload_duplicates = false) {
                                self.toast = Some((true, "Las cajas duplicadas ya no se suben.".into()));
                            }
                        } else {
                            let mut cfg = self.azure.form.clone();
                            cfg.upload_duplicates = true;
                            self.azure_dry_run(Ask::Apply, cfg);
                        }
                    }
                    let detail = if dup { "Encendido: sube la copia con más PDF." } else { "Apagado: si una caja está en dos carpetas, no se sube." };
                    switch_text(ui, "Subir cajas duplicadas", detail, short);
                });
            });
            theme::card(&mut col[1], |ui| {
                if manual {
                    let last = if o.manual_result.is_empty() { "Todavía no has subido nada a mano." } else { &o.manual_result };
                    switch_text(ui, "Última subida manual", last, short);
                    return;
                }
                ui.horizontal(|ui| {
                    let on = self.azure.select.draft.new_boxes;
                    ui.add_enabled_ui(has_data, |ui| {
                        if toggle(ui, on).clicked() {
                            self.azure.select.draft.new_boxes = !on;
                        }
                    });
                    let detail = if on { "Encendido: las que aparezcan después se suben solas." } else { "Apagado: solo suben las que marques aquí." };
                    switch_text(ui, "Incluir las cajas nuevas", detail, short);
                });
            });
        });
        ui.add_space(4.0);

        let mut reload = false;
        let mut click = None;
        let mut header = None;
        let mut open_folders = None;
        let sel = &mut self.azure.select;
        let search = sel.search.trim().to_lowercase();
        theme::card_frame().inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(ui.available_height() - 2.0);

            let in_filter = |r: &BoxRow, filter: Filter, draft: &Selection| match filter {
                Filter::All => true,
                Filter::Marked => r.pys.as_deref().is_some_and(|p| draft.includes(p)),
                Filter::Trouble => matches!(r.kind, RowKind::Held | RowKind::Problem),
            };
            let mut range = None;
            let one_line = ui.available_width() > 985.0;
            let mut tools = |ui: &mut egui::Ui, sel: &mut SelectUi| {
                ui.add(egui::TextEdit::singleline(&mut sel.search).desired_width(190.0).margin(egui::Margin::symmetric(10, 6)).hint_text("Buscar caja PYS o Proc"));
                for (filter, label) in [(Filter::All, "Todas"), (Filter::Marked, "Marcadas"), (Filter::Trouble, "Con problema")] {
                    let count = sel.rows.iter().filter(|r| in_filter(r, filter, &sel.draft)).count();
                    if theme::chip(ui, sel.filter == filter, &format!("{label} {}", n(count as i64))).clicked() {
                        sel.filter = filter;
                    }
                }
                reload = ui.button("Recargar").clicked();
            };
            let mut ranges = |ui: &mut egui::Ui, sel: &mut SelectUi| {
                ui.add_enabled_ui(has_data, |ui| {
                    ui.horizontal(|ui| {
                        ui.weak("Rango PYS");
                        let a = ui.add(egui::TextEdit::singleline(&mut sel.from).desired_width(62.0).margin(egui::Margin::symmetric(8, 6)).hint_text("000121"));
                        ui.weak("a");
                        let b = ui.add(egui::TextEdit::singleline(&mut sel.to).desired_width(62.0).margin(egui::Margin::symmetric(8, 6)).hint_text("000125"));
                        if a.changed() || b.changed() {
                            sel.range_error.clear();
                        }
                        if ui.button("Marcar").clicked() {
                            range = Some(true);
                        }
                        if ui.button("Quitar").clicked() {
                            range = Some(false);
                        }
                    });
                });
            };
            if one_line {
                ui.horizontal(|ui| {
                    tools(ui, sel);
                    ui.add_space((ui.available_width() - 372.0).max(0.0));
                    ranges(ui, sel);
                });
            } else {
                ui.horizontal_wrapped(|ui| tools(ui, sel));
                ranges(ui, sel);
            }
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
                ui.colored_label(p.red, &sel.range_error);
            }
            if sel.loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Leyendo las cajas de SQL…");
                });
            }
            if !sel.error.is_empty() {
                ui.colored_label(p.red, format!("No se pudieron leer las cajas: {}", sel.error));
            }

            let visible: Vec<usize> = (0..sel.rows.len()).filter(|&i| matches(&sel.rows[i], &search) && in_filter(&sel.rows[i], sel.filter, &sel.draft)).collect();
            let mut shown = visible.iter().filter_map(|&i| sel.rows[i].pys.as_deref()).map(|p| sel.draft.includes(p)).peekable();
            let first = shown.peek().copied();
            let all_state = match first {
                None => Some(false),
                Some(first) if shown.all(|on| on == first) => Some(first),
                Some(_) => None,
            };

            // En ventana estrecha la columna de Proc cede sitio al estado.
            let proc_width = if ui.available_width() < 900.0 { 90.0 } else { 200.0 };
            let (rows, draft) = (&sel.rows, &sel.draft);
            TableBuilder::new(ui)
                .id_salt("azure_boxes")
                .min_scrolled_height(60.0)
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::exact(30.0))
                .column(Column::exact(96.0))
                .column(Column::exact(proc_width).clip(true))
                .column(Column::exact(60.0))
                .column(Column::exact(96.0))
                .column(Column::remainder().clip(true))
                .header(30.0, |mut h| {
                    h.col(|ui| {
                        ui.add_enabled_ui(has_data, |ui| {
                            if theme::checkbox(ui, all_state).on_hover_text("Marcar o desmarcar todas las que se ven").clicked() {
                                header = Some(all_state != Some(true));
                            }
                        });
                    });
                    for t in ["Caja PYS ▲", "Caja en el NAS (Proc)", "PDF", "Tamaño", "Qué va a pasar"] {
                        h.col(|ui| {
                            ui.label(theme::bold(t, 12.0).color(pal().muted));
                        });
                    }
                })
                .body(|body| {
                    body.rows(32.0, visible.len(), |mut row| {
                        let i = visible[row.index()];
                        let r = &rows[i];
                        let marked = r.pys.as_deref().is_some_and(|p| draft.includes(p));
                        row.col(|ui| match &r.pys {
                            Some(_) => {
                                if theme::checkbox(ui, Some(marked)).clicked() {
                                    click = Some((i, !marked));
                                }
                            }
                            None => {
                                ui.add_enabled_ui(false, |ui| theme::checkbox(ui, Some(false)));
                            }
                        });
                        row.col(|ui| {
                            ui.label(theme::bold(r.pys.as_deref().unwrap_or("—"), 14.0));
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
                            let note = r.note.replace("Pendiente", "Lista para subir").replace(" (interruptor apagado)", "");
                            let (tone, mut text) = match r.kind {
                                RowKind::Pending if !marked => (Tone::Gray, "Sin marcar".to_string()),
                                RowKind::Pending => (Tone::Blue, note),
                                RowKind::InAzure => (Tone::Green, note),
                                RowKind::Held => (Tone::Amber, note),
                                RowKind::Problem => (Tone::Red, note),
                            };
                            if r.duplicated {
                                text.push_str(" · Ver carpetas");
                            }
                            let pill = theme::pill(ui, tone, &text).on_hover_text(&r.note);
                            if r.duplicated && pill.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                open_folders = r.duplicated_proc.clone();
                            }
                        });
                    });
                });
        });

        if let Some(on) = header {
            let visible: Vec<String> = sel
                .rows
                .iter()
                .filter(|r| matches(r, &search))
                .filter(|r| match sel.filter {
                    Filter::All => true,
                    Filter::Marked => r.pys.as_deref().is_some_and(|p| sel.draft.includes(p)),
                    Filter::Trouble => matches!(r.kind, RowKind::Held | RowKind::Problem),
                })
                .filter_map(|r| r.pys.clone())
                .collect();
            for pys in &visible {
                sel.draft.set(pys, on);
            }
        }
        if let Some((i, on)) = click {
            // Con Shift se marca el tramo de lo que se está viendo.
            let shift = ui.input(|inp| inp.modifiers.shift);
            let anchor = sel.last_click.as_ref().filter(|_| shift);
            let from = anchor.and_then(|a| sel.rows.iter().position(|r| r.pys.as_ref() == Some(a))).unwrap_or(i);
            let filter = sel.filter;
            for j in from.min(i)..=from.max(i) {
                let row = &sel.rows[j];
                let shown = matches(row, &search)
                    && match filter {
                        Filter::All => true,
                        Filter::Marked => j == i || row.pys.as_deref().is_some_and(|p| sel.draft.includes(p)),
                        Filter::Trouble => matches!(row.kind, RowKind::Held | RowKind::Problem),
                    };
                if let Some(pys) = row.pys.as_deref().filter(|_| shown) {
                    sel.draft.set(pys, on);
                }
            }
            sel.last_click = sel.rows[i].pys.clone();
        }
        if discard && manual {
            sel.draft = Selection::default();
            sel.last_click = None;
        } else if discard {
            let saved = self.azure.form.selection.clone();
            sel.draft = saved.clone();
            sel.draft.pin(&saved, sel.rows.iter().filter_map(|r| r.pys.as_deref()));
            sel.last_click = None;
        }
        if reload {
            self.select_load(empresa);
        }
        if let Some(proc) = open_folders {
            self.show_problems(ProblemView::Duplicates);
            self.problem_text = proc;
        }
        if apply {
            let cfg = self.azure.form.clone();
            self.azure_dry_run(if manual { Ask::Manual } else { Ask::Apply }, cfg);
        }
        if cancel {
            self.azure_cancel_manual();
        }
        if open_paste {
            self.azure.select.paste = Some(Paste::default());
        }
        self.ui_paste(ui);
    }
}

/// Título y explicación al lado de un interruptor.
impl App {
    /// Marca de golpe los números de caja PYS que se peguen.
    fn ui_paste(&mut self, ui: &mut egui::Ui) {
        let sel = &mut self.azure.select;
        let Some(paste) = &mut sel.paste else { return };
        let mut mark = false;
        let mut close = false;
        let frame = theme::card_frame().corner_radius(14).inner_margin(egui::Margin::symmetric(24, 20));
        let modal = egui::Modal::new(egui::Id::unique("azure_paste")).frame(frame).show(ui.ctx(), |ui| {
            ui.set_width(520.0);
            ui.spacing_mut().item_spacing.y = 10.0;
            theme::title(ui, "Pegar lista de cajas", "Copia la columna «Caja PYS» de Excel y pégala aquí.");
            egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                ui.add(egui::TextEdit::multiline(&mut paste.text).desired_width(f32::INFINITY).desired_rows(9).hint_text("000121\n000122\n000125"));
            });
            if !paste.result.is_empty() {
                ui.label(theme::bold(&paste.result, 14.0));
            }
            if !paste.missing.is_empty() && ui.button("Copiar las que no aparecen").clicked() {
                ui.ctx().copy_text(paste.missing.join("\n"));
            }
            ui.horizontal(|ui| ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                mark = ui.add_enabled(!paste.text.trim().is_empty(), theme::primary("Marcar estas")).clicked();
                close = ui.add(egui::Button::new("Cerrar").min_size(egui::vec2(0.0, 36.0))).clicked();
            }));
        });
        if mark {
            let (mut wanted, other) = pys_list(&paste.text);
            let asked = wanted.len();
            for pys in sel.rows.iter().filter_map(|r| r.pys.as_deref()) {
                if pys_folder(pys).is_some_and(|p| wanted.remove(&p)) {
                    sel.draft.set(pys, true);
                }
            }
            paste.result = format!("Marcadas {} de {} cajas pegadas.", n((asked - wanted.len()) as i64), n(asked as i64));
            if !wanted.is_empty() {
                paste.result.push_str(&format!(" No aparecen en la tabla: {} (no están en planimetría o en la NAS).", n(wanted.len() as i64)));
            }
            if other > 0 {
                paste.result.push_str(&format!(" Textos ignorados por no ser números: {}.", n(other as i64)));
            }
            paste.missing = wanted.into_iter().collect();
        }
        if close || modal.should_close() {
            sel.paste = None;
        }
    }
}

fn switch_text(ui: &mut egui::Ui, title: &str, detail: &str, short: bool) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        let label = ui.label(theme::bold(title, 14.0));
        if short {
            label.on_hover_text(detail);
        } else {
            ui.add(egui::Label::new(RichText::new(detail).size(12.5).color(pal().muted)).wrap());
        }
    });
}
