//! Pestaña Azure: cadena de conexión, destino, interruptor de la subida y qué no se ha subido.
//! Usa la configuración del agente y sus credenciales guardadas; la cadena de conexión no se vuelve a mostrar.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use desd_core::azure::{parse_connection_string, redact, AzureBlobs};
use desd_core::azure_plan::{Decision, Planned};
use desd_core::config::{agent_config_path, agent_sqlite_path, AzureConfig, Config};
use desd_core::cred;
use desd_core::sqlserver::SqlClient;
use desd_core::store::Store;
use desd_core::upload::{check_duplicates, preview, UploadDb};
use desd_core::upload_store::{BlobState, BlobStatus};
use eframe::egui::{self, RichText};
use egui_extras::{Column, TableBuilder};

use crate::app::{App, JobMsg, Tab};
use crate::tabs::{n, open_folder, stamp, AMBER, BLUE, GRAY, GREEN, RED};
use crate::widgets::toggle;

mod select;

/// Qué se confirma en la ventana del simulacro.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// Encender la subida.
    Enable,
    /// Guardar otra selección de cajas, sin cambiar el interruptor.
    Apply,
}

#[derive(Default, PartialEq, Eq)]
enum View {
    #[default]
    Select,
    Review,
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
    for p in planned.iter().filter(|p| p.pys.as_deref().is_none_or(|n| cfg.selection.includes(n))) {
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
    view: View,
    /// Número del último simulacro pedido.
    request: u64,
    select: select::SelectUi,
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1_073_741_824.0)
}

