//! CLI secundario: escaneo y consulta de la traza sin interfaz gráfica.
//! (El flujo revisar → aplicar con antes/después vive en la GUI.)

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};
use desd_core::config::{default_config_path, Config};
use desd_core::pipeline::{run_scan, Progress};
use desd_core::store::Store;

#[derive(Parser)]
#[command(name = "desd-extractor-cli", about = "Escaneo de cajas/PDFs para DESD (sin interfaz)")]
struct Cli {
    /// Archivo de configuración (por defecto el mismo que usa la GUI)
    #[arg(long)]
    config: Option<std::path::PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Escanea toda la ruta configurada y guarda el resultado en SQLite
    Scan {
        /// Sobrescribe la ruta de red de la configuración
        #[arg(long)]
        root: Option<String>,
    },
    /// Genera un árbol de prueba (usuarios/PGNDDHH/cajas con PDFs válidos) para probar y medir
    GenSample {
        #[arg(long)]
        dir: std::path::PathBuf,
        #[arg(long, default_value_t = 20)]
        boxes: usize,
        #[arg(long, default_value_t = 30)]
        files: usize,
    },
    /// Muestra las cajas del último escaneo completo
    Boxes {
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Busca una versión nueva en GitHub; con --install la descarga (verifica la firma) y se reemplaza
    Update {
        /// Solo comprobar (es lo que hace si no se indica --install)
        #[arg(long)]
        check: bool,
        /// Descargar e instalar si hay una versión más nueva
        #[arg(long)]
        install: bool,
    },
    /// Lista las anomalías de estructura del último escaneo (carpetas mal nombradas, vacías, niveles de más…)
    Anomalies {
        /// Exporta todas a un CSV (separador `;`, abre bien en Excel)
        #[arg(long)]
        csv: Option<std::path::PathBuf>,
        /// Lee las del agente (`%ProgramData%\desd-extractor\agent.db`) en vez de las del último escaneo local
        #[arg(long)]
        agent: bool,
        /// Incluye también las ya resueltas
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 40)]
        limit: usize,
    },
}

