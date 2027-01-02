//! Pestaña Azure: cadena de conexión, destino, interruptor de la subida y qué no se ha subido.
//! Usa la configuración del agente y sus credenciales guardadas; la cadena de conexión no se vuelve a mostrar.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use desd_core::azure::{connection_string, parse_connection_string, redact, AzureBlobs};
use desd_core::azure_plan::{Decision, Planned};
use desd_core::config::{agent_config_path, agent_sqlite_path, AzureConfig, Config, ManualUpload};
use desd_core::cred;
use desd_core::sqlserver::SqlClient;
use desd_core::store::Store;
use desd_core::upload::{check_duplicates, preview, UploadDb};
use desd_core::upload_store::{BlobState, BlobStatus};
use eframe::egui::{self, RichText};
use egui_extras::{Column, TableBuilder};

use crate::app::{App, JobMsg, ProblemView, Tab};
use crate::home::Overview;
use crate::tabs::{gb, n, open_folder, stamp};
use crate::theme::{self, pal, Tone};
use crate::widgets::toggle;

mod select;

/// Qué se confirma en la ventana del simulacro.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// Encender la subida.
    Enable,
    /// Guardar otra selección de cajas, sin cambiar el interruptor.
    Apply,
    /// Subir una sola vez las cajas elegidas a mano.
    Manual,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Destination,
    Boxes,
    Progress,
}

/// Lo que haría la subida con lo que hay ahora en SQL (antes de encenderla).
pub struct Preview {
    ask: Ask,
    /// Configuración con la que se calculó: es lo único que se guarda al confirmar.
    cfg: AzureConfig,
    files: usize,
    bytes: u64,
    boxes: usize,
    held: Vec<(String, usize)>,
}

fn summarize(ask: Ask, cfg: AzureConfig, planned: &[Planned]) -> Preview {
    let mut boxes = std::collections::HashSet::new();
    let mut held: BTreeMap<&str, usize> = BTreeMap::new();
    let (mut files, mut bytes) = (0, 0);
    for p in planned.iter().filter(|p| p.pys.as_deref().map_or(ask != Ask::Manual, |n| cfg.selection.includes(n))) {
        match &p.decision {
            Decision::Upload(_) => {
                files += 1;
                bytes += p.file.size;
                boxes.insert(p.pys.as_deref());
            }
            Decision::Hold(h) => *held.entry(h.label()).or_default() += 1,
        }
    }
    Preview { ask, cfg, files, bytes, boxes: boxes.len(), held: held.into_iter().map(|(k, v)| (k.to_string(), v)).collect() }
}

pub enum AzureMsg {
    Tested { lines: Vec<(bool, String)>, companies: Vec<(i32, String)> },
    /// Con el número de petición: un simulacro que ya no interesa se descarta.
    Preview(u64, Result<Preview, String>),
    /// Con la empresa pedida: la foto de otra empresa se descarta.
    Boxes(i32, Result<select::Snapshot, String>),
}

#[derive(Default)]
pub struct AzureTab {
    loaded: bool,
    form: AzureConfig,
    connection_input: String,
    connection_info: Option<String>,
    companies: Vec<(i32, String)>,
    lines: Vec<(bool, String)>,
    working: Option<&'static str>,
    /// Simulacro pendiente de que el usuario confirme el encendido.
    confirm: Option<Preview>,
    list: Option<(Instant, Vec<BlobState>)>,
    filter: String,
    view: Option<View>,
    changing_key: bool,
    /// Número del último simulacro pedido.
    request: u64,
    select: select::SelectUi,
}

fn connection_info() -> Option<String> {
    let conn = parse_connection_string(&cred::load_azure().ok()?).ok()?;
    let expiry = conn.sas_expiry().map(|e| format!(" · vence {e}")).unwrap_or_default();
    Some(format!("Cuenta {} · {}{expiry}", conn.account, conn.kind()))
}

fn sql_client(cfg: &Config) -> anyhow::Result<SqlClient> {
    SqlClient::connect(&cfg.sql, &cred::load(&cfg.sql.user)?)
}

