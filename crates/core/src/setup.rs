//! Instalación guiada del agente para el usuario actual, sin administrador: copia el programa a una
//! carpeta fija, escribe la configuración del agente y crea la tarea programada que lo mantiene corriendo.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};

use crate::config::{agent_config_path, Config};
use crate::update::{agent_service_installed, EXE_NAMES};

pub const TASK_NAME: &str = "DESD Extractor - Agente";
const NO_WINDOW: u32 = 0x0800_0000;

/// Carpeta fija donde queda instalado el programa (por usuario; no requiere administrador).
pub fn install_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join("Programs").join("DESD-Extractor")
}

/// Ejecuta un script fijo de PowerShell. Los datos variables van por variables de entorno, nunca en el texto.
fn powershell(script: &str, envs: &[(&str, &str)]) -> Result<String> {
    let full = format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; $ErrorActionPreference='Stop'; {script}");
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &full])
        .envs(envs.iter().copied())
        .creation_flags(NO_WINDOW)
        .output()
        .context("no se pudo ejecutar PowerShell")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("{}", err.lines().find(|l| !l.trim().is_empty()).unwrap_or("PowerShell terminó con error").trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn task_installed() -> bool {
    Command::new("schtasks")
        .args(["/Query", "/TN", TASK_NAME])
        .creation_flags(NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Detiene la tarea y los `desd-agent.exe` de este usuario (para poder reemplazar el ejecutable).
pub fn stop_agent() -> Result<()> {
    powershell(
        "if (Get-ScheduledTask -TaskName $env:DESD_TASK -ErrorAction SilentlyContinue) { Stop-ScheduledTask -TaskName $env:DESD_TASK }; \
         Get-Process -Name 'desd-agent' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue; \
         Start-Sleep -Milliseconds 800",
        &[("DESD_TASK", TASK_NAME)],
    )
    .map(|_| ())
}

/// Quita el servicio de Windows si quedó instalado (pide permiso de administrador en pantalla).
pub fn remove_service(agent: &Path) -> Result<()> {
    if !agent_service_installed() {
        return Ok(());
    }
    powershell(
        "Start-Process -FilePath $env:DESD_AGENT -ArgumentList 'uninstall' -Verb RunAs -Wait",
        &[("DESD_AGENT", &agent.to_string_lossy())],
    )?;
    if agent_service_installed() {
        bail!("el servicio anterior sigue instalado");
    }
    Ok(())
}

/// Copia los tres ejecutables desde la carpeta de la aplicación en uso a [`install_dir`].
/// Devuelve la ruta del agente instalado.
pub fn copy_program(gui_exe: &Path) -> Result<PathBuf> {
    let src = gui_exe.parent().ok_or_else(|| anyhow!("ruta del programa inválida"))?;
    let dst = install_dir();
    std::fs::create_dir_all(&dst).with_context(|| format!("creando {}", dst.display()))?;
    for name in EXE_NAMES {
        let is_gui = name.eq_ignore_ascii_case("DESD-Extractor.exe");
        let from = if is_gui { gui_exe.to_path_buf() } else { src.join(name) };
        let to = dst.join(name);
        if same_file(&from, &to) {
            continue;
        }
        if !from.exists() {
            if name.eq_ignore_ascii_case("desd-agent.exe") {
                bail!("falta desd-agent.exe junto a la aplicación ({}); extrae el .zip completo", src.display());
            }
            continue;
        }
        // Un .exe en uso no se puede sobrescribir, pero sí renombrar.
        if to.exists() && std::fs::copy(&from, &to).is_err() {
            let old = to.with_extension("exe.old");
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&to, &old).with_context(|| format!("apartando {}", to.display()))?;
        }
        std::fs::copy(&from, &to).with_context(|| format!("copiando {name} a {}", dst.display()))?;
    }
    Ok(dst.join("desd-agent.exe"))
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

/// Escribe la configuración que lee el agente (sin claves).
pub fn write_agent_config(cfg: &Config) -> Result<PathBuf> {
    let dest = agent_config_path();
    let mut agent = cfg.for_agent();
    // La sección [azure] se administra desde la pestaña Azure: reinstalar no la pisa.
    if let Ok(true) = dest.try_exists() {
        agent.azure = Config::load(&dest)?.azure;
    }
    agent.save(&dest).with_context(|| format!("no se pudo escribir {}", dest.display()))?;
    Ok(dest)
}

/// Crea (o reemplaza) la tarea: al iniciar sesión y cada `minutes`, despertando el equipo si está suspendido.
/// El agente queda residente y sin ventana; la repetición solo actúa si no está vivo.
pub fn register_task(agent: &Path, minutes: u64) -> Result<()> {
    let user = current_user()?;
    let minutes = minutes.clamp(1, 1440).to_string();
    let script = r#"
$exe = $env:DESD_AGENT.Replace("'", "''")
$cmd = "& '$exe' run; exit `$LASTEXITCODE"
$action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument "-NoProfile -WindowStyle Hidden -Command `"$cmd`"" -WorkingDirectory (Split-Path $env:DESD_AGENT)
$trigger = @(
  New-ScheduledTaskTrigger -AtLogOn -User $env:DESD_USER
  New-ScheduledTaskTrigger -Once -At (Get-Date).AddMinutes([int]$env:DESD_MIN) -RepetitionInterval (New-TimeSpan -Minutes ([int]$env:DESD_MIN))
)
$principal = New-ScheduledTaskPrincipal -UserId $env:DESD_USER -LogonType Interactive -RunLevel Limited
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew -WakeToRun -StartWhenAvailable
Register-ScheduledTask -TaskName $env:DESD_TASK -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
Start-ScheduledTask -TaskName $env:DESD_TASK
"#;
    powershell(script, &[("DESD_AGENT", &agent.to_string_lossy()), ("DESD_USER", &user), ("DESD_MIN", &minutes), ("DESD_TASK", TASK_NAME)]).map(|_| ())
}

pub fn uninstall_task() -> Result<()> {
    stop_agent()?;
    powershell("Unregister-ScheduledTask -TaskName $env:DESD_TASK -Confirm:$false -ErrorAction SilentlyContinue", &[("DESD_TASK", TASK_NAME)]).map(|_| ())
}

/// Reinicia la tarea para que el agente tome un ejecutable recién actualizado.
pub fn restart_agent() -> Result<()> {
    if !task_installed() {
        return Ok(());
    }
    stop_agent()?;
    powershell("Start-ScheduledTask -TaskName $env:DESD_TASK", &[("DESD_TASK", TASK_NAME)]).map(|_| ())
}

fn current_user() -> Result<String> {
    let user = std::env::var("USERNAME").context("no se pudo leer el usuario actual")?;
    Ok(match std::env::var("USERDOMAIN") {
        Ok(d) if !d.is_empty() => format!(r"{d}\{user}"),
        _ => user,
    })
}

/// Accesos directos en el escritorio y en el menú Inicio hacia la copia instalada.
pub fn create_shortcuts() -> Result<()> {
    let target = install_dir().join("DESD-Extractor.exe");
    powershell(
        "$s = New-Object -ComObject WScript.Shell; \
         foreach ($d in @([Environment]::GetFolderPath('Desktop'), [Environment]::GetFolderPath('Programs'))) { \
           $l = $s.CreateShortcut((Join-Path $d 'DESD Extractor.lnk')); $l.TargetPath = $env:DESD_TARGET; \
           $l.WorkingDirectory = Split-Path $env:DESD_TARGET; $l.Save() }",
        &[("DESD_TARGET", &target.to_string_lossy())],
    )
    .map(|_| ())
}

/// No suspender ni hibernar mientras el equipo esté enchufado (la pantalla sí puede apagarse).
pub fn keep_awake() -> Result<()> {
    for setting in ["standby-timeout-ac", "hibernate-timeout-ac"] {
        let out = Command::new("powercfg").args(["/change", setting, "0"]).creation_flags(NO_WINDOW).output()?;
        if !out.status.success() {
            bail!("Windows no permitió cambiar el plan de energía ({setting})");
        }
    }
    Ok(())
}

/// Nombre de servidor de una ruta como `\\servidor` o `\\servidor\recurso`.
pub fn server_name(host: &str) -> String {
    host.trim().trim_start_matches(['\\', '/']).split(['\\', '/']).next().unwrap_or("").to_string()
}

/// Guarda usuario y clave del NAS como credencial de Windows (lo mismo que `cmdkey /add`).
pub fn save_nas_credential(host: &str, user: &str, password: &str) -> Result<()> {
    use windows_sys::Win32::Security::Credentials::{CredWriteW, CREDENTIALW, CRED_PERSIST_ENTERPRISE, CRED_TYPE_DOMAIN_PASSWORD};
    let server = server_name(host);
    if server.is_empty() || user.trim().is_empty() || password.is_empty() {
        bail!("faltan el servidor, el usuario o la clave del NAS");
    }
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let mut target = wide(&server);
    let mut name = wide(user.trim());
    let mut blob: Vec<u8> = password.encode_utf16().flat_map(u16::to_le_bytes).collect();
    // SAFETY: estructura inicializada a cero y punteros a buffers vivos durante la llamada.
    let ok = unsafe {
        let mut c: CREDENTIALW = std::mem::zeroed();
        c.Type = CRED_TYPE_DOMAIN_PASSWORD;
        c.TargetName = target.as_mut_ptr();
        c.UserName = name.as_mut_ptr();
        c.CredentialBlob = blob.as_mut_ptr();
        c.CredentialBlobSize = blob.len() as u32;
        c.Persist = CRED_PERSIST_ENTERPRISE;
        CredWriteW(&c, 0)
    };
    if ok == 0 {
        bail!("Windows no guardó la credencial: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

/// `true` si Windows tiene una credencial guardada para el servidor.
pub fn has_nas_credential(host: &str) -> bool {
    use windows_sys::Win32::Security::Credentials::{CredFree, CredReadW, CREDENTIALW, CRED_TYPE_DOMAIN_PASSWORD};
    let target: Vec<u16> = server_name(host).encode_utf16().chain(Some(0)).collect();
    let mut out: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: `target` termina en NUL; el buffer devuelto se libera con CredFree.
    unsafe {
        let ok = CredReadW(target.as_ptr(), CRED_TYPE_DOMAIN_PASSWORD, 0, &mut out) != 0;
        if ok {
            CredFree(out as *const _);
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nombre_de_servidor() {
        assert_eq!(server_name(r"\\srv01"), "srv01");
        assert_eq!(server_name(r" \\srv01\recurso "), "srv01");
        assert_eq!(server_name("srv01"), "srv01");
        assert_eq!(server_name(""), "");
    }
}
