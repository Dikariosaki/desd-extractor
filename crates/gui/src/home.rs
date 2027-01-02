//! Pantalla de inicio: de un vistazo, el agente, la subida a Azure y los problemas por resolver.

use std::time::{Duration, Instant};

use desd_core::anomaly::AnomalyKind;
use desd_core::config::{agent_config_path, agent_sqlite_path, AzureConfig, Config};
use desd_core::store::Store;
use desd_core::upload_store::BlobStatus;
use eframe::egui::{self, RichText};

use crate::app::{load_agent_view, AgentView, App, JobMsg, ProblemView, Tab};
use crate::tabs::{gb, n};
use crate::theme::{self, pal, Tone};
use crate::widgets::toggle;

/// Foto de lo que el agente ha dejado escrito (se relee cada pocos segundos).
#[derive(Clone, Default)]
pub struct Overview {
    pub agent: AgentView,
    /// `None` = el agente todavía no está configurado.
    pub azure: Option<AzureConfig>,
    pub counts: Vec<(BlobStatus, u64, u64)>,
    pub azure_state: String,
    pub azure_error: String,
    pub azure_last: String,
    pub duplicated_boxes: usize,
    pub misnamed: usize,
    /// Último pedido de subida manual y de comprobación que el agente ya atendió.
    pub manual_done: u64,
    pub manual_result: String,
    pub recheck_done: u64,
    pub recheck_result: String,
}

impl Overview {
    pub fn count(&self, s: BlobStatus) -> u64 {
        self.counts.iter().find(|c| c.0 == s).map_or(0, |c| c.1)
    }

    pub fn bytes(&self, s: BlobStatus) -> u64 {
        self.counts.iter().find(|c| c.0 == s).map_or(0, |c| c.2)
    }

    /// Cajas de la subida manual que el agente todavía no ha terminado.
    pub fn manual_pending(&self) -> Option<usize> {
        let m = &self.azure.as_ref()?.manual;
        (m.id > self.manual_done && !m.boxes.is_empty()).then_some(m.boxes.len())
    }

    /// Un agente de otra versión no atiende la subida manual ni la comprobación.
    pub fn agent_differs(&self) -> bool {
        let version = self.agent.status.as_ref().and_then(|s| s.get("version")).and_then(|v| v.as_str());
        version.is_some_and(|v| !v.is_empty() && v != desd_core::update::CURRENT_VERSION)
    }

    pub fn rechecking(&self) -> bool {
        self.azure.as_ref().is_some_and(|a| a.recheck > self.recheck_done)
    }
}

fn load_overview() -> Overview {
    let cfg_path = agent_config_path();
    let mut o = Overview { agent: load_agent_view(), ..Default::default() };
    if cfg_path.exists() {
        o.azure = Config::load(&cfg_path).ok().map(|c| c.azure);
    }
    let db = agent_sqlite_path();
    if !db.exists() {
        return o;
    }
    let Ok(store) = Store::open(&db) else { return o };
    o.counts = store.blob_counts().unwrap_or_default();
    let meta = |k| store.meta(k).ok().flatten().unwrap_or_default();
    (o.azure_state, o.azure_error, o.azure_last) = (meta("azure_state"), meta("azure_error"), meta("azure_last_pass"));
    o.manual_done = meta("azure_manual_done").parse().unwrap_or(0);
    o.manual_result = meta("azure_manual_result");
    o.recheck_done = meta("azure_recheck_done").parse().unwrap_or(0);
    o.recheck_result = meta("azure_recheck_result");
    let mut boxes: Vec<String> = store.duplicate_copies().unwrap_or_default().into_iter().map(|c| c.box_key).collect();
    boxes.dedup();
    o.duplicated_boxes = boxes.len();
    let misnamed = [AnomalyKind::CajaNombreMal.code(), AnomalyKind::NombrePgnddhhMal.code()];
    o.misnamed = store.anomaly_counts().unwrap_or_default().into_iter().filter(|(k, _)| misnamed.contains(&k.as_str())).map(|(_, c)| c as usize).sum();
    o
}

impl App {
    pub fn overview(&mut self, ui: &egui::Ui) -> Overview {
        self.refresh_overview(ui, Duration::from_secs(5));
        self.overview_cache.as_ref().map(|(_, o)| o.clone()).unwrap_or_default()
    }

