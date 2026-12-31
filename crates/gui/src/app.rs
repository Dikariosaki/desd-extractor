use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use desd_core::anomaly_store::AnomalyRow;
use desd_core::config::{default_config_path, default_dir, Config};
use desd_core::pipeline::{run_scan, Progress, ScanSummary};
use desd_core::review::ReviewRow;
use desd_core::service::{self, ApplyReport};
use desd_core::sqlserver::{Credentials, SqlClient};
use desd_core::store::{ApplicationInfo, ApplicationRow, BoxRow, FileRow, Store};
use desd_core::update::{self, Installed, Release};
use desd_core::upload_store::DuplicateCopy;
use eframe::egui;

use crate::theme::{self, pal};

/// Vista dentro de la pestaña Problemas.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ProblemView {
    Duplicates,
    Misnamed,
    Others,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Wizard,
    Config,
    Scan,
    Trace,
    Review,
    Apply,
    History,
    Anomalies,
    Agent,
    Home,
    Azure,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RevFilter {
    All,
    Changes,
    Skipped,
    NoChange,
    NoDb,
    NoDisk,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LoginPurpose {
    TestSql,
    Review,
    Apply,
    Revert(i64),
    /// Crea (si faltan) las tablas y vistas NAS_BOX / NAS_FILE. Pide confirmación escrita.
    CreateNasTables,
    /// Escanea y sube a NAS_BOX / NAS_FILE una vez, con el login indicado.
    SyncNow,
}

pub struct LoginDialog {
    pub purpose: LoginPurpose,
    pub user: String,
    pub password: String,
    pub confirm: String,
    pub error: Option<String>,
}

pub enum JobMsg {
    Scan(Result<ScanSummary, String>),
    Access(Result<String, String>),
    TestSql(Result<String, String>),
    Review(Result<(i64, Vec<ReviewRow>), String>),
    Apply(Result<ApplyReport, String>),
    Revert(Result<ApplyReport, String>),
    Nas(Result<String, String>),
    /// Resultado de buscar versión nueva; el `bool` indica si la pidió el usuario (para avisar también «estás al día»).
    UpdateCheck(Result<Option<Release>, String>, bool),
    UpdateInstalled(Result<Installed, String>),
    Wizard(crate::wizard::WizMsg),
    Azure(crate::azure_ui::AzureMsg),
    Overview(Box<crate::home::Overview>),
}

/// Estado de las actualizaciones automáticas.
#[derive(Default)]
pub struct UpdateState {
    pub latest: Option<Release>,
    pub checking: bool,
    pub installing: bool,
    pub last_check: Option<std::time::Instant>,
    pub dismissed: bool,
    pub msg: Option<(bool, String)>,
}

/// Lo que se muestra en la pestaña Agente (se refresca a mano o cada pocos segundos).
#[derive(Default, Clone)]
pub struct AgentView {
    pub service: String,
    pub status: Option<serde_json::Value>,
    pub status_error: Option<String>,
}

pub fn load_agent_view() -> AgentView {
    let mut v = AgentView { service: "desconocido".into(), ..Default::default() };
    let mut cmd = std::process::Command::new("sc");
    cmd.args(["query", "DESDExtractorAgent"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // sin ventana de consola
    }
    if let Ok(out) = cmd.output() {
        let t = String::from_utf8_lossy(&out.stdout).to_uppercase();
        v.service = if out.status.code() == Some(1060) || t.contains("1060") {
            "no instalado".into()
        } else if t.contains("RUNNING") {
            "en ejecución".into()
        } else if t.contains("STOPPED") {
            "detenido".into()
        } else if t.contains("PENDING") {
            "cambiando de estado".into()
        } else {
            "no instalado".into()
        };
    }
    if v.service == "no instalado" && desd_core::setup::task_installed() {
        v.service = "instalado como tarea de tu usuario".into();
    }
    match std::fs::read_to_string(desd_core::config::agent_dir().join("status.json")) {
        Ok(t) => match serde_json::from_str(&t) {
            Ok(j) => v.status = Some(j),
            Err(e) => v.status_error = Some(format!("status.json ilegible: {e}")),
        },
        Err(_) => v.status_error = Some("El agente aún no ha escrito su estado.".into()),
    }
    v
}

pub struct App {
    pub cfg: Config,
    pub cfg_path: PathBuf,
    pub cfg_msg: Option<(bool, String)>,
    pub regex_sample: String,
    pub tab: Tab,

    pub tx: Sender<JobMsg>,
    pub rx: Receiver<JobMsg>,
    pub busy: Option<String>,
    pub sql_progress: Arc<(AtomicUsize, AtomicUsize)>,

    // escaneo
    pub progress: Arc<Progress>,
    pub cancel: Arc<AtomicBool>,
    pub scanning: bool,
    pub last_summary: Option<Result<ScanSummary, String>>,

    // traza
    pub boxes: Vec<BoxRow>,
    pub boxes_dirty: bool,
    pub box_filter: String,
    pub only_problems: bool,
    pub selected_box: Option<String>,
    pub box_files: Vec<FileRow>,

    // revisión
    pub review_id: Option<i64>,
    pub review_rows: Vec<ReviewRow>,
    pub rev_filter: RevFilter,
    pub rev_text: String,

    // aplicar / historial
    pub last_report: Option<ApplyReport>,
    pub apps: Vec<ApplicationInfo>,
    pub apps_dirty: bool,
    pub selected_app: Option<i64>,
    pub app_rows: Vec<ApplicationRow>,

    pub update: UpdateState,
    pub wiz: crate::wizard::Wizard,

    // anomalías
    pub anoms: Vec<AnomalyRow>,
    pub anoms_dirty: bool,
    /// Origen: `false` = último escaneo de la app, `true` = base del agente.
    pub anom_agent: bool,
    pub anom_kind: String,
    pub anom_sev: String,
    pub anom_share: String,
    pub anom_text: String,
    pub anom_only_active: bool,
    pub anom_sel: Option<(String, String)>,

    pub problem_view: ProblemView,
    pub problem_text: String,
    pub duplicates: Vec<DuplicateCopy>,
    pub azure: crate::azure_ui::AzureTab,
    pub overview_cache: Option<(std::time::Instant, crate::home::Overview)>,
    pub overview_loading: bool,

    // agente / tablas NAS
    pub shares_text: String,
    pub agent_view: Option<(std::time::Instant, AgentView)>,

    pub login: Option<LoginDialog>,
    pub toast: Option<(bool, String)>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::init(&cc.egui_ctx);
        let cfg_path = default_config_path();
        // Sin configuración propia, se parte del config.toml que venga junto al programa (para distribuir ya prellenado).
        let beside = std::env::current_exe().ok().map(|e| e.with_file_name("config.toml")).filter(|p| !cfg_path.exists() && p.exists());
        let (cfg, cfg_msg) = match Config::load(beside.as_deref().unwrap_or(&cfg_path)) {
            Ok(mut c) if beside.is_some() => {
                c.sqlite_path = Config::default().sqlite_path;
                (c, None)
            }
            Ok(c) => (c, None),
            Err(e) => (Config::default(), Some((false, format!("No se pudo leer la configuración: {e:#}")))),
        };
        let (tx, rx) = channel();
        let shares_text = cfg.shares.join(", ");
        Self {
            shares_text,
            update: UpdateState::default(),
            wiz: crate::wizard::Wizard::new(),
            anoms: Vec::new(),
            anoms_dirty: true,
            anom_agent: desd_core::config::agent_sqlite_path().exists(),
            problem_view: ProblemView::Duplicates,
            problem_text: String::new(),
            duplicates: Vec::new(),
            azure: Default::default(),
            overview_cache: None,
            overview_loading: false,
            anom_kind: String::new(),
            anom_sev: String::new(),
            anom_share: String::new(),
            anom_text: String::new(),
            anom_only_active: true,
            anom_sel: None,
            agent_view: None,
            cfg,
            cfg_path,
            cfg_msg,
            regex_sample: "N2205".into(),
            // Con el agente ya instalado se entra por el resumen; si no, por el asistente.
            tab: if desd_core::config::agent_config_path().exists() { Tab::Home } else { Tab::Wizard },
            tx,
            rx,
            busy: None,
            sql_progress: Arc::new((AtomicUsize::new(0), AtomicUsize::new(0))),
            progress: Arc::new(Progress::default()),
            cancel: Arc::new(AtomicBool::new(false)),
            scanning: false,
            last_summary: None,
            boxes: Vec::new(),
            boxes_dirty: true,
            box_filter: String::new(),
            only_problems: false,
            selected_box: None,
            box_files: Vec::new(),
            review_id: None,
            review_rows: Vec::new(),
            rev_filter: RevFilter::Changes,
            rev_text: String::new(),
            last_report: None,
            apps: Vec::new(),
            apps_dirty: true,
            selected_app: None,
            app_rows: Vec::new(),
            login: None,
            toast: None,
        }
    }

    pub fn open_store(&self) -> anyhow::Result<Store> {
        Store::open(std::path::Path::new(&self.cfg.sqlite_path))
    }

    pub fn exports_dir(&self) -> PathBuf {
        let d = default_dir().join("exports");
        let _ = std::fs::create_dir_all(&d);
        d
    }

    pub fn save_config(&mut self) {
        self.cfg_msg = Some(match self.cfg.save(&self.cfg_path) {
            Ok(()) => (true, format!("Configuración guardada en {}", self.cfg_path.display())),
            Err(e) => (false, format!("No se pudo guardar: {e:#}")),
        });
    }

    pub fn reload_boxes(&mut self) {
        match self.open_store().and_then(|s| s.list_boxes()) {
            Ok(b) => self.boxes = b,
            Err(e) => self.toast = Some((false, format!("No se pudo leer la traza: {e:#}"))),
        }
        self.boxes_dirty = false;
    }

    /// Busca una versión nueva en segundo plano. `manual` = la pidió el usuario.
    pub fn check_update(&mut self, manual: bool) {
        if self.update.checking || self.update.installing {
            return;
        }
        self.update.checking = true;
        self.update.last_check = Some(std::time::Instant::now());
        let (repo, tx) = (self.cfg.update.repo.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let r = update::newer(&update::GitHub::new(&repo), &update::current_version()).map_err(|e| format!("{e:#}"));
            let _ = tx.send(JobMsg::UpdateCheck(r, manual));
        });
    }

    /// Descarga, verifica e instala la versión indicada; al terminar la app se relanza sola.
    pub fn install_update(&mut self, rel: Release) {
        if self.update.installing {
            return;
        }
        self.update.installing = true;
        self.update.msg = None;
        let (repo, tx) = (self.cfg.update.repo.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let r = (|| -> anyhow::Result<Installed> {
                let exe = std::env::current_exe()?;
                update::install(&update::GitHub::new(&repo), &rel, &exe, update::agent_service_installed())
            })()
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(JobMsg::UpdateInstalled(r));
        });
    }

    pub fn reload_anomalies(&mut self) {
        self.anoms_dirty = false;
        let res = if self.anom_agent {
            let p = desd_core::config::agent_sqlite_path();
            if p.exists() { Store::open(&p).and_then(|s| s.list_anomalies()) } else { Err(anyhow::anyhow!("el agente todavía no ha creado su base ({})", p.display())) }
        } else {
            self.open_store().and_then(|s| s.list_anomalies())
        };
        let db = if self.anom_agent { desd_core::config::agent_sqlite_path() } else { PathBuf::from(&self.cfg.sqlite_path) };
        self.duplicates = if db.exists() { Store::open(&db).and_then(|s| s.duplicate_copies()).unwrap_or_default() } else { Vec::new() };
        match res {
            Ok(a) => self.anoms = a,
            Err(e) => {
                self.anoms.clear();
                self.toast = Some((false, format!("No se pudieron leer las anomalías: {e:#}")));
            }
        }
    }

    pub fn reload_apps(&mut self) {
        match self.open_store().and_then(|s| s.list_applications()) {
            Ok(a) => self.apps = a,
            Err(e) => self.toast = Some((false, format!("No se pudo leer el historial: {e:#}"))),
        }
        self.apps_dirty = false;
    }

    pub fn select_box(&mut self, key: &str) {
        self.selected_box = Some(key.to_string());
        self.box_files.clear();
        if let Some(b) = self.boxes.iter().find(|b| b.box_key == key) {
            match self.open_store().and_then(|s| s.list_files(&b.primary_path)) {
                Ok(f) => self.box_files = f,
                Err(e) => self.toast = Some((false, format!("{e:#}"))),
            }
        }
    }

    pub fn select_app(&mut self, id: i64) {
        self.selected_app = Some(id);
        match self.open_store().and_then(|s| s.load_application_rows(id)) {
            Ok(r) => self.app_rows = r,
            Err(e) => self.toast = Some((false, format!("{e:#}"))),
        }
    }

    // ───── trabajos en segundo plano ─────

    pub fn start_scan(&mut self) {
        if self.scanning {
            return;
        }
        self.cancel.store(false, Ordering::Relaxed);
        self.scanning = true;
        self.last_summary = None;
        let (cfg, cancel, progress, tx) = (self.cfg.clone(), self.cancel.clone(), self.progress.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let r = run_scan(&cfg, cancel, progress).map_err(|e| format!("{e:#}"));
            let _ = tx.send(JobMsg::Scan(r));
        });
    }

    pub fn test_access(&mut self) {
        self.busy = Some("Probando acceso a la ruta…".into());
        let (roots, target, tx) = (self.cfg.roots(), self.cfg.target_folder.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let r = (|| -> Result<String, String> {
                if roots.is_empty() {
                    return Err("No hay ninguna ruta configurada (servidor + recursos, o ruta única).".into());
                }
                let mut ok = 0usize;
                let mut lines = Vec::new();
                for root in &roots {
                    let p = std::path::Path::new(&root.path);
                    match std::fs::read_dir(p) {
                        Ok(rd) => {
                            let (mut dirs, mut has_target) = (0usize, false);
                            for e in rd.flatten() {
                                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                                    dirs += 1;
                                    if e.file_name().to_string_lossy().eq_ignore_ascii_case(target.trim()) {
                                        has_target = true;
                                    }
                                }
                            }
                            ok += 1;
                            lines.push(format!("{}: OK, {dirs} carpeta(s){}", root.path.display(), if has_target { format!(" (incluye {target})") } else { String::new() }));
                        }
                        Err(e) => lines.push(format!("{}: ERROR {e}", root.path.display())),
                    }
                }
                let text = lines.join("  ·  ");
                if ok == 0 {
                    Err(format!("Ningún recurso accesible. {text}"))
                } else if ok < roots.len() {
                    Err(format!("{ok} de {} recursos accesibles. {text}", roots.len()))
                } else {
                    Ok(format!("Acceso correcto a los {ok} recurso(s). {text}"))
                }
            })();
            let _ = tx.send(JobMsg::Access(r));
        });
    }

    fn spawn_sql<T: Send + 'static>(&mut self, label: &str, creds: Credentials, wrap: fn(Result<T, String>) -> JobMsg, work: impl FnOnce(&Config, &mut SqlClient, &mut Store) -> anyhow::Result<T> + Send + 'static) {
        self.busy = Some(label.to_string());
        let (cfg, tx) = (self.cfg.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let r = (|| -> anyhow::Result<T> {
                let mut store = Store::open(std::path::Path::new(&cfg.sqlite_path))?;
                let mut db = SqlClient::connect(&cfg.sql, &creds)?;
                work(&cfg, &mut db, &mut store)
            })();
            let _ = tx.send(wrap(r.map_err(|e| format!("{e:#}"))));
        });
    }

    pub fn run_login(&mut self) {
        let Some(d) = self.login.take() else { return };
        let creds = Credentials { user: d.user.trim().to_string(), password: d.password.clone() };
        let user = creds.user.clone();
        match d.purpose {
            LoginPurpose::TestSql => self.spawn_sql("Probando conexión SQL…", creds, JobMsg::TestSql, |_, db, _| {
                let info = db.server_info()?;
                let admin = db.can_update()?;
                Ok(format!("{info} · {}", if admin { "tiene permiso UPDATE sobre result_status" } else { "SIN permiso UPDATE (no es admin)" }))
            }),
            LoginPurpose::Review => self.spawn_sql("Leyendo la BD y calculando ANTES → DESPUÉS…", creds, JobMsg::Review, |cfg, db, store| {
                if !db.can_update()? {
                    anyhow::bail!("el usuario no tiene permiso UPDATE sobre result_status: se requiere el admin de la BD");
                }
                service::review(store, db, cfg)
            }),
            LoginPurpose::Apply => {
                let rows = self.review_rows.clone();
                let rid = self.review_id;
                let prog = self.sql_progress.clone();
                prog.0.store(0, Ordering::Relaxed);
                prog.1.store(rows.iter().filter(|r| r.selected).count(), Ordering::Relaxed);
                self.spawn_sql("Aplicando cambios…", creds, JobMsg::Apply, move |_, db, store| {
                    service::apply(store, db, rid, &rows, &user, &mut |done, total| {
                        prog.0.store(done, Ordering::Relaxed);
                        prog.1.store(total, Ordering::Relaxed);
                    })
                });
            }
            LoginPurpose::CreateNasTables => self.spawn_sql("Creando tablas NAS_BOX / NAS_FILE…", creds, JobMsg::Nas, |_, db, _| {
                use desd_core::nas::NasDb;
                db.ensure_schema()?;
                Ok("Tablas y vistas NAS_BOX, NAS_FILE, NAS_FILE_V y NAS_BOX_RESULT_V listas (si ya existían, no se tocó nada).".to_string())
            }),
            LoginPurpose::SyncNow => {
                let progress = self.progress.clone();
                self.spawn_sql("Escaneando y subiendo a NAS_BOX / NAS_FILE…", creds, JobMsg::Nas, move |cfg, db, _| {
                    let rep = desd_core::nas::run_cycle(cfg, Arc::new(AtomicBool::new(false)), progress, db)?;
                    Ok(format!(
                        "Sincronización lista: {} cajas y {} archivos subidos, {} archivos y {} cajas desactivados, {} recientes pospuestos.",
                        rep.sync.boxes_upserted, rep.sync.files_upserted, rep.sync.files_deactivated, rep.sync.boxes_deactivated, rep.sync.recent_skipped
                    ))
                });
            }
            LoginPurpose::Revert(id) => {
                let prog = self.sql_progress.clone();
                prog.0.store(0, Ordering::Relaxed);
                self.spawn_sql("Revirtiendo…", creds, JobMsg::Revert, move |_, db, store| {
                    service::revert(store, db, id, &user, &mut |done, total| {
                        prog.0.store(done, Ordering::Relaxed);
                        prog.1.store(total, Ordering::Relaxed);
                    })
                });
            }
        }
    }

    pub fn ask_login(&mut self, purpose: LoginPurpose) {
        self.login = Some(LoginDialog { purpose, user: self.cfg.sql.user.clone(), password: String::new(), confirm: String::new(), error: None });
    }

    fn poll_jobs(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                JobMsg::Wizard(m) => self.wizard_msg(m),
                JobMsg::Azure(m) => self.azure_msg(m),
                JobMsg::Overview(o) => {
                    if std::mem::take(&mut self.overview_loading) {
                        self.overview_cache = Some((std::time::Instant::now(), *o));
                    }
                }
                JobMsg::UpdateCheck(r, manual) => {
                    self.update.checking = false;
                    match r {
                        Ok(Some(rel)) => {
                            if manual || self.update.latest.as_ref().map(|l| &l.version) != Some(&rel.version) {
                                self.update.dismissed = false;
                            }
                            self.update.msg = Some((true, format!("Hay una versión nueva: {}", rel.version)));
                            self.update.latest = Some(rel);
                        }
                        Ok(None) => {
                            self.update.latest = None;
                            if manual {
                                self.update.msg = Some((true, format!("Estás al día (versión {}).", update::CURRENT_VERSION)));
                            }
                        }
                        Err(e) => {
                            if manual {
                                self.update.msg = Some((false, format!("No se pudo buscar actualizaciones: {e}")));
                            }
                        }
                    }
                }
                JobMsg::UpdateInstalled(r) => {
                    self.update.installing = false;
                    match r {
                        Ok(done) => {
                            // El agente en modo tarea se reinicia para que tome la versión nueva.
                            if let Err(e) = desd_core::setup::restart_agent() {
                                eprintln!("no se pudo reiniciar el agente: {e:#}");
                            }
                            // Se relanza el programa ya actualizado y se cierra este.
                            let _ = std::process::Command::new(&done.relaunch).spawn();
                            std::process::exit(0);
                        }
                        Err(e) => self.update.msg = Some((false, format!("No se pudo actualizar: {e}"))),
                    }
                }
                JobMsg::Scan(r) => {
                    self.scanning = false;
                    self.boxes_dirty = true;
                    self.anoms_dirty = true;
                    if let Err(e) = &r {
                        self.toast = Some((false, format!("El escaneo falló: {e}")));
                    }
                    self.last_summary = Some(r);
                }
                JobMsg::Access(r) => {
                    self.busy = None;
                    self.cfg_msg = Some(match r {
                        Ok(m) => (true, m),
                        Err(e) => (false, e),
                    });
                }
                JobMsg::TestSql(r) => {
                    self.busy = None;
                    self.cfg_msg = Some(match r {
                        Ok(m) => (true, format!("Conexión SQL correcta: {m}")),
                        Err(e) => (false, format!("Conexión SQL fallida: {e}")),
                    });
                }
                JobMsg::Review(r) => {
                    self.busy = None;
                    match r {
                        Ok((id, rows)) => {
                            self.review_id = Some(id);
                            self.review_rows = rows;
                            self.last_report = None;
                            self.tab = Tab::Review;
                            self.toast = Some((true, "Revisión lista: la BD no se modificó.".into()));
                        }
                        Err(e) => self.toast = Some((false, format!("No se pudo revisar: {e}"))),
                    }
                }
                JobMsg::Nas(r) => {
                    self.busy = None;
                    self.agent_view = None;
                    self.toast = Some(match r {
                        Ok(m) => (true, m),
                        Err(e) => (false, format!("Operación NAS fallida: {e}")),
                    });
                }
                JobMsg::Apply(r) | JobMsg::Revert(r) => {
                    self.busy = None;
                    self.apps_dirty = true;
                    match r {
                        Ok(rep) => {
                            self.toast = Some((rep.skipped == 0, format!("Aplicación #{}: {} filas aplicadas, {} omitidas/conflicto.", rep.application_id, rep.applied, rep.skipped)));
                            self.selected_app = Some(rep.application_id);
                            self.app_rows = rep.rows.clone();
                            self.last_report = Some(rep);
                            self.tab = Tab::Apply;
                        }
                        Err(e) => self.toast = Some((false, format!("No se pudo aplicar: {e}"))),
                    }
                }
            }
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_jobs();
        if self.scanning || self.busy.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
        if self.boxes_dirty && matches!(self.tab, Tab::Trace) {
            self.reload_boxes();
        }
        if self.apps_dirty && matches!(self.tab, Tab::History | Tab::Apply) {
            self.reload_apps();
        }
        if self.cfg.update.auto_check && !self.update.checking && !self.update.installing {
            let every = std::time::Duration::from_secs(self.cfg.update.check_hours.max(1) * 3600);
            if self.update.last_check.is_none_or(|t| t.elapsed() > every) {
                self.check_update(false);
            }
            ctx.request_repaint_after(std::time::Duration::from_secs(60));
        }
        if self.update.checking || self.update.installing {
            ctx.request_repaint_after(std::time::Duration::from_millis(300));
        }
        if self.anoms_dirty && matches!(self.tab, Tab::Anomalies) {
            self.reload_anomalies();
        }
    }

    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root.ctx().clone();
        self.ui_sidebar(root);

        if let Some(rel) = self.update.latest.clone().filter(|_| !self.update.dismissed) {
            egui::Panel::top("update").show(root, |ui| {
                ui.horizontal(|ui| {
                    ui.colored_label(pal().accent, format!("Hay una versión nueva: {} (instalada: {}).", rel.version, update::CURRENT_VERSION));
                    if self.update.installing {
                        ui.spinner();
                        ui.label("Descargando, verificando la firma e instalando…");
                    } else {
                        if ui.button("Instalar y reiniciar").clicked() {
                            self.install_update(rel.clone());
                        }
                        ui.hyperlink_to("Novedades", &rel.page_url);
                        if ui.button("Ahora no").clicked() {
                            self.update.dismissed = true;
                        }
                    }
                });
                if let Some((false, m)) = &self.update.msg {
                    ui.colored_label(pal().red, m.as_str());
                }
            });
        }

        // La barra de avisos solo aparece cuando hay algo que decir.
        if self.busy.is_some() || self.scanning || self.toast.is_some() {
            egui::Panel::bottom("status").show(root, |ui| {
                ui.horizontal(|ui| {
                    if let Some(b) = &self.busy {
                        ui.spinner();
                        ui.label(b.as_str());
                        let (d, t) = (self.sql_progress.0.load(Ordering::Relaxed), self.sql_progress.1.load(Ordering::Relaxed));
                        if t > 0 && b.starts_with("Aplicando") || b.starts_with("Revirtiendo") {
                            ui.add(egui::ProgressBar::new(if t == 0 { 0.0 } else { d as f32 / t as f32 }).desired_width(200.0).text(format!("{d}/{t}")));
                        }
                    } else if self.scanning {
                        ui.spinner();
                        ui.label("Escaneando…");
                    } else if let Some((ok, m)) = self.toast.clone() {
                        ui.colored_label(if ok { pal().green } else { pal().red }, m);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Cerrar").clicked() {
                                self.toast = None;
                            }
                        });
                    }
                });
            });
        }

        let frame = egui::Frame::new().fill(pal().bg).inner_margin(egui::Margin::symmetric(28, 20));
        egui::CentralPanel::default().frame(frame).show(root, |ui| {
            if matches!(self.tab, Tab::Wizard | Tab::Agent) {
                ui.horizontal(|ui| {
                    for (t, label) in [(Tab::Wizard, "Instalación y estado"), (Tab::Agent, "Tablas y servicio")] {
                        if theme::chip(ui, self.tab == t, label).clicked() {
                            self.tab = t;
                        }
                    }
                });
                ui.add_space(6.0);
            }
            match self.tab {
                Tab::Wizard => self.ui_wizard(ui),
                Tab::Config => self.ui_config(ui),
                Tab::Scan => self.ui_scan(ui),
                Tab::Trace => self.ui_trace(ui),
                Tab::Review => self.ui_review(ui),
                Tab::Apply => self.ui_apply(ui),
                Tab::History => self.ui_history(ui),
                Tab::Anomalies => self.ui_problems(ui),
                Tab::Home => self.ui_home(ui),
                Tab::Azure => self.ui_azure(ui),
                Tab::Agent => self.ui_agent(ui),
            }
        });

        self.ui_login(&ctx);
    }
}