fn test_everything() -> AzureMsg {
    let mut lines = Vec::new();
    let mut companies = Vec::new();
    let cfg = match Config::load(&agent_config_path()) {
        Ok(c) => c,
        Err(e) => return AzureMsg::Tested { lines: vec![(false, format!("{e:#}"))], companies },
    };
    let azure = (|| -> anyhow::Result<String> {
        let conn = parse_connection_string(&cred::load_azure()?)?;
        AzureBlobs::new(&conn, &cfg.azure.container)?.check()?;
        Ok(format!("Azure correcto: contenedor «{}» accesible.", cfg.azure.container))
    })();
    lines.push(match azure {
        Ok(m) => (true, m),
        Err(e) => (false, redact(&format!("Azure: {e:#}"))),
    });
    let sql = (|| -> anyhow::Result<()> {
        let mut db = sql_client(&cfg)?;
        let missing = db.upload_missing_permissions()?;
        if missing.is_empty() {
            lines.push((true, "SQL correcto: el usuario del agente tiene los permisos.".into()));
        } else {
            lines.push((false, format!("Al usuario SQL del agente le falta: {}.", missing.join(", "))));
        }
        if !db.has_blob_columns()? {
            lines.push((false, "NAS_FILE no tiene las columnas BLOB_*: el estado quedará solo en este equipo. Se crean con «Crear tablas NAS» (pestaña Agente).".into()));
        }
        companies = db.empresas()?;
        Ok(())
    })();
    if let Err(e) = sql {
        lines.push((false, format!("SQL: {e:#}")));
    }
    AzureMsg::Tested { lines, companies }
}

impl App {
    fn azure_load(&mut self) {
        if self.azure.loaded || !agent_config_path().exists() {
            return;
        }
        match Config::load(&agent_config_path()) {
            Ok(c) => {
                self.azure.select.reset(c.azure.selection.clone());
                self.azure.form = c.azure;
                self.azure.connection_info = connection_info();
                self.azure.loaded = true;
            }
            Err(e) => self.azure.lines = vec![(false, format!("{e:#}"))],
        }
    }

    /// Escribe la sección `[azure]` en la configuración del agente (la lee en su siguiente vuelta).
    fn azure_save(&mut self) -> bool {
        // Cambiar de destino con la subida encendida la apaga: hay que ver el simulacro del destino nuevo.
        let moved = Config::load(&agent_config_path()).is_ok_and(|c| {
            let (a, b) = (c.azure, &self.azure.form);
            a.enabled && (a.container, a.empresa_id, a.prefix) != (b.container.clone(), b.empresa_id, b.prefix.clone())
        });
        if moved {
            self.azure.form.enabled = false;
            self.toast = Some((false, "Cambió el destino: la subida queda apagada hasta que la vuelvas a encender.".into()));
        }
        self.azure_write()
    }

    fn azure_cancel_manual(&mut self) {
        if self.azure_patch(|a| a.manual.boxes.clear()) {
            self.toast = Some((true, "Subida manual cancelada. Lo ya subido se queda en Azure.".into()));
        }
    }

    /// Escribe el formulario. Los pedidos al agente (subida manual y comprobación) salen de lo guardado,
    /// nunca del formulario, y una subida manual no sobrevive a un cambio de destino.
    fn azure_write(&mut self) -> bool {
        let mut cfg = self.azure.form.clone();
        if let Ok(c) = Config::load(&agent_config_path()) {
            let saved = c.azure;
            (cfg.manual, cfg.recheck) = (saved.manual.clone(), saved.recheck);
            if (&saved.container, saved.empresa_id, &saved.prefix) != (&cfg.container, cfg.empresa_id, &cfg.prefix) {
                cfg.manual.boxes.clear();
            }
        }
        let written = self.azure_store(&cfg);
        if written {
            (self.azure.form.manual, self.azure.form.recheck) = (cfg.manual, cfg.recheck);
        }
        written
    }

    /// Cambia un interruptor sobre lo ya guardado, sin arrastrar lo que esté a medio editar en el paso 1.
    fn azure_patch(&mut self, change: impl Fn(&mut AzureConfig)) -> bool {
        match Config::load(&agent_config_path()) {
            Ok(c) => {
                let mut saved = c.azure;
                change(&mut saved);
                // Al formulario solo llega si de verdad se guardó.
                let written = self.azure_store(&saved);
                if written {
                    change(&mut self.azure.form);
                }
                written
            }
            Err(e) => {
                self.toast = Some((false, format!("No se pudo guardar: {e:#}")));
                false
            }
        }
    }

    fn azure_store(&mut self, cfg: &AzureConfig) -> bool {
        self.overview_cache = None;
        self.overview_loading = false;
        match Config::set_azure_in(&agent_config_path(), cfg) {
            Ok(()) => true,
            Err(e) => {
                self.toast = Some((false, format!("No se pudo guardar: {e:#}")));
                false
            }
        }
    }

