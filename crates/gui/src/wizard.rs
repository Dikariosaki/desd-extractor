//! Asistente de instalación: NAS → SQL → opciones → instalar → estado. Sin archivos que copiar ni editar.

use desd_core::config::Config;
use desd_core::sqlserver::{Credentials, SqlClient};
use desd_core::{cred, setup};
use eframe::egui::{self, Color32, RichText};

use crate::app::{load_agent_view, App, JobMsg};

const GREEN: Color32 = Color32::from_rgb(120, 220, 140);
const AMBER: Color32 = Color32::from_rgb(240, 190, 90);
const RED: Color32 = Color32::from_rgb(240, 120, 120);

const STEPS: [&str; 5] = ["1. Carpetas del NAS", "2. Base de datos", "3. Opciones", "4. Instalar", "5. Estado"];

#[derive(Default)]
pub struct Wizard {
    pub step: usize,
    nas_user: String,
    nas_password: String,
    nas: Option<(bool, String)>,
    /// Rutas probadas con éxito (si cambian, hay que volver a probar).
    nas_checked: Option<String>,
    sql_password: String,
    sql: Option<(bool, String)>,
    sql_checked: Option<String>,
    keep_awake: bool,
    log: Vec<(bool, String)>,
    installing: bool,
    installed: bool,
}

impl Wizard {
    pub fn new() -> Self {
        let installed = setup::task_installed();
        Self { keep_awake: true, installed, step: if installed { 4 } else { 0 }, ..Default::default() }
    }
}

pub enum WizMsg {
    Nas { key: String, result: Result<String, String> },
    Sql { key: String, result: Result<String, String> },
    Installed { log: Vec<(bool, String)>, ok: bool },
    Removed(Result<(), String>),
}

fn nas_key(cfg: &Config) -> String {
    cfg.roots().iter().map(|r| r.path.display().to_string()).collect::<Vec<_>>().join("|")
}

fn sql_key(cfg: &Config) -> String {
    format!("{}:{}/{}@{}", cfg.sql.host.trim(), cfg.sql.port, cfg.sql.database.trim(), cfg.sql.user.trim())
}

/// Prueba la lectura de cada recurso con la sesión de Windows actual.
fn test_roots(cfg: &Config) -> Result<String, String> {
    let roots = cfg.roots();
    if roots.is_empty() {
        return Err("Escribe el servidor y al menos una carpeta compartida.".into());
    }
    let errors: Vec<String> = roots.iter().filter_map(|r| std::fs::read_dir(&r.path).err().map(|e| format!("{}: {e}", r.path.display()))).collect();
    if errors.is_empty() {
        Ok(format!("Se puede leer {} carpeta(s).", roots.len()))
    } else {
        Err(errors.join("\n"))
    }
}

fn result_line(ui: &mut egui::Ui, r: &Option<(bool, String)>) {
    if let Some((ok, m)) = r {
        ui.colored_label(if *ok { GREEN } else { RED }, m.as_str());
    }
}

impl App {
    pub fn wizard_msg(&mut self, msg: WizMsg) {
        self.busy = None;
        let w = &mut self.wiz;
        match msg {
            WizMsg::Nas { key, result } => {
                w.nas_checked = result.is_ok().then_some(key);
                w.nas = Some(match result {
                    Ok(m) => (true, m),
                    Err(e) => (false, e),
                });
            }
            WizMsg::Sql { key, result } => {
                w.sql_checked = result.is_ok().then_some(key);
                if result.is_ok() {
                    w.sql_password.clear();
                }
                w.sql = Some(match result {
                    Ok(m) => (true, m),
                    Err(e) => (false, e),
                });
            }
            WizMsg::Installed { log, ok } => {
                w.installing = false;
                w.installed = ok;
                w.log = log;
                if ok {
                    w.step = 4;
                    self.agent_view = None;
                }
            }
            WizMsg::Removed(r) => match r {
                Ok(()) => {
                    w.installed = false;
                    w.log.clear();
                    w.step = 0;
                    self.toast = Some((true, "El agente se quitó. La configuración y los registros se conservan.".into()));
                }
                Err(e) => self.toast = Some((false, format!("No se pudo quitar el agente: {e}"))),
            },
        }
    }

