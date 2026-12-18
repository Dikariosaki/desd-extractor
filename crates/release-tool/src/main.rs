//! Herramienta interna de publicación (no se distribuye): genera el par de claves de firma y firma paquetes.
//! La clave privada va en el secreto `UPDATE_SIGNING_KEY` de GitHub (64 caracteres hexadecimales).

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "release-tool")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Genera un par de claves: guarda la privada (hex) en --out e imprime la pública como código Rust.
    Keygen {
        #[arg(long)]
        out: PathBuf,
    },
    /// Firma un archivo con la clave privada (hex) leída de la variable de entorno UPDATE_SIGNING_KEY o de --key-file.
    Sign {
        #[arg(long = "in")]
        input: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        key_file: Option<PathBuf>,
    },
    /// Muestra la clave pública (hex) de la privada indicada.
    Public {
        #[arg(long)]
        key_file: Option<PathBuf>,
    },
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Result<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 || !s.is_ascii() {
        bail!("la clave privada debe tener 64 caracteres hexadecimales");
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).context("clave con caracteres no hexadecimales")?;
    }
    Ok(out)
}

fn load_secret(key_file: &Option<PathBuf>) -> Result<[u8; 32]> {
    let text = match key_file {
        Some(p) => std::fs::read_to_string(p).with_context(|| format!("leyendo {}", p.display()))?,
        None => std::env::var("UPDATE_SIGNING_KEY").context("falta la variable UPDATE_SIGNING_KEY (o usa --key-file)")?,
    };
    unhex(&text)
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Keygen { out } => {
            if out.exists() {
                bail!("{} ya existe: no se sobrescribe una clave", out.display());
            }
            let mut secret = [0u8; 32];
            getrandom::fill(&mut secret).map_err(|e| anyhow::anyhow!("sin números aleatorios: {e}"))?;
            std::fs::write(&out, hex(&secret))?;
            let public = desd_core::update::public_key_of(&secret);
            println!("Clave privada guardada en {} (guárdala en un gestor de contraseñas y súbela como secreto UPDATE_SIGNING_KEY).", out.display());
            println!("Clave pública para crates/core/src/update_key.rs:\n");
            println!("pub const PUBLIC_KEY: [u8; 32] = {public:?};");
        }
        Cmd::Sign { input, out, key_file } => {
            let secret = load_secret(&key_file)?;
            let data = std::fs::read(&input).with_context(|| format!("leyendo {}", input.display()))?;
            let sig = desd_core::update::sign(&data, &secret);
            // Comprobación inmediata con la clave pública incrustada: si no coincide, no se publica nada.
            let ok = desd_core::update::verify(&data, &sig, &desd_core::update::public_key()?);
            if let Err(e) = ok {
                bail!("la clave privada no corresponde a la clave pública incrustada en el programa: {e}");
            }
            std::fs::write(&out, sig)?;
            println!("Firmado {} → {}", input.display(), out.display());
        }
        Cmd::Public { key_file } => {
            println!("{}", hex(&desd_core::update::public_key_of(&load_secret(&key_file)?)));
        }
    }
    Ok(())
}
