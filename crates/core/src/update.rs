//! Auto-actualización desde las versiones (releases) de GitHub.
//!
//! - Se consulta `releases/latest` del repositorio público (sin token).
//! - Cada paquete `.zip` viene con una firma ed25519 (`.zip.sig`); solo se instala si la firma es válida
//!   con la clave pública incrustada en el programa. Un paquete alterado o firmado por otro se rechaza.
//! - La aplicación se reemplaza a sí misma (renombra el `.exe` en uso a `.exe.old` y coloca el nuevo) y deja
//!   el paquete firmado en `%ProgramData%\desd-extractor\update\pending`, donde el agente lo recoge, lo verifica
//!   de nuevo y se reemplaza solo.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use semver::Version;

pub use crate::update_key::PUBLIC_KEY;

/// Versión del programa en ejecución.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Repositorio por defecto (público).
pub const DEFAULT_REPO: &str = "Dikariosaki/desd-extractor";
/// Ejecutables que contiene el paquete y que se reemplazan.
pub const EXE_NAMES: [&str; 3] = ["DESD-Extractor.exe", "desd-extractor-cli.exe", "desd-agent.exe"];
const MAX_ZIP_BYTES: u64 = 200 * 1024 * 1024;

/// Una versión publicada.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub tag: String,
    pub notes: String,
    pub page_url: String,
    pub zip_name: String,
    pub zip_url: String,
    pub sig_url: String,
}