    fn wiz_test_nas(&mut self, save_credential: bool) {
        self.busy = Some("Probando las carpetas del NAS…".into());
        self.wiz.nas = None;
        let (cfg, tx) = (self.cfg.clone(), self.tx.clone());
        let user = self.wiz.nas_user.clone();
        let password = if save_credential { std::mem::take(&mut self.wiz.nas_password) } else { String::new() };
        std::thread::spawn(move || {
            let saved = if save_credential { setup::save_nas_credential(&cfg.network_host, &user, &password).map_err(|e| format!("{e:#}")) } else { Ok(()) };
            let result = saved.and_then(|()| test_roots(&cfg));
            let _ = tx.send(JobMsg::Wizard(WizMsg::Nas { key: nas_key(&cfg), result }));
        });
    }

    fn wiz_test_sql(&mut self) {
        self.cfg.sql.user = self.cfg.sql.user.trim().to_string();
        self.busy = Some("Conectando con la base de datos…".into());
        self.wiz.sql = None;
        let (cfg, tx) = (self.cfg.clone(), self.tx.clone());
        let typed = self.wiz.sql_password.clone();
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<String> {
                let creds = if typed.is_empty() {
                    cred::load(&cfg.sql.user)?
                } else {
                    Credentials { user: cfg.sql.user.clone(), password: typed.clone() }
                };
                let mut db = SqlClient::connect(&cfg.sql, &creds)?;
                let info = db.server_info()?;
                // La clave solo se guarda si la conexión funcionó.
                if !typed.is_empty() {
                    cred::store(&cfg.sql.user, &typed)?;
                }
                Ok(format!("Conexión correcta y clave guardada en Windows. {info}"))
            })()
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(JobMsg::Wizard(WizMsg::Sql { key: sql_key(&cfg), result }));
        });
    }

    fn wiz_install(&mut self) {
        self.save_config();
        self.wiz.installing = true;
        self.wiz.log.clear();
        self.busy = Some("Instalando el agente…".into());
        let (cfg, tx, keep_awake) = (self.cfg.clone(), self.tx.clone(), self.wiz.keep_awake);
        std::thread::spawn(move || {
            let mut log: Vec<(bool, String)> = Vec::new();
            let result = (|| -> anyhow::Result<()> {
                let exe = std::env::current_exe()?;
                setup::stop_agent()?;
                setup::remove_service(&exe.with_file_name("desd-agent.exe"))?;
                let agent = setup::copy_program(&exe)?;
                log.push((true, format!("Programa instalado en {}", setup::install_dir().display())));
                let path = setup::write_agent_config(&cfg)?;
                log.push((true, format!("Configuración del agente: {}", path.display())));
                setup::register_task(&agent, cfg.agent.interval_minutes)?;
                log.push((true, format!("Agente programado cada {} min y arrancado", cfg.agent.interval_minutes)));
                // Lo siguiente es opcional: si falla, se avisa pero la instalación vale.
                match setup::create_shortcuts() {
                    Ok(()) => log.push((true, "Accesos directos en el escritorio y el menú Inicio".into())),
                    Err(e) => log.push((false, format!("No se crearon los accesos directos: {e:#}"))),
                }
                if keep_awake {
                    match setup::keep_awake() {
                        Ok(()) => log.push((true, "El equipo no se suspenderá estando enchufado".into())),
                        Err(e) => log.push((false, format!("{e:#}. Cámbialo en Configuración → Sistema → Energía."))),
                    }
                }
                Ok(())
            })();
            let ok = result.is_ok();
            if let Err(e) = result {
                log.push((false, format!("La instalación falló: {e:#}")));
            }
            let _ = tx.send(JobMsg::Wizard(WizMsg::Installed { log, ok }));
        });
    }

    fn wiz_remove(&mut self) {
        self.busy = Some("Quitando el agente…".into());
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(JobMsg::Wizard(WizMsg::Removed(setup::uninstall_task().map_err(|e| format!("{e:#}")))));
        });
    }

    pub fn ui_wizard(&mut self, ui: &mut egui::Ui) {
        ui.heading("Instalación guiada del agente");
        ui.horizontal(|ui| {
            for (i, label) in STEPS.iter().enumerate() {
                let text = if i == self.wiz.step { RichText::new(*label).strong() } else { RichText::new(*label).weak() };
                if ui.selectable_label(i == self.wiz.step, text).clicked() && !self.wiz.installing {
                    self.wiz.step = i;
                }
            }
        });
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match self.wiz.step {
            0 => self.wiz_nas(ui),
            1 => self.wiz_sql(ui),
            2 => self.wiz_options(ui),
            3 => self.wiz_confirm(ui),
            _ => self.wiz_status(ui),
        });
    }

    fn wiz_nav(&mut self, ui: &mut egui::Ui, can_next: bool, why: &str) {
        ui.add_space(16.0);
        ui.horizontal(|ui| {
            if self.wiz.step > 0 && ui.button("◀ Atrás").clicked() {
                self.wiz.step -= 1;
            }
            if ui.add_enabled(can_next && self.busy.is_none(), egui::Button::new(RichText::new("Siguiente ▶").strong())).clicked() {
                self.save_config();
                self.wiz.step += 1;
            }
            if !can_next {
                ui.weak(why);
            }
        });
    }

    fn wiz_nas(&mut self, ui: &mut egui::Ui) {
        ui.label("¿Dónde están las cajas? Escribe el servidor y las carpetas compartidas.");
        egui::Grid::new("wiz_nas").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
            ui.label("Servidor");
            ui.add(egui::TextEdit::singleline(&mut self.cfg.network_host).desired_width(420.0).hint_text(r"\\servidor"));
            ui.end_row();
            ui.label("Carpetas compartidas");
            if ui.add(egui::TextEdit::singleline(&mut self.shares_text).desired_width(420.0).hint_text("carpeta1, carpeta2")).changed() {
                self.cfg.shares = self.shares_text.split([',', ';']).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            }
            ui.end_row();
            ui.label("Carpeta que contiene las cajas");
            ui.add(egui::TextEdit::singleline(&mut self.cfg.target_folder).desired_width(200.0).hint_text("PGNDDHH"));
            ui.end_row();
        });
        if ui.add_enabled(self.busy.is_none(), egui::Button::new("Probar acceso")).clicked() {
            self.wiz_test_nas(false);
        }
        result_line(ui, &self.wiz.nas);

        ui.add_space(10.0);
        let has = setup::has_nas_credential(&self.cfg.network_host);
        ui.strong("Usuario y clave del NAS");
        if has {
            ui.colored_label(GREEN, "Windows ya tiene una clave guardada para este servidor.");
        } else {
            ui.colored_label(AMBER, "No hay clave guardada: si las carpetas piden usuario, escríbela aquí para que funcione también tras reiniciar.");
        }
        egui::Grid::new("wiz_nas_cred").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
            ui.label("Usuario");
            ui.add(egui::TextEdit::singleline(&mut self.wiz.nas_user).desired_width(260.0).hint_text(r"SERVIDOR\usuario o DOMINIO\usuario"));
            ui.end_row();
            ui.label("Clave");
            ui.add(egui::TextEdit::singleline(&mut self.wiz.nas_password).password(true).desired_width(260.0));
            ui.end_row();
        });
        let ready = !self.wiz.nas_user.trim().is_empty() && !self.wiz.nas_password.is_empty() && self.busy.is_none();
        if ui.add_enabled(ready, egui::Button::new("Guardar clave y probar")).clicked() {
            self.wiz_test_nas(true);
        }

        let ok = self.wiz.nas_checked.as_deref() == Some(nas_key(&self.cfg).as_str());
        self.wiz_nav(ui, ok, "Prueba el acceso para continuar.");
    }

    fn wiz_sql(&mut self, ui: &mut egui::Ui) {
        ui.label("¿A qué base de datos se suben las cajas y archivos?");
        egui::Grid::new("wiz_sql").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
            ui.label("Servidor SQL");
            ui.add(egui::TextEdit::singleline(&mut self.cfg.sql.host).desired_width(260.0));
            ui.end_row();
            ui.label("Puerto");
            ui.add(egui::DragValue::new(&mut self.cfg.sql.port).range(1..=65535));
            ui.end_row();
            ui.label("Base de datos");
            ui.add(egui::TextEdit::singleline(&mut self.cfg.sql.database).desired_width(260.0));
            ui.end_row();
            ui.label("Usuario");
            ui.add(egui::TextEdit::singleline(&mut self.cfg.sql.user).desired_width(260.0));
            ui.end_row();
            ui.label("Clave");
            ui.add(egui::TextEdit::singleline(&mut self.wiz.sql_password).password(true).desired_width(260.0));
            ui.end_row();
        });
        ui.weak("La clave se guarda en el Credential Manager de Windows, nunca en un archivo. Si ya la guardaste, puedes dejarla vacía.");
        let ready = self.busy.is_none() && !self.cfg.sql.host.trim().is_empty() && !self.cfg.sql.user.trim().is_empty();
        if ui.add_enabled(ready, egui::Button::new("Probar y guardar")).clicked() {
            self.wiz_test_sql();
        }
        result_line(ui, &self.wiz.sql);
        let ok = self.wiz.sql_checked.as_deref() == Some(sql_key(&self.cfg).as_str());
        self.wiz_nav(ui, ok, "Prueba la conexión para continuar.");
    }

    fn wiz_options(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Revisar el NAS cada");
            ui.add(egui::DragValue::new(&mut self.cfg.agent.interval_minutes).range(1..=1440).suffix(" min"));
        });
        ui.checkbox(&mut self.wiz.keep_awake, "No suspender este equipo mientras esté enchufado (recomendado)");
        ui.weak("La pantalla puede apagarse y bloquearse. Con el equipo apagado o sin sesión iniciada, el agente no corre.");
        self.wiz_nav(ui, true, "");
    }

    fn wiz_confirm(&mut self, ui: &mut egui::Ui) {
        let nas = self.wiz.nas_checked.as_deref() == Some(nas_key(&self.cfg).as_str());
        let sql = self.wiz.sql_checked.as_deref() == Some(sql_key(&self.cfg).as_str());
        ui.label("Se va a instalar para tu usuario de Windows, sin permisos de administrador:");
        ui.label(format!("• Programa en {}", setup::install_dir().display()));
        ui.label(format!("• Carpetas: {}", nas_key(&self.cfg).replace('|', ", ")));
        ui.label(format!("• Base de datos: {} en {}", self.cfg.sql.database, self.cfg.sql.host));
        ui.label(format!("• Agente al iniciar sesión, cada {} min", self.cfg.agent.interval_minutes));
        if !nas {
            ui.colored_label(AMBER, "Falta probar las carpetas del NAS (paso 1).");
        }
        if !sql {
            ui.colored_label(AMBER, "Falta probar la base de datos (paso 2).");
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui.button("◀ Atrás").clicked() {
                self.wiz.step -= 1;
            }
            let label = if self.wiz.installed { "Reinstalar" } else { "Instalar" };
            if ui.add_enabled(nas && sql && self.busy.is_none(), egui::Button::new(RichText::new(label).strong())).clicked() {
                self.wiz_install();
            }
        });
        for (ok, m) in &self.wiz.log {
            ui.colored_label(if *ok { GREEN } else { RED }, m.as_str());
        }
    }

    fn wiz_status(&mut self, ui: &mut egui::Ui) {
        for (ok, m) in &self.wiz.log {
            ui.colored_label(if *ok { GREEN } else { AMBER }, m.as_str());
        }
        if !self.wiz.installed {
            ui.label("El agente todavía no está instalado.");
            if ui.button("Empezar la instalación").clicked() {
                self.wiz.step = 0;
            }
            return;
        }
        let stale = self.agent_view.as_ref().map(|(t, _)| t.elapsed().as_secs() >= 3).unwrap_or(true);
        if stale {
            self.agent_view = Some((std::time::Instant::now(), load_agent_view()));
        }
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(3));
        let view = self.agent_view.as_ref().map(|(_, v)| v.clone()).unwrap_or_default();
        let Some(s) = view.status else {
            ui.label("Esperando el primer informe del agente…");
            return;
        };
        let text = |k: &str| s.get(k).and_then(|v| v.as_str()).unwrap_or("—").to_string();
        let num = |k: &str| s.get(k).and_then(|v| v.as_u64()).unwrap_or(0).to_string();
        match s.get("last_ok").and_then(|v| v.as_bool()) {
            Some(true) => ui.colored_label(GREEN, "El último ciclo terminó bien."),
            Some(false) => ui.colored_label(RED, format!("El último ciclo falló: {}", text("last_error"))),
            None => ui.colored_label(AMBER, "Primer ciclo en curso…"),
        };
        egui::Grid::new("wiz_status").num_columns(2).spacing([14.0, 6.0]).show(ui, |ui| {
            for (label, value) in [
                ("Estado", text("state")),
                ("Versión del agente", text("version")),
                ("Último ciclo terminado", text("last_end")),
                ("Próximo ciclo", text("next_run")),
                ("Cajas", num("boxes")),
                ("PDFs", num("files")),
                ("Archivos subidos en el último ciclo", num("files_upserted")),
            ] {
                ui.label(label);
                ui.strong(value);
                ui.end_row();
            }
        });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if ui.button("Ver registros").clicked() {
                let _ = std::process::Command::new("explorer").arg(desd_core::config::agent_dir().join("logs")).spawn();
            }
            if ui.button("Cambiar configuración").clicked() {
                self.wiz.step = 0;
            }
            if ui.add_enabled(self.busy.is_none(), egui::Button::new("Quitar el agente")).clicked() {
                self.wiz_remove();
            }
        });
    }
}