    /// Relee la foto si tiene más de `max_age`, sin copiarla.
    pub fn refresh_overview(&mut self, ui: &egui::Ui, max_age: Duration) {
        match &self.overview_cache {
            // La primera vez se lee aquí; después en segundo plano (consultar el agente tarda).
            None => self.overview_cache = Some((Instant::now(), load_overview())),
            Some((t, _)) if t.elapsed() > max_age && !self.overview_loading => {
                self.overview_loading = true;
                let (tx, ctx) = (self.tx.clone(), ui.ctx().clone());
                std::thread::spawn(move || {
                    let _ = tx.send(JobMsg::Overview(Box::new(load_overview())));
                    ctx.request_repaint();
                });
            }
            Some(_) => {}
        }
        ui.ctx().request_repaint_after(max_age);
    }

    pub fn show_problems(&mut self, view: ProblemView) {
        self.problem_view = view;
        // Una búsqueda anterior escondería lo que se viene a ver.
        self.problem_text.clear();
        self.anom_agent = agent_sqlite_path().exists();
        self.anoms_dirty = true;
        self.tab = Tab::Anomalies;
    }

    pub fn ui_home(&mut self, ui: &mut egui::Ui) {
        let o = self.overview(ui);
        let p = pal();
        let status = o.agent.status.as_ref();
        let text = |k: &str| status.and_then(|s| s.get(k)).and_then(|v| v.as_str()).unwrap_or("—").to_string();
        let num = |k: &str| status.and_then(|s| s.get(k)).and_then(|v| v.as_i64()).unwrap_or(0);
        let ok = status.and_then(|s| s.get("last_ok")).and_then(|v| v.as_bool());
        let enabled = o.azure.as_ref().is_some_and(|a| a.enabled);
        let done = o.count(BlobStatus::Subido) + o.count(BlobStatus::YaEstaba);
        let waiting = o.count(BlobStatus::Pendiente) + o.count(BlobStatus::Error);

        // «Al día» solo si de verdad no hay nada que lo impida.
        let (headline, tone, pill) = if o.azure.is_none() {
            ("Subida a Azure", Tone::Gray, "Sin configurar")
        } else if !o.azure_error.is_empty() && (enabled || o.manual_pending().is_some()) {
            ("La subida a Azure tiene un error", Tone::Red, "Con error")
        } else if o.manual_pending().is_some() {
            ("Subiendo a mano las cajas elegidas", Tone::Blue, "Manual")
        } else if !enabled {
            ("La subida automática está apagada", Tone::Gray, "Apagada")
        } else if o.azure.as_ref().is_some_and(|a| a.selection.is_empty()) {
            ("Encendida, pero no hay cajas marcadas", Tone::Amber, "Sin cajas")
        } else if waiting > 0 {
            ("Subiendo a Azure", Tone::Blue, "Subiendo")
        } else if done == 0 {
            ("Encendida, todavía no hay nada en cola", Tone::Gray, "En espera")
        } else {
            ("Al día en Azure", Tone::Green, "Al día")
        };

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 12.0;
            ui.horizontal(|ui| {
                let subtitle = match (status, ok) {
                    (None, _) => "El agente aún no está instalado o no ha informado.".to_string(),
                    (_, Some(false)) => format!("El último ciclo del agente falló: {}", text("last_error")),
                    _ => format!("Agente {} · versión {} · última revisión {}", text("state"), text("version"), text("last_end")),
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    if let Some(a) = &o.azure {
                        theme::card_frame().inner_margin(egui::Margin::symmetric(14, 6)).show(ui, |ui| {
                            if toggle(ui, a.enabled).clicked() {
                                self.azure_toggle(!a.enabled);
                            }
                            ui.label(theme::bold(if a.enabled { "Subida automática encendida" } else { "Subida automática apagada" }, 14.0));
                        });
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| theme::title(ui, "Inicio", &subtitle));
                });
            });