/// PDF válido mínimo con `pages` páginas (relleno para que pese unos KB como un documento real).
fn sample_pdf(pages: u32) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offs = vec![out.len()];
    out.extend(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    offs.push(out.len());
    let kids: String = (0..pages).map(|i| format!("{} 0 R ", 3 + i)).collect();
    out.extend(format!("2 0 obj\n<< /Type /Pages /Kids [{kids}] /Count {pages} >>\nendobj\n").as_bytes());
    for i in 0..pages {
        offs.push(out.len());
        out.extend(format!("{} 0 obj\n<< /Type /Page /Parent 2 0 R /Contents (", 3 + i).as_bytes());
        out.extend(std::iter::repeat_n(b'x', 2000));
        out.extend(b") >>\nendobj\n");
    }
    let x = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", offs.len() + 1).as_bytes());
    for o in &offs {
        out.extend(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{x}\n%%EOF\n", offs.len() + 1).as_bytes());
    out
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let path = cli.config.unwrap_or_else(default_config_path);
    let mut cfg = Config::load(&path)?;
    match cli.cmd {
        Cmd::Scan { root } => {
            if let Some(r) = root {
                // --root manda sobre servidor+recursos: escanea solo esa ruta.
                cfg.network_root = r;
                cfg.network_host.clear();
                cfg.shares.clear();
            }
            let progress = Arc::new(Progress::default());
            let cancel = Arc::new(AtomicBool::new(false));
            let done = Arc::new(AtomicBool::new(false));
            let reporter = {
                let (p, d) = (progress.clone(), done.clone());
                std::thread::spawn(move || {
                    while !d.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_secs(2));
                        let s = p.snapshot();
                        eprintln!("cajas {} · PDFs {}/{} · caché {} · errores {} · {:.0} archivos/s", s.boxes, s.files_done, s.files_listed, s.files_cached, s.files_failed, s.files_per_sec);
                    }
                })
            };
            let r = run_scan(&cfg, cancel, progress.clone());
            done.store(true, Ordering::Relaxed);
            let _ = reporter.join();
            let sum = r?;
            println!(
                "Escaneo #{} {}: {} cajas, {} PDFs, {} páginas, {} con error, {:.1} s",
                sum.run.id,
                if sum.cancelled { "CANCELADO" } else { "completo" },
                sum.run.boxes,
                sum.run.files,
                sum.run.pages,
                sum.run.errors,
                sum.elapsed.as_secs_f64()
            );
            for r in &sum.roots {
                println!("  {} → {}", r.label(), if r.complete() { "completo".to_string() } else { r.error.clone().unwrap_or_else(|| format!("{} errores de enumeración", r.enum_errors)) });
            }
        }
        Cmd::GenSample { dir, boxes, files } => {
            let mut total = 0usize;
            for b in 0..boxes {
                let user = format!("USUARIO{:02}", b % 4);
                let box_dir = dir.join(&user).join("PGNDDHH").join(format!("N{:04}", 2000 + b));
                std::fs::create_dir_all(&box_dir)?;
                for f in 0..files {
                    let pages = 1 + ((b * 7 + f * 3) % 40) as u32;
                    std::fs::write(box_dir.join(format!("doc_{f:03}.pdf")), sample_pdf(pages))?;
                    total += 1;
                }
            }
            println!("Generados {total} PDFs en {} cajas bajo {}", boxes, dir.display());
        }
        Cmd::Update { check, install } => {
            use desd_core::update::{self, ReleaseSource};
            let _ = check;
            let gh = update::GitHub::new(&cfg.update.repo);
            let cur = update::current_version();
            println!("Versión instalada: {cur}  ·  repositorio: {}", cfg.update.repo);
            match update::newer(&gh, &cur)? {
                None => match gh.latest()? {
                    Some(l) => println!("Estás al día (última publicada: {}).", l.version),
                    None => println!("Todavía no hay versiones publicadas."),
                },
                Some(rel) => {
                    println!("Hay una versión nueva: {} ({})", rel.version, rel.page_url);
                    if !rel.notes.trim().is_empty() {
                        println!("{}", rel.notes.trim());
                    }
                    if install {
                        let exe = std::env::current_exe()?;
                        let done = update::install(&gh, &rel, &exe, update::agent_service_installed())?;
                        println!("Instalada la versión {}. La anterior queda como *.exe.old.", done.version);
                        for n in done.notes {
                            println!("  · {n}");
                        }
                    } else {
                        println!("Para instalarla: desd-extractor-cli update --install");
                    }
                }
            }
        }
        Cmd::Anomalies { csv, agent, all, limit } => {
            let db = if agent { desd_core::config::agent_sqlite_path() } else { std::path::PathBuf::from(&cfg.sqlite_path) };
            let store = Store::open(&db)?;
            let rows: Vec<_> = store.list_anomalies()?.into_iter().filter(|r| all || r.active()).collect();
            if let Some(p) = csv {
                desd_core::export::anomalies_csv(&rows, &p)?;
                println!("{} anomalía(s) exportadas a {}", rows.len(), p.display());
            } else {
                for (code, n) in store.anomaly_counts()? {
                    println!("{code:<22} {n:>6}");
                }
                println!("--");
                for r in rows.iter().take(limit) {
                    let sug = if r.suggestion.is_empty() { String::new() } else { format!("  → {}", r.suggestion) };
                    println!("[{:<5}] {:<22} {}{}", r.severity, r.kind, r.path, sug);
                }
                if rows.len() > limit {
                    println!("… {} más (usa --csv para verlas todas)", rows.len() - limit);
                }
            }
        }
        Cmd::Boxes { limit } => {
            let store = Store::open(std::path::Path::new(&cfg.sqlite_path))?;
            for b in store.list_boxes()?.into_iter().take(limit) {
                println!("{:<12} {:>5} PDFs {:>8} págs {:>3} err {}  {}", b.box_key, b.files_count, b.pages_total, b.error_files, if b.is_duplicate { "DUP" } else { "   " }, b.primary_path);
            }
        }
    }
    Ok(())
}