fn connection_info() -> Option<String> {
    let conn = parse_connection_string(&cred::load_azure().ok()?).ok()?;
    let expiry = conn.sas_expiry().map(|e| format!(" · vence {e}")).unwrap_or_default();
    Some(format!("Guardada: cuenta {} · {}{expiry}", conn.account, conn.kind()))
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

    /// Escribe sin más comprobaciones (lo confirmado en el simulacro).
    fn azure_write(&mut self) -> bool {
        self.overview_cache = None;
        self.overview_loading = false;
        match Config::set_azure_in(&agent_config_path(), &self.azure.form) {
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
            if self.azure_save() {
                self.toast = Some((true, "Subida a Azure apagada.".into()));
            }
            return;
        }
        let cfg = self.azure.form.clone();
        self.azure_dry_run(Ask::Enable, cfg);
    }

    /// Calcula qué se subiría con `cfg` y las casillas marcadas, y pide confirmación.
    fn azure_dry_run(&mut self, ask: Ask, mut cfg: AzureConfig) {
        cfg.selection = self.azure.select.draft.clone();
        if self.azure.connection_info.is_none() {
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
        self.azure.view = View::Review;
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
            AzureMsg::Preview(_, Err(e)) => self.azure.lines = vec![(false, format!("No se pudo calcular: {e}"))],
            AzureMsg::Boxes(empresa, r) => {
                if self.azure.form.empresa_id == Some(empresa) {
                    self.azure.select.loaded(r);
                }
            }
        }
    }

    pub fn ui_azure(&mut self, ui: &mut egui::Ui) {
        self.azure_load();
        if !self.azure.loaded {
            ui.heading("Subida a Azure");
            ui.label("La subida la hace el agente: instálalo primero.");
            if ui.button("Ir a la instalación").clicked() {
                self.tab = Tab::Wizard;
            }
            for (_, m) in &self.azure.lines {
                ui.colored_label(RED, m);
            }
            return;
        }
        let o = self.overview(ui);
        let enabled = o.azure.as_ref().is_some_and(|a| a.enabled);
        if o.azure.as_ref().is_some_and(|a| a.enabled && a.selection.is_empty()) {
            ui.colored_label(AMBER, "Encendida, pero no hay ninguna caja marcada: no sube nada.");
        }
        self.azure.form.enabled = enabled;

        ui.horizontal(|ui| {
            ui.heading("Subida a Azure");
            if toggle(ui, enabled).clicked() {
                self.azure_toggle(!enabled);
            }
            ui.label(if enabled { RichText::new("Encendida").color(GREEN) } else { RichText::new("Apagada").color(GRAY) });
            if let Some(w) = self.azure.working {
                ui.spinner();
                ui.label(w);
            }
        });
        let version = o.agent.status.as_ref().and_then(|s| s.get("version")).and_then(|v| v.as_str()).unwrap_or("");
        if !version.is_empty() && version != desd_core::update::CURRENT_VERSION {
            ui.colored_label(AMBER, format!("El agente en marcha es {version} y esta aplicación {}: reinstálalo desde «Instalación» hasta entonces puede no subir lo que marques aquí.", desd_core::update::CURRENT_VERSION));
        }

        // Mientras se calcula o hay algo por confirmar no se toca nada más; apagar siempre se puede.
        let busy = self.azure.working.is_some() || self.azure.confirm.is_some();
        ui.add_enabled_ui(!busy, |ui| {
        egui::CollapsingHeader::new("Conexión y destino").default_open(self.azure.connection_info.is_none() || self.azure.form.empresa_id.is_none()).show(ui, |ui| {
            egui::Grid::new("azure_form").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
                ui.label("Cadena de conexión");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.azure.connection_input).password(true).desired_width(380.0).hint_text("pega aquí la del Blob (clave o SAS)"));
                    if ui.add_enabled(!self.azure.connection_input.trim().is_empty(), egui::Button::new("Guardar clave")).clicked() {
                        let text = std::mem::take(&mut self.azure.connection_input);
                        match parse_connection_string(&text).and_then(|_| cred::store_azure(&text)) {
                            Ok(()) => {
                                self.azure.connection_info = connection_info();
                                self.toast = Some((true, "Cadena guardada en el Administrador de credenciales de Windows.".into()));
                            }
                            Err(e) => {
                                self.azure.connection_input = text;
                                self.toast = Some((false, format!("{e:#}")));
                            }
                        }
                    }
                });
                ui.end_row();
                ui.label("");
                ui.horizontal(|ui| match self.azure.connection_info.clone() {
                    Some(info) => {
                        ui.colored_label(GREEN, info);
                        if ui.small_button("Borrar").clicked() {
                            self.azure_toggle(false);
                            let _ = cred::delete_azure();
                            self.azure.connection_info = connection_info();
                        }
                    }
                    None => {
                        ui.weak("Sin guardar. Recomendado: un SAS solo con permisos de leer, crear y listar.");
                    }
                });
                ui.end_row();
                ui.label("Contenedor");
                ui.add(egui::TextEdit::singleline(&mut self.azure.form.container).desired_width(220.0));
                ui.end_row();
                ui.label("Empresa (planimetría)");
                let current = self.azure.form.empresa_id;
                let shown = match current {
                    Some(id) => self.azure.companies.iter().find(|c| c.0 == id).map_or_else(|| format!("empresa {id}"), |c| c.1.clone()),
                    None => "Elegir…".into(),
                };
                egui::ComboBox::from_id_salt("azure_company").selected_text(shown).width(260.0).show_ui(ui, |ui| {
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
                ui.end_row();
                ui.label("Carpeta destino");
                ui.add(egui::TextEdit::singleline(&mut self.azure.form.prefix).desired_width(220.0));
                ui.end_row();
                ui.label("Espera antes de subir");
                ui.add(egui::DragValue::new(&mut self.azure.form.settle_minutes).range(1..=1440).suffix(" min sin cambios"));
                ui.end_row();
            });
            let example = format!("{}/{}/000123/10001.pdf", self.azure.form.container.trim(), self.azure.form.prefix.trim()).replace("//", "/");
            ui.weak(format!("Quedará como: {example}"));
            ui.horizontal(|ui| {
                if ui.button("Guardar").clicked() && self.azure_save() && self.toast.as_ref().is_none_or(|t| t.0) {
                    self.toast = Some((true, "Guardado.".into()));
                }
                if ui.add_enabled(self.azure.working.is_none(), egui::Button::new("Guardar y probar conexión")).clicked() && self.azure_save() {
                    self.azure.working = Some("Probando…");
                    let tx = self.tx.clone();
                    std::thread::spawn(move || {
                        let _ = tx.send(JobMsg::Azure(test_everything()));
                    });
                }
            });
        });
        });
        for (ok, m) in &self.azure.lines {
            ui.colored_label(if *ok { GREEN } else { RED }, m);
        }

        ui.separator();
        let done = o.count(BlobStatus::Subido) + o.count(BlobStatus::YaEstaba);
        let waiting = o.count(BlobStatus::Pendiente) + o.count(BlobStatus::Error);
        if done + waiting > 0 {
            ui.add(egui::ProgressBar::new(done as f32 / (done + waiting) as f32).text(format!(
                "{} de {} en Azure · faltan {}",
                n(done as i64),
                n((done + waiting) as i64),
                gb(o.bytes(BlobStatus::Pendiente) + o.bytes(BlobStatus::Error))
            )));
        }
        ui.horizontal_wrapped(|ui| {
            for s in BlobStatus::ALL {
                let color = match s {
                    BlobStatus::Subido | BlobStatus::YaEstaba => GREEN,
                    BlobStatus::Pendiente => BLUE,
                    BlobStatus::Retenido => AMBER,
                    _ => RED,
                };
                if o.count(s) > 0 {
                    ui.colored_label(color, format!("{}: {}", s.label(), n(o.count(s) as i64)));
                    ui.add_space(8.0);
                }
            }
        });
        if !o.azure_state.is_empty() {
            ui.weak(format!("Agente: {} · última pasada {}", o.azure_state, if o.azure_last.is_empty() { "—" } else { &o.azure_last }));
        }
        if !o.azure_error.is_empty() {
            ui.colored_label(RED, &o.azure_error);
        }
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.azure.view, View::Select, "Qué subir");
            ui.selectable_value(&mut self.azure.view, View::Review, "Por revisar");
        });
        match self.azure.view {
            View::Select => {
                let busy = self.azure.working.is_some() || self.azure.confirm.is_some();
                ui.add_enabled_ui(!busy, |ui| self.ui_select(ui));
            }
            View::Review => self.ui_azure_list(ui),
        }
        self.ui_azure_confirm(ui);
    }

    fn ui_azure_list(&mut self, ui: &mut egui::Ui) {
        if self.azure.list.as_ref().is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(10)) {
            let db = agent_sqlite_path();
            let rows = if db.exists() { Store::open(&db).and_then(|s| s.blob_problems(100_000)).unwrap_or_default() } else { Vec::new() };
            self.azure.list = Some((Instant::now(), rows));
        }
        ui.add_space(6.0);
        let mut export = false;
        ui.horizontal(|ui| {
            ui.strong("Lo que no está en Azure o hay que revisar");
            ui.add(egui::TextEdit::singleline(&mut self.azure.filter).desired_width(220.0).hint_text("caja, ruta o motivo"));
            export = ui.button("Exportar CSV").clicked();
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
            .striped(true)
            .resizable(true)
            .column(Column::auto().at_least(120.0))
            .column(Column::initial(320.0).at_least(150.0).clip(true))
            .column(Column::auto().at_least(80.0))
            .column(Column::remainder().clip(true))
            .header(20.0, |mut h| {
                for t in ["Estado", "Motivo", "Caja", "Archivo"] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(20.0, rows.len(), |mut row| {
                    let r = rows[row.index()];
                    row.col(|ui| {
                        ui.label(r.status.label());
                    });
                    row.col(|ui| {
                        ui.label(&r.detail).on_hover_text(&r.detail);
                    });
                    row.col(|ui| {
                        ui.label(&r.box_key);
                    });
                    row.col(|ui| {
                        ui.label(&r.path).on_hover_text(&r.path);
                    });
                });
            });
    }

    fn ui_azure_confirm(&mut self, ui: &mut egui::Ui) {
        let Some(p) = &self.azure.confirm else { return };
        let destination = format!("{}/{}/…", p.cfg.container.trim(), p.cfg.prefix.trim_matches(['/', ' ']));
        let mut answer = None;
        let (title, button) = match p.ask {
            Ask::Enable => ("¿Encender la subida a Azure?", "Encender"),
            Ask::Apply if self.azure.form.enabled => ("¿Subir esta selección?", "Subir esta selección"),
            Ask::Apply => ("¿Guardar esta selección?", "Guardar (la subida sigue apagada)"),
        };
        egui::Window::new(title).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ui.ctx(), |ui| {
            ui.label(RichText::new(format!("Se subirían {} PDFs ({}) de {} cajas.", n(p.files as i64), gb(p.bytes), n(p.boxes as i64))).strong());
            ui.label(format!("Destino: {destination}"));
            if p.cfg.selection.is_empty() {
                ui.colored_label(AMBER, "No has marcado ninguna caja: no se subirá nada.");
            }
            ui.label(if p.cfg.upload_duplicates { "Cajas duplicadas: sube la copia con más PDF." } else { "Cajas duplicadas: no se suben." });
            if !p.held.is_empty() {
                ui.add_space(6.0);
                ui.label("No se suben:");
                for (reason, count) in &p.held {
                    ui.label(format!("  • {}: {}", reason, n(*count as i64)));
                }
            }
            ui.add_space(6.0);
            ui.weak("Nunca se sobrescribe lo que ya esté en Azure. Los que ya existan no se vuelven a subir.");
            ui.horizontal(|ui| {
                if ui.button(button).clicked() {
                    answer = Some(true);
                }
                if ui.button("Cancelar").clicked() {
                    answer = Some(false);
                }
            });
        });
        if let Some(yes) = answer {
            let Some(p) = self.azure.confirm.take() else { return };
            if yes {
                let enabled = p.ask == Ask::Enable || self.azure.form.enabled;
                self.azure.select.draft = p.cfg.selection.clone();
                self.azure.select.invalidate();
                self.azure.form = p.cfg;
                self.azure.form.enabled = enabled;
                if self.azure_write() {
                    let msg = if enabled { "Guardado: el agente empieza en unos segundos." } else { "Selección guardada. Enciende la subida cuando quieras." };
                    self.toast = Some((true, msg.into()));
                }
            }
        }
    }
}