/// De dónde salen las versiones (GitHub en producción; un doble en las pruebas).
pub trait ReleaseSource {
    fn latest(&self) -> Result<Option<Release>>;
    fn download(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>>;
}

pub fn current_version() -> Version {
    Version::parse(CURRENT_VERSION).expect("la versión del paquete es semver")
}

pub fn parse_tag(tag: &str) -> Result<Version> {
    Version::parse(tag.trim().trim_start_matches(['v', 'V'])).with_context(|| format!("etiqueta de versión no válida: {tag}"))
}

/// ¿Hay una versión más nueva que `current`?
pub fn newer(src: &dyn ReleaseSource, current: &Version) -> Result<Option<Release>> {
    Ok(src.latest()?.filter(|r| &r.version > current))
}

// ───────────────────────── firma ─────────────────────────

pub fn verify(zip: &[u8], sig: &[u8], key: &VerifyingKey) -> Result<()> {
    let sig: [u8; 64] = sig.try_into().map_err(|_| anyhow::anyhow!("la firma debe medir 64 bytes (mide {})", sig.len()))?;
    key.verify(zip, &Signature::from_bytes(&sig)).map_err(|_| anyhow::anyhow!("firma no válida: el paquete está alterado o no es de los autores"))
}

pub fn public_key() -> Result<VerifyingKey> {
    VerifyingKey::from_bytes(&PUBLIC_KEY).context("clave pública de actualizaciones inválida")
}

/// Firma `data` (lo usa la herramienta de publicación).
pub fn sign(data: &[u8], secret: &[u8; 32]) -> [u8; 64] {
    SigningKey::from_bytes(secret).sign(data).to_bytes()
}

pub fn public_key_of(secret: &[u8; 32]) -> [u8; 32] {
    SigningKey::from_bytes(secret).verifying_key().to_bytes()
}

// ───────────────────────── paquete ─────────────────────────

/// Descarga el paquete de `rel` y verifica su firma. Devuelve `(zip, firma)`.
pub fn fetch_verified(src: &dyn ReleaseSource, rel: &Release, key: &VerifyingKey) -> Result<(Vec<u8>, Vec<u8>)> {
    let zip = src.download(&rel.zip_url, MAX_ZIP_BYTES).with_context(|| format!("descargando {}", rel.zip_name))?;
    let sig = src.download(&rel.sig_url, 4096).context("descargando la firma")?;
    verify(&zip, &sig, key)?;
    let v = package_version(&zip)?;
    if v != rel.version {
        bail!("el paquete dice ser la versión {v}, pero la publicación es la {}", rel.version);
    }
    Ok((zip, sig))
}

/// Versión que declara el paquete (`VERSION.txt` dentro del zip; va firmada junto con el resto).
pub fn package_version(zip: &[u8]) -> Result<Version> {
    let mut ar = zip::ZipArchive::new(std::io::Cursor::new(zip)).context("el paquete no es un zip válido")?;
    for i in 0..ar.len() {
        let f = ar.by_index(i)?;
        let n = f.name().map(|c| c.into_owned()).unwrap_or_default();
        if entry_name(&n) == "VERSION.txt" {
            let mut s = String::new();
            f.take(64).read_to_string(&mut s)?;
            return parse_tag(&s);
        }
    }
    bail!("el paquete no trae VERSION.txt")
}

fn entry_name(name: &str) -> String {
    name.rsplit(['/', '\\']).next().unwrap_or(name).to_string()
}

/// Extrae del zip los ejecutables pedidos (sin importar la carpeta que los contenga) a `dest`.
/// Solo se aceptan nombres de la lista: nunca se usan rutas del zip.
pub fn extract_exes(zip: &[u8], dest: &Path, names: &[&str]) -> Result<Vec<PathBuf>> {
    std::fs::create_dir_all(dest)?;
    let mut ar = zip::ZipArchive::new(std::io::Cursor::new(zip)).context("el paquete no es un zip válido")?;
    let mut out = Vec::new();
    for i in 0..ar.len() {
        let mut f = ar.by_index(i)?;
        if f.is_dir() {
            continue;
        }
        let name = entry_name(&f.name().map(|c| c.into_owned()).unwrap_or_default());
        if let Some(n) = names.iter().find(|n| n.eq_ignore_ascii_case(&name)) {
            let p = dest.join(n);
            let mut o = std::fs::File::create(&p).with_context(|| format!("creando {}", p.display()))?;
            std::io::copy(&mut f, &mut o)?;
            out.push(p);
        }
    }
    Ok(out)
}

/// Reemplaza `target` por `new`: el `.exe` en uso se renombra a `.old` (Windows lo permite) y se copia el nuevo.
/// Si algo falla, deja todo como estaba.
pub fn replace_exe(target: &Path, new: &Path) -> Result<()> {
    let mut old = target.as_os_str().to_owned();
    old.push(".old");
    let old = PathBuf::from(old);
    let _ = std::fs::remove_file(&old);
    let had = target.exists();
    if had {
        std::fs::rename(target, &old).with_context(|| format!("no se pudo apartar {} (¿falta permiso de modificación en la carpeta?)", target.display()))?;
    }
    if let Err(e) = std::fs::copy(new, target) {
        if had {
            let _ = std::fs::remove_file(target);
            let _ = std::fs::rename(&old, target);
        }
        return Err(e).with_context(|| format!("copiando el nuevo {}", target.display()));
    }
    Ok(())
}

// ───────────────────────── entrega al agente ─────────────────────────

pub fn pending_dir() -> PathBuf {
    crate::config::agent_dir().join("update").join("pending")
}

/// Deja el paquete verificado donde el agente lo recoge.
pub fn stage_for_agent(zip: &[u8], sig: &[u8]) -> Result<()> {
    stage_in(&pending_dir(), zip, sig)
}

fn stage_in(dir: &Path, zip: &[u8], sig: &[u8]) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    // Primero el zip y al final la firma: el agente solo mira paquetes con ambos.
    let _ = std::fs::remove_file(dir.join("pkg.sig"));
    std::fs::write(dir.join("pkg.zip"), zip)?;
    std::fs::write(dir.join("pkg.sig"), sig)?;
    Ok(())
}

