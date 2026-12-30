//! `desd-agent`: agente residente que mantiene al día las tablas NAS_BOX / NAS_FILE de SQL Server.
//! Corre como servicio de Windows (`install`) o en una consola (`run`).

mod agent;
mod uploader;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use desd_core::config::{agent_config_path, agent_dir, Config};
use desd_core::cred;
use desd_core::store::Store;
use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode, ServiceInfo, ServiceStartType, ServiceState, ServiceStatus,
    ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

const SERVICE_NAME: &str = "DESDExtractorAgent";

#[derive(Parser)]
#[command(name = "desd-agent", version, about = "Agente que sube a SQL Server las cajas y PDFs del NAS (NAS_BOX / NAS_FILE)")]
struct Cli {
    /// Configuración (por defecto `%ProgramData%\desd-extractor\config.toml`).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Ejecuta el agente en esta consola (Ctrl+C para detenerlo).
    Run {
        /// Hace un solo ciclo y termina.
        #[arg(long)]
        once: bool,
    },
    /// Punto de entrada del servicio (lo invoca Windows; no se usa a mano).
    Service,
    /// Registra el servicio de Windows (requiere administrador). Sin `--account` corre como LocalSystem.
    Install {
        /// Cuenta de Windows con acceso a los recursos del NAS, p. ej. `DOMINIO\svc-desd`. La clave se pide por consola.
        #[arg(long)]
        account: Option<String>,
    },
    /// Detiene y elimina el servicio (requiere administrador).
    Uninstall,
    /// Estado del servicio y del último ciclo.
    Status,
    /// Guarda la clave del usuario SQL (`sql.user`) en el Credential Manager de ESTA cuenta.
    SetCredential {
        /// Lee la clave de la entrada estándar en lugar de pedirla.
        #[arg(long)]
        stdin: bool,
    },
    /// Borra la clave guardada.
    ClearCredential,
    /// Copia una configuración (p. ej. la de la interfaz) como configuración del agente.
    Init {
        #[arg(long)]
        from: PathBuf,
    },
    /// Olvida lo ya subido: el siguiente ciclo vuelve a subir todo (úsalo si se recrearon las tablas NAS).
    ResetSync,
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let cli = Cli::parse();
    let cfg_path = cli.config.unwrap_or_else(agent_config_path);
    match cli.cmd {
        Cmd::Run { once } => {
            agent::init_log(true);
            let _lock = single_instance()?;
            let stop = Arc::new(AtomicBool::new(false));
            let s = stop.clone();
            ctrlc::set_handler(move || s.store(true, Ordering::Relaxed)).context("instalando Ctrl+C")?;
            agent::run_loop(&cfg_path, stop, once)
        }
        Cmd::Service => {
            service_dispatcher::start(SERVICE_NAME, ffi_service_main).context("este modo solo lo inicia el Administrador de servicios de Windows")
        }
        Cmd::Install { account } => install(account),
        Cmd::Uninstall => uninstall(),
        Cmd::Status => status(&cfg_path),
        Cmd::SetCredential { stdin } => {
            let cfg = Config::load(&cfg_path)?;
            if cfg.sql.user.trim().is_empty() {
                bail!("falta `sql.user` en {}", cfg_path.display());
            }
            let password = if stdin {
                let mut s = String::new();
                std::io::stdin().read_line(&mut s)?;
                s.trim_end_matches(['\r', '\n']).to_string()
            } else {
                rpassword::prompt_password(format!("Clave SQL de «{}»: ", cfg.sql.user))?
            };
            if password.is_empty() {
                bail!("clave vacía");
            }
            cred::store(&cfg.sql.user, &password)?;
            println!("Clave guardada en el Credential Manager para «{}» (cuenta de Windows actual).", cfg.sql.user);
            Ok(())
        }
        Cmd::ClearCredential => {
            let cfg = Config::load(&cfg_path)?;
            cred::delete(&cfg.sql.user)?;
            println!("Clave borrada.");
            Ok(())
        }
        Cmd::Init { from } => {
            let cfg = Config::load(&from)?;
            let dest = desd_core::setup::write_agent_config(&cfg)?;
            println!("Configuración del agente escrita en {} (SQLite: {}). No contiene claves.", dest.display(), desd_core::config::agent_sqlite_path().display());
            Ok(())
        }
        Cmd::ResetSync => {
            let cfg = Config::load(&cfg_path)?;
            let mut store = Store::open(std::path::Path::new(&cfg.sqlite_path))?;
            store.nas_reset_sync_state()?;
            println!("Estado de sincronización borrado; el próximo ciclo subirá todo.");
            Ok(())
        }
    }
}