impl App {
    /// Menú lateral: las pantallas de uso diario arriba; lo poco usado en «Avanzado».
    fn ui_sidebar(&mut self, root: &mut egui::Ui) {
        let p = pal();
        let frame = egui::Frame::new().fill(p.side).inner_margin(egui::Margin::symmetric(10, 16));
        egui::Panel::left("menu").resizable(false).exact_size(208.0).frame(frame).show(root, |ui| {
            // Solo para el número de Problemas: basta releer de vez en cuando.
            self.refresh_overview(ui, std::time::Duration::from_secs(30));
            let problems = self.overview_cache.as_ref().map_or(0, |(_, o)| o.duplicated_boxes + o.misnamed);
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.label(theme::bold("DESD Extractor", 15.0));
            });
            ui.add_space(12.0);
            for (label, tab, badge) in [
                ("Inicio", Tab::Home, 0),
                ("Subir a Azure", Tab::Azure, 0),
                ("Problemas", Tab::Anomalies, problems),
                ("Agente", Tab::Wizard, 0),
                ("Ajustes", Tab::Config, 0),
            ] {
                let selected = self.tab == tab || (tab == Tab::Wizard && self.tab == Tab::Agent);
                if theme::nav_item(ui, label, selected, badge).clicked() {
                    if tab == Tab::Anomalies {
                        self.anoms_dirty = true;
                    }
                    self.tab = tab;
                }
            }
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.weak(format!("Versión {}", update::CURRENT_VERSION));
                ui.add_space(6.0);
                let mut dark = theme::is_dark();
                if theme::segmented(ui, &mut dark, &[(false, "☀ Claro"), (true, "🌙 Oscuro")]) {
                    theme::choose(ui.ctx(), dark);
                }
                ui.add_space(8.0);
                let advanced = [
                    (Tab::Scan, "Escaneo"),
                    (Tab::Trace, "Traza"),
                    (Tab::Review, "Revisión de result_status (ANTES → DESPUÉS)"),
                    (Tab::Apply, "Aplicar"),
                    (Tab::History, "Historial"),
                ];
                let current = advanced.iter().find(|a| a.0 == self.tab).map_or("Avanzado", |a| if a.0 == Tab::Review { "Revisión" } else { a.1 });
                ui.menu_button(format!("{current}  ›"), |ui| {
                    for (t, label) in advanced {
                        if ui.selectable_value(&mut self.tab, t, label).clicked() {
                            ui.close();
                        }
                    }
                });
            });
        });
    }
}