/// Si hay un paquete pendiente con firma válida y versión mayor que `current`, devuelve `(versión, zip)`.
/// Un paquete inválido o viejo se descarta (se borra) para no reintentarlo.
pub fn pending_package(dir: &Path, current: &Version, key: &VerifyingKey) -> Result<Option<(Version, Vec<u8>)>> {
    let (zp, sp) = (dir.join("pkg.zip"), dir.join("pkg.sig"));
    if !zp.exists() || !sp.exists() {
        return Ok(None);
    }
    let discard = || {
        let _ = std::fs::remove_file(&zp);
        let _ = std::fs::remove_file(&sp);
    };
    let (zip, sig) = (std::fs::read(&zp)?, std::fs::read(&sp)?);
    if let Err(e) = verify(&zip, &sig, key) {
        discard();
        return Err(e.context("paquete de actualización descartado"));
    }
    let v = package_version(&zip)?;
    if &v <= current {
        discard();
        return Ok(None);
    }
    Ok(Some((v, zip)))
}

/// Para el agente: instala un paquete pendiente sobre `own_exe`. Devuelve la versión instalada.
pub fn apply_pending_for_agent(own_exe: &Path, current: &Version) -> Result<Option<Version>> {
    apply_pending_in(&pending_dir(), own_exe, current, &public_key()?)
}

fn apply_pending_in(dir: &Path, own_exe: &Path, current: &Version, key: &VerifyingKey) -> Result<Option<Version>> {
    let Some((v, zip)) = pending_package(dir, current, key)? else { return Ok(None) };
    let tmp = dir.join(format!("x{v}"));
    let files = extract_exes(&zip, &tmp, &["desd-agent.exe"])?;
    let new = files.first().context("el paquete no trae desd-agent.exe")?;
    let r = replace_exe(own_exe, new);
    let _ = std::fs::remove_dir_all(&tmp);
    r?;
    let _ = std::fs::remove_file(dir.join("pkg.zip"));
    let _ = std::fs::remove_file(dir.join("pkg.sig"));
    Ok(Some(v))
}

// ───────────────────────── instalación desde la app / CLI ─────────────────────────

/// Resultado de instalar una versión desde la app o el CLI.
#[derive(Debug, Clone)]
pub struct Installed {
    pub version: Version,
    /// Nuevo `.exe` principal en su sitio (para relanzarlo).
    pub relaunch: PathBuf,
    pub notes: Vec<String>,
}

/// Descarga, verifica e instala `rel`: reemplaza el ejecutable en uso y los hermanos de su carpeta, y deja el
/// paquete para el agente. `agent_service_installed`: si el agente corre como servicio, él mismo se reemplaza al
/// recoger el paquete; si no, se reemplaza `desd-agent.exe` directamente.
pub fn install(src: &dyn ReleaseSource, rel: &Release, own_exe: &Path, agent_service_installed: bool) -> Result<Installed> {
    install_with(src, rel, own_exe, agent_service_installed, &public_key()?, &crate::config::default_dir().join("update"), &pending_dir())
}