// ───────────────────────── instancia única ─────────────────────────

struct InstanceLock(#[allow(dead_code)] isize);

fn single_instance() -> Result<InstanceLock> {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name: Vec<u16> = "Global\\DESDExtractorAgent".encode_utf16().chain(Some(0)).collect();
    // SAFETY: llamada FFI con un nombre terminado en NUL; el handle vive hasta que termina el proceso.
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if h.is_null() {
            bail!("no se pudo crear el mutex de instancia única");
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            bail!("ya hay un agente en ejecución (servicio o consola)");
        }
        Ok(InstanceLock(h as isize))
    }
}

// ───────────────────────── servicio de Windows ─────────────────────────

define_windows_service!(ffi_service_main, service_main);

fn service_main(_args: Vec<OsString>) {
    if let Err(e) = service_run() {
        agent::log("ERROR", format!("servicio: {e:#}"));
    }
}

fn service_run() -> Result<()> {
    agent::init_log(false);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_h = stop.clone();
    let handle = service_control_handler::register(SERVICE_NAME, move |ev| match ev {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            stop_h.store(true, Ordering::Relaxed);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    let set = |state: ServiceState, accept: ServiceControlAccept, code: u32| {
        handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: ServiceExitCode::Win32(code),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        })
    };
    let _lock = match single_instance() {
        Ok(l) => l,
        Err(e) => {
            set(ServiceState::Stopped, ServiceControlAccept::empty(), 1)?;
            return Err(e);
        }
    };
    set(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN, 0)?;
    let result = agent::run_loop(&agent_config_path(), stop, false);
    set(ServiceState::Stopped, ServiceControlAccept::empty(), if result.is_ok() { 0 } else { 1 })?;
    result
}

fn install(account: Option<String>) -> Result<()> {
    let password = match &account {
        Some(a) => Some(rpassword::prompt_password(format!("Clave de la cuenta de Windows «{a}»: "))?),
        None => None,
    };
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CREATE_SERVICE).context("abriendo el Administrador de servicios (¿administrador?)")?;
    let info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from("DESD Extractor - Agente NAS"),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: std::env::current_exe()?,
        launch_arguments: vec![OsString::from("service")],
        dependencies: vec![],
        account_name: account.map(OsString::from),
        account_password: password.map(OsString::from),
    };
    let svc = manager.create_service(&info, ServiceAccess::CHANGE_CONFIG).context("creando el servicio")?;
    svc.set_description("Revisa periódicamente las cajas y PDFs del NAS y actualiza NAS_BOX / NAS_FILE en SQL Server.")?;
    std::fs::create_dir_all(agent_dir())?;
    println!("Servicio «{SERVICE_NAME}» instalado (inicio automático). Inícialo con: sc start {SERVICE_NAME}");
    println!("Configuración: {}  ·  registros: {}", agent_config_path().display(), agent::logs_dir().display());
    Ok(())
}

fn uninstall() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let svc = manager
        .open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE)
        .context("abriendo el servicio (¿no está instalado o falta administrador?)")?;
    if svc.query_status()?.current_state != ServiceState::Stopped {
        let _ = svc.stop();
        for _ in 0..30 {
            if svc.query_status()?.current_state == ServiceState::Stopped {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    svc.delete()?;
    println!("Servicio «{SERVICE_NAME}» eliminado.");
    Ok(())
}

fn service_state() -> String {
    let Ok(manager) = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT) else {
        return "desconocido".into();
    };
    match manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS) {
        Ok(s) => match s.query_status().map(|st| st.current_state) {
            Ok(ServiceState::Running) => "en ejecución",
            Ok(ServiceState::Stopped) => "detenido",
            Ok(ServiceState::StartPending) => "iniciando",
            Ok(ServiceState::StopPending) => "deteniéndose",
            Ok(_) => "otro estado",
            Err(_) => "desconocido",
        }
        .into(),
        Err(_) => "no instalado".into(),
    }
}

fn status(cfg_path: &std::path::Path) -> Result<()> {
    println!("Servicio {SERVICE_NAME}: {}", service_state());
    println!("Configuración: {} ({})", cfg_path.display(), if cfg_path.exists() { "existe" } else { "NO existe: usa `desd-agent init --from <config.toml>`" });
    match std::fs::read_to_string(agent::status_path()) {
        Ok(t) => println!("Último estado:\n{t}"),
        Err(_) => println!("Aún no hay estado del agente ({}).", agent::status_path().display()),
    }
    Ok(())
}
