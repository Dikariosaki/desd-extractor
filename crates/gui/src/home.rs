//! Pantalla de inicio: de un vistazo, el agente, la subida a Azure y los problemas por resolver.

use std::time::{Duration, Instant};

use desd_core::anomaly::AnomalyKind;
use desd_core::config::{agent_config_path, agent_sqlite_path, AzureConfig, Config};
use desd_core::store::Store;
use desd_core::upload_store::BlobStatus;
use eframe::egui::{self, RichText};

use crate::app::{load_agent_view, AgentView, App, JobMsg, ProblemView, Tab};
use crate::tabs::{n, AMBER, BLUE, GRAY, GREEN, RED};
use crate::widgets::{card, toggle};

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
}

impl Overview {
    pub fn count(&self, s: BlobStatus) -> u64 {
        self.counts.iter().find(|c| c.0 == s).map_or(0, |c| c.1)
    }

    pub fn bytes(&self, s: BlobStatus) -> u64 {
        self.counts.iter().find(|c| c.0 == s).map_or(0, |c| c.2)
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
    let mut boxes: Vec<String> = store.duplicate_copies().unwrap_or_default().into_iter().map(|c| c.box_key).collect();
    boxes.dedup();
    o.duplicated_boxes = boxes.len();
    let misnamed = [AnomalyKind::CajaNombreMal.code(), AnomalyKind::NombrePgnddhhMal.code()];
    o.misnamed = store.anomaly_counts().unwrap_or_default().into_iter().filter(|(k, _)| misnamed.contains(&k.as_str())).map(|(_, c)| c as usize).sum();
    o
}

impl App {
    pub fn overview(&mut self, ui: &egui::Ui) -> Overview {
        match &self.overview_cache {
            // La primera vez se lee aquí; después en segundo plano (consultar el agente tarda).
            None => self.overview_cache = Some((Instant::now(), load_overview())),
            Some((t, _)) if t.elapsed() > Duration::from_secs(5) && !self.overview_loading => {
                self.overview_loading = true;
                let (tx, ctx) = (self.tx.clone(), ui.ctx().clone());
                std::thread::spawn(move || {
                    let _ = tx.send(JobMsg::Overview(Box::new(load_overview())));
                    ctx.request_repaint();
                });
            }
            Some(_) => {}
        }
        ui.ctx().request_repaint_after(Duration::from_secs(5));
        self.overview_cache.as_ref().map(|(_, o)| o.clone()).unwrap_or_default()
    }

    pub fn show_problems(&mut self, view: ProblemView) {
        self.problem_view = view;
        self.anom_agent = agent_sqlite_path().exists();
        self.anoms_dirty = true;
        self.tab = Tab::Anomalies;
    }

    pub fn ui_home(&mut self, ui: &mut egui::Ui) {
        let o = self.overview(ui);
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("Inicio");
            ui.add_space(4.0);
            let status = o.agent.status.as_ref();
            let text = |k: &str| status.and_then(|s| s.get(k)).and_then(|v| v.as_str()).unwrap_or("—").to_string();
            let num = |k: &str| status.and_then(|s| s.get(k)).and_then(|v| v.as_i64()).unwrap_or(0);

            ui.strong("Agente");
            let ok = status.and_then(|s| s.get("last_ok")).and_then(|v| v.as_bool());
            let (color, headline) = match (status, ok) {
                (None, _) => (GRAY, "Sin instalar o sin informe todavía".to_string()),
                (_, Some(false)) => (RED, format!("El último ciclo falló: {}", text("last_error"))),
                _ => (GREEN, format!("{} · versión {} · último ciclo {}", text("state"), text("version"), text("last_end"))),
            };
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(color, headline);
                if status.is_none() && ui.button("Instalar el agente").clicked() {
                    self.tab = Tab::Wizard;
                }
            });
            ui.horizontal_wrapped(|ui| {
                card(ui, "Cajas", &n(num("boxes")), BLUE, "vigentes en el NAS", false);
                card(ui, "PDFs", &n(num("files")), BLUE, &format!("{} páginas", n(num("pages"))), false);
            });

            ui.add_space(12.0);
            ui.separator();
            ui.horizontal(|ui| {
                ui.strong("Subida a Azure");
                match &o.azure {
                    Some(a) => {
                        if toggle(ui, a.enabled).clicked() {
                            self.azure_toggle(!a.enabled);
                        }
                        ui.label(if a.enabled { RichText::new("Encendida").color(GREEN) } else { RichText::new("Apagada").color(GRAY) });
                    }
                    None => {
                        ui.weak("instala primero el agente");
                    }
                }
                if ui.button("Configurar").clicked() {
                    self.tab = Tab::Azure;
                }
            });
            if !o.azure_error.is_empty() {
                ui.colored_label(RED, &o.azure_error);
            }
            ui.horizontal_wrapped(|ui| {
                let done = o.count(BlobStatus::Subido) + o.count(BlobStatus::YaEstaba);
                let mut go = card(ui, "En Azure", &n(done as i64), GREEN, "subidos o ya estaban", true).then(String::new);
                if card(ui, "Pendientes", &n(o.count(BlobStatus::Pendiente) as i64), BLUE, "en cola", true) {
                    go = Some(BlobStatus::Pendiente.label().to_string());
                }
                if card(ui, "Retenidos", &n(o.count(BlobStatus::Retenido) as i64), AMBER, "no se suben, con motivo", true) {
                    go = Some(BlobStatus::Retenido.label().to_string());
                }
                let bad = o.count(BlobStatus::Error) + o.count(BlobStatus::Diferente) + o.count(BlobStatus::CambioDespues);
                if card(ui, "Para revisar", &n(bad as i64), if bad > 0 { RED } else { GRAY }, "errores y diferencias", true) {
                    go = Some(String::new());
                }
                if let Some(filter) = go {
                    self.azure_filter(filter);
                    self.tab = Tab::Azure;
                }
            });

            ui.add_space(12.0);
            ui.separator();
            ui.strong("Problemas en las carpetas");
            ui.horizontal_wrapped(|ui| {
                let c = |v: usize| if v > 0 { AMBER } else { GRAY };
                if card(ui, "Cajas duplicadas", &n(o.duplicated_boxes as i64), c(o.duplicated_boxes), "en más de una ruta", true) {
                    self.show_problems(ProblemView::Duplicates);
                }
                if card(ui, "Carpetas mal nombradas", &n(o.misnamed as i64), c(o.misnamed), "cajas o PGNDDHH", true) {
                    self.show_problems(ProblemView::Misnamed);
                }
            });
        });
    }
}