fn install_with(src: &dyn ReleaseSource, rel: &Release, own_exe: &Path, agent_service: bool, key: &VerifyingKey, work: &Path, pending: &Path) -> Result<Installed> {
    let (zip, sig) = fetch_verified(src, rel, key)?;
    let mut notes = Vec::new();
    let dir = own_exe.parent().context("ruta del ejecutable sin carpeta")?;
    let own_name = own_exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();

    let tmp = work.join(format!("v{}", rel.version));
    let _ = std::fs::remove_dir_all(&tmp);
    let files = extract_exes(&zip, &tmp, &EXE_NAMES)?;
    let find = |n: &str| files.iter().find(|p| p.file_name().is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(n)));

    // 1) El ejecutable que se está usando.
    let Some(new_self) = find(&own_name) else { bail!("el paquete no trae {own_name}") };
    replace_exe(own_exe, new_self)?;
    // 2) Hermanos en la misma carpeta (el CLI; el agente solo si no corre como servicio).
    for n in EXE_NAMES {
        if n.eq_ignore_ascii_case(&own_name) {
            continue;
        }
        let target = dir.join(n);
        if !target.exists() {
            continue;
        }
        if n.eq_ignore_ascii_case("desd-agent.exe") && agent_service {
            continue;
        }
        if let Some(new) = find(n) {
            match replace_exe(&target, new) {
                Ok(()) => notes.push(format!("{n} actualizado")),
                Err(e) => notes.push(format!("{n} no se pudo actualizar: {e:#}")),
            }
        }
    }
    // 3) El agente (servicio) recoge el paquete firmado y se reemplaza solo.
    if agent_service {
        match stage_in(pending, &zip, &sig) {
            Ok(()) => notes.push("el agente se actualizará solo en su próximo ciclo".into()),
            Err(e) => notes.push(format!("no se pudo dejar el paquete para el agente: {e:#}")),
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(Installed { version: rel.version.clone(), relaunch: own_exe.to_path_buf(), notes })
}

/// ¿Está registrado el servicio de Windows del agente?
pub fn agent_service_installed() -> bool {
    let mut cmd = std::process::Command::new("sc");
    cmd.args(["query", "DESDExtractorAgent"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // sin ventana de consola
    }
    match cmd.output() {
        Ok(o) => o.status.success() && !String::from_utf8_lossy(&o.stdout).contains("1060"),
        Err(_) => false,
    }
}

// ───────────────────────── GitHub ─────────────────────────

/// Versiones publicadas en un repositorio público de GitHub (sin token).
pub struct GitHub {
    repo: String,
    agent: ureq::Agent,
}

impl GitHub {
    pub fn new(repo: &str) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(120))).build().into();
        Self { repo: repo.trim().trim_matches('/').to_string(), agent }
    }

    fn base_ok(&self, url: &str) -> bool {
        url.starts_with(&format!("https://github.com/{}/releases/download/", self.repo))
    }
}

impl ReleaseSource for GitHub {
    fn latest(&self) -> Result<Option<Release>> {
        if self.repo.is_empty() || !self.repo.contains('/') {
            bail!("repositorio no válido: «{}» (usa dueño/nombre)", self.repo);
        }
        let url = format!("https://api.github.com/repos/{}/releases/latest", self.repo);
        let mut resp = match self
            .agent
            .get(&url)
            .header("User-Agent", format!("desd-extractor/{CURRENT_VERSION}"))
            .header("Accept", "application/vnd.github+json")
            .call()
        {
            Ok(r) => r,
            Err(ureq::Error::StatusCode(404)) => return Ok(None), // todavía no hay ninguna versión publicada
            Err(e) => return Err(anyhow::Error::new(e).context(format!("consultando {url}"))),
        };
        let j: serde_json::Value = resp.body_mut().read_json().context("respuesta de GitHub ilegible")?;
        parse_release(&j, &self.repo).map(Some)
    }