    /// Interruptor: apagar es inmediato; encender pasa antes por un simulacro que hay que confirmar.
    pub fn azure_toggle(&mut self, on: bool) {
        self.azure_load();
        self.tab = Tab::Azure;
        if !self.azure.loaded {
            return;
        }
        if !on {
            // Apagar descarta cualquier simulacro pendiente: confirmarlo volvería a encender.
            self.azure.confirm = None;
            self.azure.request += 1;
            self.azure.working = None;
            self.azure.form.enabled = false;
            if self.azure_patch(|a| a.enabled = false) {
                self.toast = Some((true, "Subida automática apagada.".into()));
            }
            return;
        }
        let cfg = self.azure.form.clone();
        self.azure_dry_run(Ask::Enable, cfg);
    }

    /// Calcula qué se subiría con `cfg` y las casillas marcadas, y pide confirmación.
    fn azure_dry_run(&mut self, ask: Ask, mut cfg: AzureConfig) {
        cfg.selection = if ask == Ask::Manual { self.azure.select.manual_draft().clone() } else { self.azure.select.auto_draft().clone() };
        let (saved, form) = (Config::load(&agent_config_path()).ok().map(|c| c.azure), &self.azure.form);
        // La manual usa el destino guardado: no puede haber cambios a medias en el paso 1.
        let unsaved = saved.is_some_and(|a| (a.container, a.empresa_id, a.prefix) != (form.container.clone(), form.empresa_id, form.prefix.clone()));
        if ask == Ask::Manual && unsaved {
            self.toast = Some((false, "Guarda primero el destino en «¿A dónde se suben?».".into()));
        } else if self.azure.connection_info.is_none() {
            self.toast = Some((false, "Guarda primero la cadena de conexión.".into()));
        } else if self.azure.form.empresa_id.is_none() {
            self.toast = Some((false, "Elige la empresa (pulsa «Probar conexión» para cargar la lista).".into()));
        } else if self.azure.form.prefix.trim().is_empty() {
            self.toast = Some((false, "Escribe la carpeta destino (por ejemplo, el nombre de la empresa).".into()));
        } else if self.azure.working.is_none() {
            self.azure.working = Some("Calculando qué se subiría…");
            self.azure.request += 1;
            let (tx, request) = (self.tx.clone(), self.azure.request);
            std::thread::spawn(move || {
                let r = (|| -> anyhow::Result<Preview> {
                    let mut db = sql_client(&Config::load(&agent_config_path())?)?;
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64;
                    let mut planned = preview(&mut db, &cfg, now)?;
                    let local = agent_sqlite_path();
                    if local.exists() {
                        check_duplicates(&mut planned, &Store::open(&local)?.duplicate_copies()?, cfg.upload_duplicates);
                    }
                    Ok(summarize(ask, cfg, &planned))
                })();
                let _ = tx.send(JobMsg::Azure(AzureMsg::Preview(request, r.map_err(|e| format!("{e:#}")))));
            });
        }
    }

    pub fn azure_filter(&mut self, filter: String) {
        self.azure.filter = filter;
        self.azure.view = Some(View::Progress);
    }

    pub fn azure_show_boxes(&mut self) {
        self.azure.view = Some(View::Boxes);
        self.tab = Tab::Azure;
    }

    pub fn azure_msg(&mut self, m: AzureMsg) {
        match &m {
            AzureMsg::Boxes(..) => {}
            AzureMsg::Preview(request, _) if *request != self.azure.request => return,
            _ => self.azure.working = None,
        }
        match m {
            AzureMsg::Tested { lines, companies } => {
                self.azure.lines = lines;
                self.azure.companies = companies;
            }
            AzureMsg::Preview(_, Ok(p)) => self.azure.confirm = Some(p),
            // En la barra de abajo: se ve en cualquier paso.
            AzureMsg::Preview(_, Err(e)) => self.toast = Some((false, format!("No se pudo calcular: {e}"))),
            AzureMsg::Boxes(empresa, r) => {
                if self.azure.form.empresa_id == Some(empresa) {
                    self.azure.select.loaded(r);
                }
            }
        }
    }