            theme::card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(theme::bold(headline, 15.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Abrir").clicked() {
                            self.tab = Tab::Azure;
                        }
                        if waiting > 0 {
                            ui.weak(format!("faltan {} PDF · {}", n(waiting as i64), gb(o.bytes(BlobStatus::Pendiente) + o.bytes(BlobStatus::Error))));
                        }
                    });
                });
                if done + waiting > 0 {
                    let share = done as f32 / (done + waiting) as f32;
                    theme::progress(ui, share);
                    ui.weak(format!("{} de {} PDF ya están en la nube ({:.0} %)", n(done as i64), n((done + waiting) as i64), share * 100.0));
                } else {
                    ui.weak("Todavía no hay PDF en cola.");
                }
                if !o.azure_error.is_empty() {
                    ui.colored_label(p.red, &o.azure_error);
                }
            });

            let destination = o.azure.as_ref().map_or("sin configurar".to_string(), |a| format!("{} / {}", a.container, a.prefix));
            let read = match ok {
                Some(true) => (Tone::Green, "Leído sin errores"),
                Some(false) => (Tone::Red, "El último ciclo falló"),
                None => (Tone::Gray, "Sin informe"),
            };
            let db = match ok {
                Some(true) => ("Al día", Tone::Green, "Sin errores"),
                Some(false) => ("Con error", Tone::Red, "Revisar el agente"),
                None => ("—", Tone::Gray, "Sin informe"),
            };
            let gap = 34.0;
            let width = ((ui.available_width() - 2.0 * gap) / 3.0 - 34.0).max(160.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                flow(ui, width, "1 · Carpetas del NAS", &format!("{} PDF", n(num("files"))), &format!("{} cajas · {} páginas", n(num("boxes")), n(num("pages"))), read);
                arrow(ui, gap);
                flow(ui, width, "2 · Base de datos", db.0, &format!("último ciclo {}", text("last_end")), (db.1, db.2));
                arrow(ui, gap);
                flow(ui, width, "3 · Azure", &format!("{} PDF", n(done as i64)), &destination, (tone, pill));
            });

            theme::card(ui, |ui| {
                ui.label(theme::bold("Necesita tu atención", 15.0));
                let mut any = false;
                if status.is_none() {
                    any = true;
                    if todo(ui, p.amber, "El agente no está instalado", "Sin él no se revisa el NAS ni se sube nada.", "Instalar") {
                        self.tab = Tab::Wizard;
                    }
                }
                let errors = o.count(BlobStatus::Error);
                if errors > 0 {
                    any = true;
                    if todo(ui, p.red, &format!("{} PDF fallaron al subir", n(errors as i64)), "Se reintentan solos; revisa el motivo si se repite.", "Ver errores") {
                        self.azure_filter(BlobStatus::Error.label().to_string());
                        self.tab = Tab::Azure;
                    }
                }
                let different = o.count(BlobStatus::Diferente) + o.count(BlobStatus::CambioDespues);
                if different > 0 {
                    any = true;
                    if todo(ui, p.red, &format!("{} PDF no coinciden con lo que hay en Azure", n(different as i64)), "No se reemplazan: hay que revisarlos a mano.", "Revisar") {
                        self.azure_filter(String::new());
                        self.tab = Tab::Azure;
                    }
                }
                let held = o.count(BlobStatus::Retenido);
                if held > 0 {
                    any = true;
                    if todo(ui, p.amber, &format!("{} PDF retenidos", n(held as i64)), "No se suben hasta corregir algo: duplicados, ilegibles o sin caja PYS.", "Ver motivos") {
                        self.azure_filter(BlobStatus::Retenido.label().to_string());
                        self.tab = Tab::Azure;
                    }
                }
                if o.duplicated_boxes > 0 {
                    any = true;
                    if todo(ui, p.amber, &format!("{} cajas están en más de una carpeta", n(o.duplicated_boxes as i64)), "Compara las copias antes de decidir.", "Comparar") {
                        self.show_problems(ProblemView::Duplicates);
                    }
                }
                if o.misnamed > 0 {
                    any = true;
                    if todo(ui, p.amber, &format!("{} carpetas mal nombradas", n(o.misnamed as i64)), "Sus PDF no se cuentan ni se suben.", "Ver nombres") {
                        self.show_problems(ProblemView::Misnamed);
                    }
                }
                if !any {
                    ui.weak("Nada pendiente.");
                }
            });
        });
    }
}

/// Una de las tres paradas del recorrido NAS → base de datos → Azure.
fn flow(ui: &mut egui::Ui, width: f32, title: &str, value: &str, detail: &str, state: (Tone, &str)) {
    theme::card_frame().show(ui, |ui| {
        ui.set_width(width);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.weak(title);
            ui.label(theme::bold(value, 26.0));
            ui.add(egui::Label::new(RichText::new(detail).size(12.5).color(pal().muted)).truncate());
            theme::pill(ui, state.0, state.1);
        });
    });
}

fn arrow(ui: &mut egui::Ui, width: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 100.0), egui::Sense::hover());
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "→", egui::FontId::proportional(22.0), pal().muted);
}

/// Renglón de algo pendiente con su botón. Devuelve `true` si se pulsó.
fn todo(ui: &mut egui::Ui, color: egui::Color32, title: &str, detail: &str, button: &str) -> bool {
    ui.separator();
    let mut clicked = false;
    ui.horizontal(|ui| {
        let (dot, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
        ui.painter().circle_filled(dot.center(), 5.0, color);
        ui.add_space(4.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.label(theme::bold(title, 14.0));
            ui.label(RichText::new(detail).size(12.5).color(pal().muted));
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| clicked = ui.button(button).clicked());
    });
    clicked
}