    fn download(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>> {
        if !self.base_ok(url) {
            bail!("URL de descarga fuera del repositorio: {url}");
        }
        let mut resp = self.agent.get(url).header("User-Agent", format!("desd-extractor/{CURRENT_VERSION}")).call().with_context(|| format!("descargando {url}"))?;
        Ok(resp.body_mut().with_config().limit(max_bytes).read_to_vec()?)
    }
}

/// Interpreta la respuesta de `releases/latest`.
pub fn parse_release(j: &serde_json::Value, repo: &str) -> Result<Release> {
    let tag = j["tag_name"].as_str().context("la publicación no trae tag_name")?.to_string();
    let version = parse_tag(&tag)?;
    let assets = j["assets"].as_array().cloned().unwrap_or_default();
    let asset = |pred: &dyn Fn(&str) -> bool| {
        assets.iter().find_map(|a| {
            let n = a["name"].as_str()?;
            pred(n).then(|| (n.to_string(), a["browser_download_url"].as_str().unwrap_or_default().to_string()))
        })
    };
    let (zip_name, zip_url) = asset(&|n| n.starts_with("DESD-Extractor-win64") && n.ends_with(".zip")).context("la publicación no trae el paquete DESD-Extractor-win64*.zip")?;
    let (_, sig_url) = asset(&|n| n == format!("{zip_name}.sig")).context("la publicación no trae la firma (.zip.sig)")?;
    Ok(Release {
        version,
        page_url: j["html_url"].as_str().map(str::to_string).unwrap_or_else(|| format!("https://github.com/{repo}/releases/tag/{tag}")),
        tag,
        notes: j["body"].as_str().unwrap_or_default().to_string(),
        zip_name,
        zip_url,
        sig_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;

    const SEED: [u8; 32] = [7; 32];

    fn key() -> VerifyingKey {
        VerifyingKey::from_bytes(&public_key_of(&SEED)).unwrap()
    }

    fn make_zip(version: &str, exes: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            let o = zip::write::SimpleFileOptions::default();
            w.start_file("DESD-Extractor/VERSION.txt", o).unwrap();
            w.write_all(version.as_bytes()).unwrap();
            for (n, data) in exes {
                w.start_file(format!("DESD-Extractor/{n}"), o).unwrap();
                w.write_all(data).unwrap();
            }
            w.finish().unwrap();
        }
        buf.into_inner()
    }

    struct Fake {
        latest: Option<Release>,
        files: HashMap<String, Vec<u8>>,
    }

    impl ReleaseSource for Fake {
        fn latest(&self) -> Result<Option<Release>> {
            Ok(self.latest.clone())
        }
        fn download(&self, url: &str, _max: u64) -> Result<Vec<u8>> {
            self.files.get(url).cloned().with_context(|| format!("sin {url}"))
        }
    }

    fn release(v: &str) -> Release {
        Release {
            version: Version::parse(v).unwrap(),
            tag: format!("v{v}"),
            notes: String::new(),
            page_url: String::new(),
            zip_name: format!("DESD-Extractor-win64-v{v}.zip"),
            zip_url: "zip".into(),
            sig_url: "sig".into(),
        }
    }

    fn fake(v: &str, zip: Vec<u8>, sig: Vec<u8>) -> Fake {
        Fake { latest: Some(release(v)), files: HashMap::from([("zip".to_string(), zip), ("sig".to_string(), sig)]) }
    }

    fn signed(v: &str, exes: &[(&str, &[u8])]) -> (Vec<u8>, Vec<u8>) {
        let z = make_zip(v, exes);
        let s = sign(&z, &SEED).to_vec();
        (z, s)
    }

    #[test]
    fn solo_avisa_de_versiones_mayores() {
        let (z, s) = signed("1.2.0", &[]);
        let f = fake("1.2.0", z, s);
        assert!(newer(&f, &Version::parse("1.1.9").unwrap()).unwrap().is_some());
        assert!(newer(&f, &Version::parse("1.2.0").unwrap()).unwrap().is_none());
        assert!(newer(&f, &Version::parse("2.0.0").unwrap()).unwrap().is_none());
        assert!(newer(&Fake { latest: None, files: HashMap::new() }, &Version::parse("0.1.0").unwrap()).unwrap().is_none());
        assert_eq!(parse_tag("v0.10.2").unwrap(), Version::new(0, 10, 2));
        assert!(parse_tag("beta").is_err());
    }

    #[test]
    fn firma_valida_alterada_y_de_otro() {
        let (z, s) = signed("1.2.0", &[("desd-agent.exe", b"nuevo")]);
        verify(&z, &s, &key()).unwrap();
        let mut z2 = z.clone();
        z2[z.len() / 2] ^= 1;
        assert!(verify(&z2, &s, &key()).is_err(), "paquete alterado");
        let otra = sign(&z, &[9; 32]).to_vec();
        assert!(verify(&z, &otra, &key()).is_err(), "firmado por otra clave");
        assert!(verify(&z, &s[..10], &key()).is_err(), "firma truncada");
    }

    #[test]
    fn descarga_rechaza_paquete_inconsistente() {
        let (z, s) = signed("1.2.0", &[]);
        assert!(fetch_verified(&fake("1.2.0", z.clone(), s.clone()), &release("1.2.0"), &key()).is_ok());
        // La publicación dice 1.3.0 pero el paquete firmado es el 1.2.0 (reenvío de un paquete viejo).
        assert!(fetch_verified(&fake("1.3.0", z, s), &release("1.3.0"), &key()).unwrap_err().to_string().contains("1.2.0"));
        // Sin firma válida no pasa.
        let (z, _) = signed("1.2.0", &[]);
        assert!(fetch_verified(&fake("1.2.0", z, vec![0; 64]), &release("1.2.0"), &key()).is_err());
    }

    #[test]
    fn extrae_solo_los_ejecutables_pedidos() {
        let z = make_zip("1.0.0", &[("DESD-Extractor.exe", b"gui"), ("desd-agent.exe", b"ag"), ("otro.dll", b"x")]);
        let d = tempfile::tempdir().unwrap();
        let f = extract_exes(&z, d.path(), &EXE_NAMES).unwrap();
        assert_eq!(f.len(), 2);
        assert_eq!(std::fs::read(d.path().join("desd-agent.exe")).unwrap(), b"ag");
        assert!(!d.path().join("otro.dll").exists());
    }

    #[test]
    fn reemplaza_el_exe_y_conserva_el_anterior() {
        let d = tempfile::tempdir().unwrap();
        let (t, n) = (d.path().join("app.exe"), d.path().join("nuevo.bin"));
        std::fs::write(&t, b"viejo").unwrap();
        std::fs::write(&n, b"nuevo").unwrap();
        replace_exe(&t, &n).unwrap();
        assert_eq!(std::fs::read(&t).unwrap(), b"nuevo");
        assert_eq!(std::fs::read(d.path().join("app.exe.old")).unwrap(), b"viejo");
        // Segunda actualización: el .old anterior se sustituye.
        std::fs::write(&n, b"mas nuevo").unwrap();
        replace_exe(&t, &n).unwrap();
        assert_eq!(std::fs::read(d.path().join("app.exe.old")).unwrap(), b"nuevo");
        // Si el nuevo no existe, no se pierde el actual.
        assert!(replace_exe(&t, &d.path().join("no_existe")).is_err());
        assert_eq!(std::fs::read(&t).unwrap(), b"mas nuevo");
    }

    #[test]
    fn instala_desde_la_app_y_entrega_al_agente() {
        let d = tempfile::tempdir().unwrap();
        let prog = d.path().join("prog");
        std::fs::create_dir_all(&prog).unwrap();
        std::fs::write(prog.join("DESD-Extractor.exe"), b"gui viejo").unwrap();
        std::fs::write(prog.join("desd-extractor-cli.exe"), b"cli viejo").unwrap();
        std::fs::write(prog.join("desd-agent.exe"), b"agente viejo").unwrap();
        let (z, s) = signed("1.2.0", &[("DESD-Extractor.exe", b"gui nuevo"), ("desd-extractor-cli.exe", b"cli nuevo"), ("desd-agent.exe", b"agente nuevo")]);
        let f = fake("1.2.0", z, s);
        let pending = d.path().join("pending");
        let r = install_with(&f, &release("1.2.0"), &prog.join("DESD-Extractor.exe"), true, &key(), &d.path().join("work"), &pending).unwrap();
        assert_eq!(r.version, Version::new(1, 2, 0));
        assert_eq!(std::fs::read(prog.join("DESD-Extractor.exe")).unwrap(), b"gui nuevo");
        assert_eq!(std::fs::read(prog.join("desd-extractor-cli.exe")).unwrap(), b"cli nuevo");
        assert_eq!(std::fs::read(prog.join("desd-agent.exe")).unwrap(), b"agente viejo", "con servicio, el agente se reemplaza a sí mismo");

        // El agente (versión 1.0.0) recoge el paquete, se reemplaza y descarta el paquete.
        let v = apply_pending_in(&pending, &prog.join("desd-agent.exe"), &Version::new(1, 0, 0), &key()).unwrap();
        assert_eq!(v, Some(Version::new(1, 2, 0)));
        assert_eq!(std::fs::read(prog.join("desd-agent.exe")).unwrap(), b"agente nuevo");
        assert_eq!(std::fs::read(prog.join("desd-agent.exe.old")).unwrap(), b"agente viejo");
        assert!(apply_pending_in(&pending, &prog.join("desd-agent.exe"), &Version::new(1, 0, 0), &key()).unwrap().is_none());
    }

    #[test]
    fn sin_servicio_se_reemplaza_el_agente_directamente() {
        let d = tempfile::tempdir().unwrap();
        let prog = d.path().join("prog");
        std::fs::create_dir_all(&prog).unwrap();
        std::fs::write(prog.join("DESD-Extractor.exe"), b"a").unwrap();
        std::fs::write(prog.join("desd-agent.exe"), b"b").unwrap();
        let (z, s) = signed("1.2.0", &[("DESD-Extractor.exe", b"A"), ("desd-agent.exe", b"B")]);
        install_with(&fake("1.2.0", z, s), &release("1.2.0"), &prog.join("DESD-Extractor.exe"), false, &key(), &d.path().join("w"), &d.path().join("p")).unwrap();
        assert_eq!(std::fs::read(prog.join("desd-agent.exe")).unwrap(), b"B");
        assert!(!d.path().join("p").exists(), "sin servicio no se deja paquete para el agente");
    }

    #[test]
    fn el_agente_descarta_paquetes_sin_firma_o_viejos() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("desd-agent.exe");
        std::fs::write(&exe, b"viejo").unwrap();
        let pending = d.path().join("pending");
        // Sin firma válida (cualquiera puede escribir en esa carpeta): se rechaza y se borra.
        let z = make_zip("9.9.9", &[("desd-agent.exe", b"malicioso")]);
        stage_in(&pending, &z, &[0u8; 64]).unwrap();
        assert!(apply_pending_in(&pending, &exe, &Version::new(1, 0, 0), &key()).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"viejo");
        assert!(!pending.join("pkg.zip").exists());
        // Firmado pero de una versión que no es mayor: se ignora.
        let (z, s) = signed("1.0.0", &[("desd-agent.exe", b"igual")]);
        stage_in(&pending, &z, &s).unwrap();
        assert_eq!(apply_pending_in(&pending, &exe, &Version::new(1, 0, 0), &key()).unwrap(), None);
        assert_eq!(std::fs::read(&exe).unwrap(), b"viejo");
    }

    #[test]
    fn interpreta_la_respuesta_de_github() {
        let j = serde_json::json!({
            "tag_name": "v0.3.1", "body": "novedades", "html_url": "https://github.com/o/r/releases/tag/v0.3.1",
            "assets": [
                {"name": "DESD-Extractor-win64-v0.3.1.zip", "browser_download_url": "https://github.com/o/r/releases/download/v0.3.1/DESD-Extractor-win64-v0.3.1.zip"},
                {"name": "DESD-Extractor-win64-v0.3.1.zip.sig", "browser_download_url": "https://github.com/o/r/releases/download/v0.3.1/DESD-Extractor-win64-v0.3.1.zip.sig"}
            ]
        });
        let r = parse_release(&j, "o/r").unwrap();
        assert_eq!(r.version, Version::new(0, 3, 1));
        assert!(r.zip_url.ends_with("v0.3.1.zip") && r.sig_url.ends_with(".zip.sig"));
        let sin_firma = serde_json::json!({"tag_name": "v1.0.0", "assets": [{"name": "DESD-Extractor-win64-v1.0.0.zip", "browser_download_url": "x"}]});
        assert!(parse_release(&sin_firma, "o/r").unwrap_err().to_string().contains("firma"));
        let gh = GitHub::new("o/r");
        assert!(gh.download("https://evil.example/x.zip", 10).is_err(), "solo se descarga del repositorio");
        assert!(gh.base_ok("https://github.com/o/r/releases/download/v1/a.zip"));
    }
}