    pub fn ui_azure(&mut self, ui: &mut egui::Ui) {
        self.azure_load();
        let subtitle = "Copia a la nube los PDF de las cajas que elijas. Nunca reemplaza lo que ya está allá.";
        if !self.azure.loaded {
            theme::title(ui, "Subir a Azure", "La subida la hace el agente: instálalo primero.");
            ui.add_space(10.0);
            if ui.add(theme::primary("Ir a la instalación")).clicked() {
                self.tab = Tab::Wizard;
            }
            for (_, m) in &self.azure.lines {
                ui.colored_label(pal().red, m);
            }
            return;
        }
        let o = self.overview(ui);
        let enabled = o.azure.as_ref().is_some_and(|a| a.enabled);
        self.azure.form.enabled = enabled;
        let ready = self.azure.connection_info.is_some() && self.azure.form.empresa_id.is_some();
        // Se decide una sola vez: rellenar el paso 1 no debe saltar solo al 2 sin guardar.
        let view = *self.azure.view.get_or_insert(if ready { View::Boxes } else { View::Destination });
        let form = &self.azure.form;
        let unsaved = o.azure.as_ref().is_some_and(|a| {
            (&a.container, a.empresa_id, &a.prefix, a.settle_minutes) != (&form.container, form.empresa_id, &form.prefix, form.settle_minutes)
        });

        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                theme::card_frame().inner_margin(egui::Margin::symmetric(14, 6)).show(ui, |ui| {
                    if toggle(ui, enabled).clicked() {
                        self.azure_toggle(!enabled);
                    }
                    ui.label(theme::bold(if enabled { "Automática encendida" } else { "Automática apagada" }, 14.0));
                });
                if let Some(w) = self.azure.working {
                    ui.label(w);
                    ui.spinner();
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| theme::title(ui, "Subir a Azure", subtitle));
            });
        });
        if o.azure.as_ref().is_some_and(|a| a.enabled && a.selection.is_empty()) {
            theme::banner(ui, Tone::Amber, "Encendida, pero no hay ninguna caja marcada: no sube nada.", "", None);
        }
        let version = o.agent.status.as_ref().and_then(|s| s.get("version")).and_then(|v| v.as_str()).unwrap_or("");
        if !version.is_empty() && version != desd_core::update::CURRENT_VERSION {
            let text = format!("El agente en marcha es {version} y esta aplicación {}. Reinstálalo desde «Agente»: hasta entonces puede no subir lo que marques aquí.", desd_core::update::CURRENT_VERSION);
            theme::banner(ui, Tone::Amber, "", &text, None);
        }
        if !o.azure_error.is_empty() {
            theme::banner(ui, Tone::Red, "El agente no pudo subir", &o.azure_error, None);
        }

        ui.add_space(4.0);
        let done = o.count(BlobStatus::Subido) + o.count(BlobStatus::YaEstaba);
        let total = done + o.count(BlobStatus::Pendiente) + o.count(BlobStatus::Error);
        let errors = o.count(BlobStatus::Error);
        let where_to = if self.azure.connection_info.is_none() {
            "Falta la clave de conexión".to_string()
        } else if self.azure.form.empresa_id.is_none() {
            "Falta elegir la empresa".to_string()
        } else {
            let pending = if unsaved { " · sin guardar" } else { "" };
            format!("{} / {}{pending}", self.azure.form.container.trim(), self.azure.form.prefix.trim())
        };
        let what = match self.azure.select.counts() {
            Some((chosen, all)) if self.azure.select.is_manual() => format!("Manual: {chosen} cajas elegidas de {all}"),
            Some((marked, all)) => format!("{marked} cajas marcadas de {all}"),
            None if self.azure.form.selection.new_boxes => "Incluye las cajas nuevas".to_string(),
            None => format!("{} cajas marcadas", self.azure.form.selection.marked.len()),
        };
        let how = if total == 0 {
            "Todavía no hay nada en cola".to_string()
        } else if errors == 0 {
            format!("{} de {} PDF", n(done as i64), n(total as i64))
        } else {
            format!("{} de {} · {} con error", n(done as i64), n(total as i64), n(errors as i64))
        };
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 2.0 * ui.spacing().item_spacing.x) / 3.0;
            let steps = [
                (View::Destination, "¿A dónde se suben?", where_to, ready && !unsaved),
                (View::Boxes, "¿Qué cajas se suben?", what, !self.azure.form.selection.is_empty()),
                (View::Progress, "¿Cómo va?", how, false),
            ];
            for (i, (target, title, summary, ok)) in steps.into_iter().enumerate() {
                if theme::step(ui, width, i + 1, title, &summary, view == target, ok).clicked() {
                    self.azure.view = Some(target);
                }
            }
        });
        ui.add_space(4.0);

        // Mientras se calcula o hay algo por confirmar no se toca nada más.
        let busy = self.azure.working.is_some() || self.azure.confirm.is_some();
        match view {
            View::Destination => {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    ui.add_enabled_ui(!busy, |ui| self.ui_azure_destination(ui));
                });
            }
            View::Boxes => {
                ui.add_enabled_ui(!busy, |ui| self.ui_select(ui));
            }
            View::Progress => self.ui_azure_progress(ui, &o),
        }
        self.ui_azure_confirm(ui);
    }

    fn ui_azure_destination(&mut self, ui: &mut egui::Ui) {
        let p = pal();
        ui.spacing_mut().item_spacing.y = 10.0;
        let mut test = false;
        theme::card(ui, |ui| {
            ui.label(theme::bold("Conexión con Azure", 15.0));
            ui.horizontal(|ui| {
                let azure = self.azure.lines.iter().find(|l| l.1.starts_with("Azure"));
                match (&self.azure.connection_info, azure) {
                    (None, _) => theme::pill(ui, Tone::Gray, "Sin clave"),
                    (Some(_), Some((true, _))) => theme::pill(ui, Tone::Green, "Conectado"),
                    (Some(_), Some((false, _))) => theme::pill(ui, Tone::Red, "No conecta"),
                    (Some(_), None) => theme::pill(ui, Tone::Blue, "Clave guardada"),
                };
                ui.label(self.azure.connection_info.as_deref().unwrap_or("Pega la clave para empezar."));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.azure.connection_info.is_some() && ui.button(if self.azure.changing_key { "No cambiar" } else { "Cambiar clave" }).clicked() {
                        self.azure.changing_key = !self.azure.changing_key;
                        self.azure.connection_input.clear();
                    }
                    test = ui.add_enabled(self.azure.working.is_none(), egui::Button::new("Guardar y probar")).clicked();
                });
            });
            if self.azure.connection_info.is_none() || self.azure.changing_key {
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 260.0).clamp(200.0, 480.0);
                    ui.add(egui::TextEdit::singleline(&mut self.azure.connection_input).password(true).desired_width(width).margin(egui::Margin::symmetric(10, 6)).hint_text("pega la cadena de conexión o la URL SAS"));
                    if ui.add_enabled(!self.azure.connection_input.trim().is_empty(), egui::Button::new("Guardar clave")).clicked() {
                        let text = std::mem::take(&mut self.azure.connection_input);
                        // Se guarda ya convertida: así la lee también un agente de una versión anterior.
                        match parse_connection_string(&text).and_then(|_| cred::store_azure(&connection_string(&text))) {
                            Ok(()) => {
                                self.azure.connection_info = connection_info();
                                self.azure.changing_key = false;
                                self.azure.lines.clear();
                                self.toast = Some((true, "Cadena guardada en el Administrador de credenciales de Windows.".into()));
                            }
                            Err(e) => {
                                self.azure.connection_input = text;
                                self.toast = Some((false, format!("{e:#}")));
                            }
                        }
                    }
                    if self.azure.connection_info.is_some() && ui.button("Borrar la guardada").clicked() {
                        self.azure_toggle(false);
                        self.azure_cancel_manual();
                        let _ = cred::delete_azure();
                        self.azure.connection_info = connection_info();
                        self.azure.changing_key = false;
                        self.azure.lines.clear();
                    }
                });
            }
            ui.label(RichText::new("La clave es la «cadena de conexión» o la URL SAS del almacenamiento; la entrega quien administra Azure. Recomendado: un SAS solo con permisos de leer, crear y listar. Se guarda protegida en Windows y no vuelve a mostrarse.").size(12.5).color(p.muted));
            for (ok, m) in &self.azure.lines {
                ui.colored_label(if *ok { p.green } else { p.red }, m);
            }
        });

        theme::card(ui, |ui| {
            ui.label(theme::bold("Carpeta de destino", 15.0));
            ui.columns(3, |col| {
                field(&mut col[0], "Contenedor", "La carpeta principal en Azure.", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.azure.form.container).desired_width(f32::INFINITY).margin(egui::Margin::symmetric(10, 6)));
                });
                field(&mut col[1], "Empresa", "De su planimetría salen los números de caja PYS.", |ui| {
                    let current = self.azure.form.empresa_id;
                    let shown = match current {
                        Some(id) => self.azure.companies.iter().find(|c| c.0 == id).map_or_else(|| format!("empresa {id}"), |c| c.1.clone()),
                        None => "Elegir…".into(),
                    };
                    egui::ComboBox::from_id_salt("azure_company").selected_text(shown).width(ui.available_width()).show_ui(ui, |ui| {
                        if self.azure.companies.is_empty() {
                            ui.label("Pulsa «Probar conexión» para cargar la lista.");
                        }
                        for (id, name) in self.azure.companies.clone() {
                            if ui.selectable_label(current == Some(id), &name).clicked() && current != Some(id) {
                                // Los números de caja PYS son de cada empresa: la selección anterior no sirve.
                                self.azure.form.selection = Default::default();
                                self.azure.select.reset(Default::default());
                                self.azure.form.empresa_id = Some(id);
                                self.azure.form.prefix = name;
                            }
                        }
                    });
                });
                field(&mut col[2], "Carpeta de la empresa", "Se crea dentro del contenedor.", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.azure.form.prefix).desired_width(f32::INFINITY).margin(egui::Margin::symmetric(10, 6)));
                });
            });
            ui.add_space(4.0);
            ui.label(theme::bold("Así quedará cada archivo:", 12.5).color(p.muted));
            egui::Frame::new().fill(p.bg).corner_radius(10).inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    let prefix = self.azure.form.prefix.trim_matches(['/', ' ']);
                    let parts = [(self.azure.form.container.trim(), "contenedor"), (prefix, "empresa"), ("000123", "caja PYS"), ("10001.pdf", "mismo nombre del NAS")];
                    for (i, (value, caption)) in parts.into_iter().enumerate() {
                        if i > 0 {
                            ui.label(RichText::new("/").size(16.0).color(p.muted));
                        }
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            theme::pill(ui, Tone::Blue, if value.is_empty() { "—" } else { value });
                            ui.label(RichText::new(caption).size(11.5).color(p.muted));
                        });
                    }
                });
            });
        });

        theme::card(ui, |ui| {
            ui.label(theme::bold("Cuándo subir", 15.0));
            ui.horizontal_wrapped(|ui| {
                ui.label("Esperar");
                ui.add(egui::DragValue::new(&mut self.azure.form.settle_minutes).range(1..=1440).suffix(" min"));
                ui.label("sin cambios antes de subir un PDF");
                ui.weak("· así no se sube uno a medio escanear.");
            });
        });

        let mut next = false;
        ui.horizontal(|ui| ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            next = ui.add_enabled(self.azure.form.empresa_id.is_some(), theme::primary("Guardar y seguir a las cajas →")).clicked();
        }));

        if next || test {
            self.toast = None;
            if self.azure_save() {
                if test {
                    self.azure.working = Some("Probando…");
                    let tx = self.tx.clone();
                    std::thread::spawn(move || {
                        let _ = tx.send(JobMsg::Azure(test_everything()));
                    });
                }
                if next {
                    self.azure.view = Some(View::Boxes);
                    if self.toast.is_none() {
                        self.toast = Some((true, "Destino guardado.".into()));
                    }
                }
            }
        }
    }

    fn ui_azure_progress(&mut self, ui: &mut egui::Ui, o: &Overview) {
        theme::card(ui, |ui| {
            let done = o.count(BlobStatus::Subido) + o.count(BlobStatus::YaEstaba);
            let waiting = o.count(BlobStatus::Pendiente) + o.count(BlobStatus::Error);
            if done + waiting > 0 {
                let share = done as f32 / (done + waiting) as f32;
                theme::progress(ui, share);
                ui.label(format!(
                    "{} de {} PDF ya están en Azure · faltan {}",
                    n(done as i64),
                    n((done + waiting) as i64),
                    gb(o.bytes(BlobStatus::Pendiente) + o.bytes(BlobStatus::Error))
                ));
            } else {
                ui.weak("Todavía no hay PDF en cola.");
            }
            ui.horizontal_wrapped(|ui| {
                for s in BlobStatus::ALL {
                    if o.count(s) > 0 {
                        theme::pill(ui, tone(s), &format!("{}: {}", s.label(), n(o.count(s) as i64)));
                    }
                }
            });
            if !o.azure_state.is_empty() {
                ui.weak(format!("Agente: {} · última pasada {}", o.azure_state, if o.azure_last.is_empty() { "—" } else { &o.azure_last }));
            }
        });
        ui.add_space(4.0);
        theme::card(ui, |ui| self.ui_azure_actions(ui, o));
        ui.add_space(4.0);
        theme::card(ui, |ui| self.ui_azure_list(ui));
    }

    /// Subida manual en curso y comprobación de lo que de verdad hay en Azure.
    fn ui_azure_actions(&mut self, ui: &mut egui::Ui, o: &Overview) {
        if let Some(k) = o.manual_pending() {
            ui.horizontal_wrapped(|ui| {
                ui.label(theme::bold(format!("Subida manual en curso: {} cajas.", n(k as i64)), 14.0));
                if ui.button("Cancelar subida manual").clicked() {
                    self.azure_cancel_manual();
                }
            });
        } else if !o.manual_result.is_empty() {
            ui.weak(format!("Última subida manual, {}", o.manual_result));
        }
        ui.horizontal_wrapped(|ui| {
            let busy = o.rechecking();
            let ready = !busy && self.azure.connection_info.is_some() && !o.agent_differs();
            if ui.add_enabled(ready, egui::Button::new("Volver a comprobar en Azure")).on_disabled_hover_text("Necesita la clave guardada y el agente en la misma versión que la aplicación.").clicked() {
                let now = next_id(self.azure.form.recheck);
                if self.azure_patch(|a| a.recheck = now) {
                    self.toast = Some((true, "Comprobación pedida: el agente la hace en unos segundos.".into()));
                }
            }
            if busy {
                ui.spinner();
                ui.weak("Comprobando lo que se daba por subido…");
            } else if !o.recheck_result.is_empty() {
                ui.weak(format!("Última, {}", o.recheck_result));
            } else {
                ui.weak("Si borraste algo en Azure, lo detecta y lo deja pendiente. No borra nada.");
            }
        });
    }

    fn ui_azure_list(&mut self, ui: &mut egui::Ui) {
        if self.azure.list.as_ref().is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(10)) {
            let db = agent_sqlite_path();
            let rows = if db.exists() { Store::open(&db).and_then(|s| s.blob_problems(100_000)).unwrap_or_default() } else { Vec::new() };
            self.azure.list = Some((Instant::now(), rows));
        }
        let mut export = false;
        ui.horizontal(|ui| {
            ui.label(theme::bold("Lo que no está en Azure o hay que revisar", 15.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                export = ui.button("Exportar CSV").clicked();
                ui.add(egui::TextEdit::singleline(&mut self.azure.filter).desired_width(220.0).margin(egui::Margin::symmetric(10, 6)).hint_text("caja, ruta o motivo"));
            });
        });
        let f = self.azure.filter.trim().to_lowercase();
        let Some((_, all)) = &self.azure.list else { return };
        let rows: Vec<&BlobState> = all
            .iter()
            .filter(|r| f.is_empty() || [&r.path, &r.box_key, &r.detail].iter().any(|s| s.to_lowercase().contains(&f)) || r.status.label().to_lowercase().contains(&f))
            .collect();
        if export {
            let dir = self.exports_dir();
            let p = dir.join(format!("azure_{}.csv", stamp()));
            let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
            let mut text = String::from("\u{feff}Estado;Motivo;Caja;Ruta\r\n");
            for r in &rows {
                text.push_str(&format!("{};{};{};{}\r\n", q(r.status.label()), q(&r.detail), q(&r.box_key), q(&r.path)));
            }
            self.toast = Some(match std::fs::write(&p, text) {
                Ok(()) => (true, format!("Exportado: {} ({} filas)", p.display(), rows.len())),
                Err(e) => (false, format!("{e:#}")),
            });
            open_folder(&dir);
        }
        if rows.is_empty() {
            ui.weak("Nada que revisar.");
            return;
        }
        TableBuilder::new(ui)
            .id_salt("azure_problems")
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::auto().at_least(130.0))
            .column(Column::initial(300.0).at_least(150.0).clip(true))
            .column(Column::auto().at_least(80.0))
            .column(Column::remainder().clip(true))
            .header(28.0, |mut h| {
                for t in ["Estado", "Motivo", "Caja", "Archivo"] {
                    h.col(|ui| {
                        ui.label(theme::bold(t, 12.0).color(pal().muted));
                    });
                }
            })
            .body(|body| {
                body.rows(30.0, rows.len(), |mut row| {
                    let r = rows[row.index()];
                    row.col(|ui| {
                        theme::pill(ui, tone(r.status), r.status.label());
                    });
                    row.col(|ui| {
                        ui.label(&r.detail).on_hover_text(&r.detail);
                    });
                    row.col(|ui| {
                        ui.label(&r.box_key);
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(&r.path).monospace()).on_hover_text(&r.path);
                    });
                });
            });
    }

    fn ui_azure_confirm(&mut self, ui: &mut egui::Ui) {
        let Some(preview) = &self.azure.confirm else { return };
        let p = pal();
        let destination = format!("{} / {} / [caja PYS] / archivo.pdf", preview.cfg.container.trim(), preview.cfg.prefix.trim_matches(['/', ' ']));
        #[derive(PartialEq)]
        enum Answer {
            Yes,
            No,
            Folders,
        }
        let mut answer = None;
        let (title, button) = match preview.ask {
            Ask::Manual => ("Revisa antes de subir", "Subir ahora"),
            Ask::Enable => ("Revisa antes de encender", "Encender la subida"),
            Ask::Apply if self.azure.form.enabled => ("Revisa antes de subir", "Subir esta selección"),
            Ask::Apply => ("Revisa antes de guardar", "Guardar (sigue apagada)"),
        };
        let held: usize = preview.held.iter().map(|h| h.1).sum();
        let frame = theme::card_frame().corner_radius(14).inner_margin(egui::Margin::symmetric(24, 20));
        let modal = egui::Modal::new(egui::Id::unique("azure_confirm")).frame(frame).show(ui.ctx(), |ui| {
            ui.set_width(560.0);
            ui.spacing_mut().item_spacing.y = 10.0;
            let subtitle = if preview.ask == Ask::Manual {
                "Se suben una sola vez las cajas elegidas. La automática queda como está."
            } else if self.azure.form.enabled { "Nada cambia hasta que confirmes." } else { "La subida está apagada: todavía no se sube nada." };
            theme::title(ui, title, subtitle);
            ui.columns(3, |col| {
                stat(&mut col[0], &n(preview.files as i64), "PDF que se subirán");
                stat(&mut col[1], &n(preview.boxes as i64), "cajas PYS");
                stat(&mut col[2], &select::size(preview.bytes), "en total");
            });
            ui.label(theme::bold("Destino", 14.0));
            ui.label(RichText::new(&destination).monospace());
            ui.weak(if preview.cfg.upload_duplicates { "Cajas duplicadas: sube la copia con más PDF." } else { "Cajas duplicadas: no se suben." });
            if preview.cfg.selection.is_empty() {
                theme::banner(ui, Tone::Amber, "No has marcado ninguna caja: no se subirá nada.", "", None);
            }
            if held > 0 {
                let reasons: Vec<String> = preview.held.iter().map(|(reason, count)| format!("• {reason}: {}", n(*count as i64))).collect();
                let folders = preview.held.iter().any(|h| h.0.to_lowercase().contains("duplicada")).then_some("Ver carpetas");
                if theme::banner(ui, Tone::Amber, &format!("{} PDF no se subirán", n(held as i64)), &reasons.join("\n"), folders) {
                    answer = Some(Answer::Folders);
                }
            }
            ui.label(RichText::new("Nada de lo que ya esté en Azure se reemplaza ni se vuelve a subir.").size(12.5).color(p.muted));
            ui.horizontal(|ui| ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(theme::primary(button)).clicked() {
                    answer = Some(Answer::Yes);
                }
                if ui.add(egui::Button::new("Cancelar").min_size(egui::vec2(0.0, 36.0))).clicked() {
                    answer = Some(Answer::No);
                }
            }));
        });
        if answer.is_none() && modal.should_close() {
            answer = Some(Answer::No);
        }
        let Some(answer) = answer else { return };
        let Some(preview) = self.azure.confirm.take() else { return };
        match answer {
            Answer::No => {}
            Answer::Folders => self.show_problems(ProblemView::Duplicates),
            Answer::Yes if preview.ask == Ask::Manual => {
                let confirmed = preview.cfg.fingerprint();
                let saved = Config::load(&agent_config_path()).ok().map(|c| c.azure);
                if saved.as_ref().is_none_or(|a| a.fingerprint() != confirmed) {
                    self.toast = Some((false, "El destino o las opciones cambiaron mientras revisabas: vuelve a pulsar «Subir ahora».".into()));
                    return;
                }
                let id = next_id(saved.map_or(0, |a| a.manual.id));
                let manual = ManualUpload { id, boxes: preview.cfg.selection.marked.clone(), confirmed };
                if self.azure_patch(|a| a.manual = manual.clone()) {
                    self.toast = Some((true, "Subida manual pedida: el agente empieza en unos segundos.".into()));
                }
            }
            Answer::Yes => {
                let enabled = preview.ask == Ask::Enable || self.azure.form.enabled;
                self.azure.select.set_auto_draft(preview.cfg.selection.clone());
                self.azure.select.invalidate();
                self.azure.form = preview.cfg;
                self.azure.form.enabled = enabled;
                if self.azure_write() {
                    let msg = if enabled { "Guardado: el agente empieza en unos segundos." } else { "Selección guardada. Enciende la subida cuando quieras." };
                    self.toast = Some((true, msg.into()));
                }
            }
        }
    }
}

/// Número de un pedido al agente: la hora, y siempre mayor que el anterior aunque el reloj se atrase.
fn next_id(previous: u64) -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()).max(previous + 1)
}

fn tone(s: BlobStatus) -> Tone {
    match s {
        BlobStatus::Subido | BlobStatus::YaEstaba => Tone::Green,
        BlobStatus::Pendiente => Tone::Blue,
        BlobStatus::Retenido => Tone::Amber,
        _ => Tone::Red,
    }
}

/// Campo del formulario: nombre, control y para qué sirve.
fn field(ui: &mut egui::Ui, label: &str, hint: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.spacing_mut().item_spacing.y = 4.0;
    ui.label(theme::bold(label, 13.0));
    add(ui);
    ui.add(egui::Label::new(RichText::new(hint).size(12.0).color(pal().muted)).wrap());
}

/// Número grande del resumen antes de confirmar.
fn stat(ui: &mut egui::Ui, value: &str, caption: &str) {
    egui::Frame::new().fill(pal().bg).corner_radius(10).inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.label(theme::bold(value, 26.0));
        ui.weak(caption);
    });
}
