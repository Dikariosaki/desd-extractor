use std::sync::atomic::Ordering;

use desd_core::anomaly::{AnomalyKind, Severity};
use desd_core::anomaly_store::AnomalyRow;
use desd_core::export;
use desd_core::review::Action;
use desd_core::store::ApplicationRow;
use eframe::egui::{self, Color32, RichText};
use egui_extras::{Column, TableBuilder};

use crate::app::{App, LoginDialog, LoginPurpose, RevFilter};

const GREEN: Color32 = Color32::from_rgb(120, 220, 140);
const AMBER: Color32 = Color32::from_rgb(240, 190, 90);
const RED: Color32 = Color32::from_rgb(240, 120, 120);
const BLUE: Color32 = Color32::from_rgb(130, 180, 255);
const GRAY: Color32 = Color32::from_rgb(160, 160, 160);

fn n(i: i64) -> String {
    let s = i.abs().to_string();
    let mut out = String::new();
    for (k, c) in s.chars().enumerate() {
        if k > 0 && (s.len() - k) % 3 == 0 {
            out.push('.');
        }
        out.push(c);
    }
    if i < 0 { format!("-{out}") } else { out }
}

fn o(v: Option<i32>) -> String {
    v.map(|x| n(x as i64)).unwrap_or_else(|| "NULL".into())
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_048_576.0)
}

fn action_color(a: Action) -> Color32 {
    match a {
        Action::Update => GREEN,
        Action::Skipped => AMBER,
        Action::NoChange => GRAY,
        Action::NoDbRow => BLUE,
        Action::NoDisk => RED,
    }
}

fn sev_color(s: Severity) -> Color32 {
    match s {
        Severity::Alta => RED,
        Severity::Media => AMBER,
        Severity::Baja => GRAY,
    }
}

fn open_folder(p: &std::path::Path) {
    let _ = std::process::Command::new("explorer").arg(p).spawn();
}

fn stamp() -> String {
    chrono::Local::now().format("%Y%m%d_%H%M%S").to_string()
}

impl App {
    // ───────────────────────── Configuración ─────────────────────────
    pub fn ui_config(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("Ruta de red");
            egui::Grid::new("cfg_net").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
                ui.label("Servidor (host)");
                ui.add(egui::TextEdit::singleline(&mut self.cfg.network_host).desired_width(560.0).hint_text(r"\\servidor"));
                ui.end_row();
                ui.label("Recursos compartidos");
                ui.vertical(|ui| {
                    if ui
                        .add(egui::TextEdit::singleline(&mut self.shares_text).desired_width(560.0).hint_text("digitalizacion_g1, digitalizacion_g2, digitalizacion_g3, digitalizacion_g4"))
                        .changed()
                    {
                        self.cfg.shares = self.shares_text.split([',', ';', '\n']).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                    }
                    ui.weak("Separados por coma. Se escanean TODOS a la vez (un único recorrido con los hilos compartidos).");
                    if ui.button("Usar los 4 recursos (digitalizacion_g1…g4) del servidor indicado").clicked() {
                        let h = self.cfg.network_host.trim().to_string();
                        if h.is_empty() {
                            self.toast = Some((false, "Escribe primero el servidor (por ejemplo \\\\servidor).".into()));
                        } else if !h.starts_with('\\') && !h.starts_with('/') {
                            self.cfg.network_host = format!(r"\\{h}");
                        }
                        self.cfg.shares = (1..=4).map(|i| format!("digitalizacion_g{i}")).collect();
                        self.shares_text = self.cfg.shares.join(", ");
                    }
                });
                ui.end_row();
                ui.label("Ruta única (compatibilidad)");
                ui.vertical(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.cfg.network_root).desired_width(560.0).hint_text(r"\\servidor\digitalizacion_g1"));
                    ui.weak("Solo se usa si servidor o recursos están vacíos.");
                });
                ui.end_row();
                ui.label("Carpeta que contiene las cajas");
                ui.add(egui::TextEdit::singleline(&mut self.cfg.target_folder).desired_width(200.0).hint_text("PGNDDHH (vacío = cuelgan de la raíz)"));
                ui.end_row();
                ui.label("Profundidad máxima");
                ui.add(egui::DragValue::new(&mut self.cfg.max_depth).range(1..=12));
                ui.end_row();
                ui.label("Patrón de nombre de caja (regex)");
                ui.add(egui::TextEdit::singleline(&mut self.cfg.box_regex).desired_width(260.0));
                ui.end_row();
                ui.label("Probar patrón con");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.regex_sample).desired_width(140.0));
                    match self.cfg.compiled_box_regex() {
                        Ok(r) if r.is_match(&self.regex_sample) => ui.colored_label(GREEN, "coincide"),
                        Ok(_) => ui.colored_label(AMBER, "no coincide"),
                        Err(e) => ui.colored_label(RED, format!("regex inválida: {e}")),
                    };
                });
                ui.end_row();
                ui.label("Hilos de recorrido de carpetas");
                ui.add(egui::DragValue::new(&mut self.cfg.scan_threads).range(1..=128));
                ui.end_row();
                ui.label("Hilos de conteo de PDFs");
                ui.horizontal(|ui| {
                    ui.add(egui::DragValue::new(&mut self.cfg.pdf_threads).range(1..=512));
                    ui.weak("(es E/S de red: valores altos ayudan; 64 es un buen inicio, mídelo)");
                });
                ui.end_row();
                ui.label("Base SQLite local");
                ui.add(egui::TextEdit::singleline(&mut self.cfg.sqlite_path).desired_width(560.0));
                ui.end_row();
            });

            ui.add_space(10.0);
            ui.heading("Agente (tablas NAS_BOX / NAS_FILE)");
            egui::Grid::new("cfg_agent").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
                ui.label("Revisar cada (minutos)");
                ui.add(egui::DragValue::new(&mut self.cfg.agent.interval_minutes).range(1..=1440));
                ui.end_row();
                ui.label("Ignorar PDFs modificados hace menos de (s)");
                ui.add(egui::DragValue::new(&mut self.cfg.agent.settle_seconds).range(0..=3600));
                ui.end_row();
                ui.label("Máx. % a desactivar por recurso y ciclo");
                ui.add(egui::DragValue::new(&mut self.cfg.agent.max_deactivate_pct).range(1..=100));
                ui.end_row();
            });
            ui.weak("El servicio lee su propia copia en %ProgramData%\\desd-extractor\\config.toml (se crea con `desd-agent init`).");

            ui.add_space(10.0);
            ui.heading("Actualizaciones");
            egui::Grid::new("cfg_update").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
                ui.label("Versión instalada");
                ui.label(desd_core::update::CURRENT_VERSION);
                ui.end_row();
                ui.label("Repositorio (GitHub)");
                ui.add(egui::TextEdit::singleline(&mut self.cfg.update.repo).desired_width(320.0).hint_text("dueño/repositorio"));
                ui.end_row();
                ui.label("Buscar automáticamente");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.cfg.update.auto_check, "al abrir y cada");
                    ui.add(egui::DragValue::new(&mut self.cfg.update.check_hours).range(1..=168).suffix(" h"));
                });
                ui.end_row();
            });
            ui.horizontal(|ui| {
                if ui.add_enabled(!self.update.checking && !self.update.installing, egui::Button::new("Buscar ahora")).clicked() {
                    self.check_update(true);
                }
                if self.update.checking {
                    ui.spinner();
                }
                if let Some((ok, m)) = &self.update.msg {
                    ui.colored_label(if *ok { GREEN } else { RED }, m.as_str());
                }
            });
            ui.weak("Solo se instalan paquetes firmados por los autores. Se conserva la versión anterior como *.exe.old.");

            ui.add_space(10.0);
            ui.heading("Anomalías de estructura");
            ui.checkbox(&mut self.cfg.anomalies.enabled, "Detectar carpetas mal nombradas, vacías, niveles de más y PDFs sueltos en cada escaneo");
            egui::Grid::new("cfg_anom").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
                ui.label("Nivel esperado de la carpeta objetivo");
                ui.add(egui::DragValue::new(&mut self.cfg.anomalies.expected_target_depth).range(0..=6)).on_hover_text("1 = cuelga directo de la carpeta del usuario (recurso\\USUARIO\\PGNDDHH)");
                ui.end_row();
                ui.label("Tolerancia de nombres parecidos");
                ui.add(egui::DragValue::new(&mut self.cfg.anomalies.fuzzy_distance).range(0..=4)).on_hover_text("Letras de diferencia con que «PGNDHH» se considera un PGNDDHH mal escrito");
                ui.end_row();
            });

            ui.add_space(10.0);
            ui.heading("Reglas de la revisión");
            ui.horizontal(|ui| {
                ui.label("Omitir filas con estado:");
                for st in ["UPLOADING", "PENDING", "RUNNING", "FAILED", "COMPLETED"] {
                    let mut on = self.cfg.skip_statuses.iter().any(|s| s.eq_ignore_ascii_case(st));
                    if ui.checkbox(&mut on, st).changed() {
                        self.cfg.skip_statuses.retain(|s| !s.eq_ignore_ascii_case(st));
                        if on {
                            self.cfg.skip_statuses.push(st.to_string());
                        }
                    }
                }
            });
            ui.checkbox(&mut self.cfg.skip_sampled, "Omitir filas con muestreo (sample_percent < 100)");
            ui.horizontal(|ui| {
                ui.label("total_items_expected =");
                ui.selectable_value(&mut self.cfg.items_mode, desd_core::config::ItemsMode::PagesTimesModels, "páginas × nº de modelos (result_status.models)");
                ui.selectable_value(&mut self.cfg.items_mode, desd_core::config::ItemsMode::Pages, "solo páginas");
            });
            ui.checkbox(
                &mut self.cfg.verify_pages,
                "Omitir filas si las páginas en disco no coinciden con result_status.total_pages / SUM(result_file.pages)",
            );
            ui.horizontal(|ui| {
                let mut filtrar = self.cfg.empresa_id.is_some();
                if ui.checkbox(&mut filtrar, "Limitar a empresa_id").changed() {
                    self.cfg.empresa_id = if filtrar { Some(1) } else { None };
                }
                if let Some(e) = &mut self.cfg.empresa_id {
                    ui.add(egui::DragValue::new(e));
                }
            });

            ui.add_space(10.0);
            ui.heading("SQL Server (solo usuario admin)");
            egui::Grid::new("cfg_sql").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
                ui.label("Servidor");
                ui.add(egui::TextEdit::singleline(&mut self.cfg.sql.host).desired_width(260.0));
                ui.end_row();
                ui.label("Puerto");
                ui.add(egui::DragValue::new(&mut self.cfg.sql.port).range(1..=65535));
                ui.end_row();
                ui.label("Base de datos");
                ui.add(egui::TextEdit::singleline(&mut self.cfg.sql.database).desired_width(260.0));
                ui.end_row();
                ui.label("Usuario sugerido");
                ui.add(egui::TextEdit::singleline(&mut self.cfg.sql.user).desired_width(200.0));
                ui.end_row();
                ui.label("Cifrado / certificado");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.cfg.sql.encrypt, "Cifrar conexión");
                    ui.checkbox(&mut self.cfg.sql.trust_cert, "Confiar en el certificado del servidor");
                });
                ui.end_row();
            });
            ui.weak("La clave nunca se guarda: se pide en cada operación con la BD y solo vive en memoria.");

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.button("Guardar configuración").clicked() {
                    self.save_config();
                }
                if ui.add_enabled(self.busy.is_none(), egui::Button::new("Probar acceso a la ruta")).clicked() {
                    self.test_access();
                }
                if ui.add_enabled(self.busy.is_none(), egui::Button::new("Probar conexión SQL…")).clicked() {
                    self.ask_login(LoginPurpose::TestSql);
                }
            });
            if let Some((ok, m)) = &self.cfg_msg {
                ui.colored_label(if *ok { GREEN } else { RED }, m.as_str());
            }
        });
    }

    // ───────────────────────── Escaneo ─────────────────────────
    pub fn ui_scan(&mut self, ui: &mut egui::Ui) {
        ui.heading("Escaneo de la ruta de red");
        ui.label("Recorre toda la ruta configurada, cuenta los PDFs y páginas de cada caja y lo guarda en la base local. No toca la BD de DESD.");
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.scanning, egui::Button::new(RichText::new("▶ Iniciar escaneo").strong())).clicked() {
                self.save_config();
                self.start_scan();
            }
            if ui.add_enabled(self.scanning, egui::Button::new("■ Detener")).clicked() {
                self.cancel.store(true, Ordering::Relaxed);
            }
        });
        ui.separator();
        let s = self.progress.snapshot();
        egui::Grid::new("stats").num_columns(4).spacing([24.0, 6.0]).show(ui, |ui| {
            ui.label("Carpetas recorridas");
            ui.strong(n(s.dirs as i64));
            ui.label("Cajas halladas");
            ui.strong(n(s.boxes as i64));
            ui.end_row();
            ui.label("PDFs listados");
            ui.strong(n(s.files_listed as i64));
            ui.label("PDFs procesados");
            ui.strong(format!("{} (caché: {})", n(s.files_done as i64), n(s.files_cached as i64)));
            ui.end_row();
            ui.label("Con error");
            ui.colored_label(if s.files_failed > 0 { AMBER } else { Color32::WHITE }, n(s.files_failed as i64));
            ui.label("Velocidad");
            ui.strong(format!("{:.0} archivos/s", s.files_per_sec));
            ui.end_row();
            ui.label("Tamaño listado");
            ui.strong(mb(s.bytes_listed));
            ui.label("Tiempo");
            ui.strong(format!("{:.0} s", s.elapsed.as_secs_f64()));
            ui.end_row();
        });
        if s.files_listed > 0 {
            ui.add(egui::ProgressBar::new((s.files_done as f32 / s.files_listed as f32).min(1.0)).show_percentage());
        }
        match &self.last_summary {
            Some(Ok(sum)) if sum.cancelled => {
                ui.colored_label(AMBER, "Escaneo cancelado: lo ya contado queda en caché, pero no se actualizaron los totales por caja.");
            }
            Some(Ok(sum)) => {
                ui.colored_label(
                    GREEN,
                    format!("Escaneo #{} completo en {:.0} s: {} cajas, {} PDFs, {} páginas, {} archivos con error.", sum.run.id, sum.elapsed.as_secs_f64(), n(sum.run.boxes), n(sum.run.files), n(sum.run.pages), n(sum.run.errors)),
                );
            }
            Some(Err(e)) => {
                ui.colored_label(RED, e.as_str());
            }
            None => {}
        }
        ui.separator();
        ui.strong("Actividad");
        egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
            for l in self.progress.recent_log() {
                ui.monospace(l);
            }
        });
    }

    // ───────────────────────── Traza ─────────────────────────
    pub fn ui_trace(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Traza por caja");
            if ui.button("Recargar").clicked() {
                self.boxes_dirty = true;
            }
            ui.label("Buscar:");
            ui.add(egui::TextEdit::singleline(&mut self.box_filter).desired_width(160.0));
            ui.checkbox(&mut self.only_problems, "Solo con errores o duplicadas");
        });
        if self.boxes.is_empty() {
            ui.add_space(20.0);
            ui.label("Todavía no hay resultados: ejecuta un escaneo completo en la pestaña Escaneo.");
            return;
        }
        let f = self.box_filter.trim().to_uppercase();
        let idx: Vec<usize> = self
            .boxes
            .iter()
            .enumerate()
            .filter(|(_, b)| (f.is_empty() || b.box_key.contains(&f) || b.user.to_uppercase().contains(&f) || b.share.to_uppercase().contains(&f)) && (!self.only_problems || b.error_files > 0 || b.is_duplicate))
            .map(|(i, _)| i)
            .collect();
        let total_pages: i64 = idx.iter().map(|&i| self.boxes[i].pages_total).sum();
        let total_files: i64 = idx.iter().map(|&i| self.boxes[i].files_count).sum();
        ui.label(format!("{} cajas · {} PDFs · {} páginas", n(idx.len() as i64), n(total_files), n(total_pages)));

        let avail = ui.available_height();
        let mut clicked: Option<String> = None;
        TableBuilder::new(ui)
            .id_salt("boxes")
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .max_scroll_height(avail * 0.52)
            .column(Column::auto().at_least(80.0))
            .column(Column::auto().at_least(120.0))
            .column(Column::auto().at_least(110.0))
            .column(Column::auto().at_least(60.0))
            .column(Column::auto().at_least(70.0))
            .column(Column::auto().at_least(60.0))
            .column(Column::auto().at_least(60.0))
            .column(Column::remainder().clip(true))
            .header(20.0, |mut h| {
                for t in ["Caja", "Recurso", "Usuario", "PDFs", "Páginas", "Errores", "Duplicada", "Ruta usada"] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(20.0, idx.len(), |mut row| {
                    let b = &self.boxes[idx[row.index()]];
                    row.set_selected(self.selected_box.as_deref() == Some(b.box_key.as_str()));
                    row.col(|ui| {
                        ui.label(&b.box_key);
                    });
                    row.col(|ui| {
                        ui.label(&b.share);
                    });
                    row.col(|ui| {
                        ui.label(&b.user);
                    });
                    row.col(|ui| {
                        ui.label(n(b.files_count));
                    });
                    row.col(|ui| {
                        ui.label(n(b.pages_total));
                    });
                    row.col(|ui| {
                        if b.error_files > 0 {
                            ui.colored_label(AMBER, n(b.error_files));
                        } else {
                            ui.label("0");
                        }
                    });
                    row.col(|ui| {
                        if b.is_duplicate {
                            ui.colored_label(AMBER, format!("SI ({})", b.locations_count)).on_hover_text(&b.other_paths);
                        } else {
                            ui.label("no");
                        }
                    });
                    row.col(|ui| {
                        ui.label(&b.primary_path);
                    });
                    if row.response().clicked() {
                        clicked = Some(b.box_key.clone());
                    }
                });
            });
        if let Some(k) = clicked {
            self.select_box(&k);
        }

        ui.separator();
        if let Some(k) = self.selected_box.clone() {
            ui.strong(format!("Archivos de la caja {k}"));
            TableBuilder::new(ui)
                .id_salt("files")
                .striped(true)
                .resizable(true)
                .column(Column::auto().at_least(70.0))
                .column(Column::auto().at_least(80.0))
                .column(Column::auto().at_least(80.0))
                .column(Column::remainder().clip(true))
                .header(20.0, |mut h| {
                    for t in ["Páginas", "Método", "Tamaño", "Archivo / error"] {
                        h.col(|ui| {
                            ui.strong(t);
                        });
                    }
                })
                .body(|body| {
                    body.rows(20.0, self.box_files.len(), |mut row| {
                        let f = &self.box_files[row.index()];
                        row.col(|ui| {
                            ui.label(f.pages.map(n).unwrap_or_else(|| "—".into()));
                        });
                        row.col(|ui| {
                            ui.label(f.method.as_deref().unwrap_or("—"));
                        });
                        row.col(|ui| {
                            ui.label(mb(f.size as u64));
                        });
                        row.col(|ui| match &f.error {
                            Some(e) => {
                                ui.colored_label(RED, format!("{}  —  {e}", f.path));
                            }
                            None => {
                                ui.label(&f.path);
                            }
                        });
                    });
                });
        } else {
            ui.weak("Haz clic en una caja para ver sus archivos.");
        }
    }

    // ───────────────────────── Anomalías ─────────────────────────
    pub fn ui_anomalies(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Anomalías de estructura");
            let prev = self.anom_agent;
            ui.selectable_value(&mut self.anom_agent, false, "Último escaneo de la app");
            ui.selectable_value(&mut self.anom_agent, true, "Agente");
            if prev != self.anom_agent || ui.button("Recargar").clicked() {
                self.anoms_dirty = true;
            }
        });
        ui.weak("Lo que se sale de recurso\\USUARIO\\PGNDDHH\\CAJA\\*.pdf. Se detecta en cada escaneo; lo corregido pasa a «resuelta». Solo lectura: nunca se renombra ni se mueve nada en la red.");
        if self.anoms.is_empty() {
            ui.add_space(16.0);
            ui.label("No hay anomalías registradas. Ejecuta un escaneo completo (pestaña Escaneo) o espera un ciclo del agente.");
            return;
        }

        // Conteo por tipo (activas) y recursos presentes.
        let mut counts: Vec<(AnomalyKind, usize)> = AnomalyKind::ALL.iter().map(|&k| (k, self.anoms.iter().filter(|r| r.active() && r.kind == k.code()).count())).filter(|(_, c)| *c > 0).collect();
        counts.sort_by_key(|(k, c)| (k.severity(), std::cmp::Reverse(*c)));
        let mut shares: Vec<String> = self.anoms.iter().map(|r| r.share.clone()).collect();
        shares.sort();
        shares.dedup();

        ui.horizontal_wrapped(|ui| {
            for (k, c) in &counts {
                let color = sev_color(k.severity());
                let sel = self.anom_kind == k.code();
                if ui.selectable_label(sel, RichText::new(format!("{} · {}", k.label(), n(*c as i64))).color(color)).clicked() {
                    self.anom_kind = if sel { String::new() } else { k.code().to_string() };
                }
            }
        });
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("anom_sev").selected_text(if self.anom_sev.is_empty() { "Toda gravedad".to_string() } else { format!("Gravedad {}", self.anom_sev) }).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.anom_sev, String::new(), "Toda gravedad");
                for s in ["alta", "media", "baja"] {
                    ui.selectable_value(&mut self.anom_sev, s.to_string(), s);
                }
            });
            egui::ComboBox::from_id_salt("anom_share").selected_text(if self.anom_share.is_empty() { "Todos los recursos".to_string() } else { self.anom_share.clone() }).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.anom_share, String::new(), "Todos los recursos");
                for s in &shares {
                    ui.selectable_value(&mut self.anom_share, s.clone(), s);
                }
            });
            ui.label("Buscar:");
            ui.add(egui::TextEdit::singleline(&mut self.anom_text).desired_width(180.0));
            ui.checkbox(&mut self.anom_only_active, "Solo activas");
            if !self.anom_kind.is_empty() && ui.button("Quitar filtro de tipo").clicked() {
                self.anom_kind.clear();
            }
        });

        let f = self.anom_text.trim().to_lowercase();
        let idx: Vec<usize> = self
            .anoms
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                (!self.anom_only_active || r.active())
                    && (self.anom_kind.is_empty() || r.kind == self.anom_kind)
                    && (self.anom_sev.is_empty() || r.severity == self.anom_sev)
                    && (self.anom_share.is_empty() || r.share == self.anom_share)
                    && (f.is_empty() || r.path.to_lowercase().contains(&f) || r.user_folder.to_lowercase().contains(&f) || r.suggestion.to_lowercase().contains(&f) || r.detail.to_lowercase().contains(&f))
            })
            .map(|(i, _)| i)
            .collect();

        ui.horizontal(|ui| {
            ui.label(format!("{} mostradas de {}", n(idx.len() as i64), n(self.anoms.len() as i64)));
            if ui.button("Exportar CSV (lo filtrado)").clicked() {
                let rows: Vec<AnomalyRow> = idx.iter().map(|&i| self.anoms[i].clone()).collect();
                let p = self.exports_dir().join(format!("anomalias_{}.csv", stamp()));
                self.toast = Some(match export::anomalies_csv(&rows, &p) {
                    Ok(()) => (true, format!("Exportado: {} ({} filas)", p.display(), rows.len())),
                    Err(e) => (false, format!("{e:#}")),
                });
                open_folder(&self.exports_dir());
            }
            let sel_row = self.anom_sel.as_ref().and_then(|(k, p)| self.anoms.iter().find(|r| &r.kind == k && &r.path == p)).cloned();
            if ui.add_enabled(sel_row.is_some(), egui::Button::new("Abrir carpeta")).clicked() {
                if let Some(r) = &sel_row {
                    let p = std::path::Path::new(&r.path);
                    open_folder(if p.is_dir() { p } else { p.parent().unwrap_or(p) });
                }
            }
            if ui.add_enabled(sel_row.is_some(), egui::Button::new("Copiar ruta")).clicked() {
                if let Some(r) = &sel_row {
                    ui.ctx().copy_text(r.path.clone());
                    self.toast = Some((true, "Ruta copiada".into()));
                }
            }
        });

        let avail = ui.available_height();
        let mut clicked: Option<(String, String)> = None;
        TableBuilder::new(ui)
            .id_salt("anomalies")
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .max_scroll_height(avail - 8.0)
            .column(Column::auto().at_least(55.0))
            .column(Column::auto().at_least(160.0))
            .column(Column::auto().at_least(110.0))
            .column(Column::auto().at_least(90.0))
            .column(Column::auto().at_least(300.0).clip(true))
            .column(Column::auto().at_least(90.0))
            .column(Column::auto().at_least(50.0))
            .column(Column::remainder().clip(true))
            .header(20.0, |mut h| {
                for t in ["Grav.", "Tipo", "Recurso", "Usuario", "Ruta", "Sugerencia", "PDFs", "Detalle"] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(20.0, idx.len(), |mut row| {
                    let r = &self.anoms[idx[row.index()]];
                    row.set_selected(self.anom_sel.as_ref().is_some_and(|(k, p)| *k == r.kind && *p == r.path));
                    let kind = r.kind();
                    row.col(|ui| {
                        let c = kind.map(|k| sev_color(k.severity())).unwrap_or(GRAY);
                        ui.colored_label(if r.active() { c } else { GRAY }, &r.severity);
                    });
                    row.col(|ui| {
                        let l = kind.map(|k| k.label()).unwrap_or(r.kind.as_str());
                        if r.active() {
                            ui.label(l);
                        } else {
                            ui.weak(format!("{l} (resuelta)"));
                        }
                    });
                    row.col(|ui| {
                        ui.label(&r.share);
                    });
                    row.col(|ui| {
                        ui.label(&r.user_folder);
                    });
                    row.col(|ui| {
                        ui.label(&r.path).on_hover_text(format!("{}\nVisto por primera vez: {}\nÚltima vez: {}", r.path, r.first_seen, r.last_seen));
                    });
                    row.col(|ui| {
                        if !r.suggestion.is_empty() {
                            ui.colored_label(GREEN, &r.suggestion);
                        }
                    });
                    row.col(|ui| {
                        ui.label(n(r.item_count as i64));
                    });
                    row.col(|ui| {
                        ui.label(&r.detail);
                    });
                    if row.response().clicked() {
                        clicked = Some((r.kind.clone(), r.path.clone()));
                    }
                });
            });
        if clicked.is_some() {
            self.anom_sel = clicked;
        }
    }

    // ───────────────────────── Revisión ─────────────────────────
    pub fn ui_review(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Revisión: valores actuales de la BD → nuevos");
            if ui.add_enabled(self.busy.is_none() && !self.scanning, egui::Button::new("Revisar contra la BD…")).clicked() {
                self.ask_login(LoginPurpose::Review);
            }
        });
        ui.label("Solo lectura: no modifica la BD. Los valores ANTES se guardan para poder comparar y revertir.");
        if self.review_rows.is_empty() {
            ui.add_space(16.0);
            ui.label("Aún no hay revisión. Ejecuta el escaneo y pulsa «Revisar contra la BD…» (pide el login del admin).");
            return;
        }
        let count = |a: Action| self.review_rows.iter().filter(|r| r.action == a).count();
        ui.horizontal_wrapped(|ui| {
            for (f, label, c) in [
                (RevFilter::All, "Todo", self.review_rows.len()),
                (RevFilter::Changes, "A actualizar", count(Action::Update)),
                (RevFilter::Skipped, "Omitidas", count(Action::Skipped)),
                (RevFilter::NoChange, "Sin cambio", count(Action::NoChange)),
                (RevFilter::NoDb, "Sin fila en BD", count(Action::NoDbRow)),
                (RevFilter::NoDisk, "Sin carpeta en disco", count(Action::NoDisk)),
            ] {
                ui.selectable_value(&mut self.rev_filter, f, format!("{label} ({})", n(c as i64)));
            }
            ui.separator();
            ui.label("Buscar:");
            ui.add(egui::TextEdit::singleline(&mut self.rev_text).desired_width(140.0));
        });
        ui.horizontal(|ui| {
            if ui.button("Exportar CSV").clicked() {
                let p = self.exports_dir().join(format!("revision_{}.csv", stamp()));
                self.toast = Some(match export::review_csv(&self.review_rows, &p) {
                    Ok(()) => (true, format!("Exportado: {}", p.display())),
                    Err(e) => (false, format!("{e:#}")),
                });
                open_folder(&self.exports_dir());
            }
            if ui.button("Marcar todas las que se actualizan").clicked() {
                for r in self.review_rows.iter_mut().filter(|r| r.action == Action::Update) {
                    r.selected = true;
                }
            }
            if ui.button("Desmarcar todas").clicked() {
                for r in &mut self.review_rows {
                    r.selected = false;
                }
            }
        });

        let t = self.rev_text.trim().to_uppercase();
        let filter = self.rev_filter;
        let idx: Vec<usize> = self
            .review_rows
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                let by_filter = match filter {
                    RevFilter::All => true,
                    RevFilter::Changes => r.action == Action::Update,
                    RevFilter::Skipped => r.action == Action::Skipped,
                    RevFilter::NoChange => r.action == Action::NoChange,
                    RevFilter::NoDb => r.action == Action::NoDbRow,
                    RevFilter::NoDisk => r.action == Action::NoDisk,
                };
                by_filter && (t.is_empty() || r.box_key.contains(&t) || r.result_id.is_some_and(|i| i.to_string() == t))
            })
            .map(|(i, _)| i)
            .collect();

        ui.separator();
        TableBuilder::new(ui)
            .id_salt("review")
            .striped(true)
            .resizable(true)
            .column(Column::exact(28.0))
            .column(Column::auto().at_least(70.0))
            .column(Column::auto().at_least(65.0))
            .column(Column::auto().at_least(90.0))
            .column(Column::auto().at_least(80.0))
            .column(Column::auto().at_least(90.0))
            .column(Column::auto().at_least(80.0))
            .column(Column::auto().at_least(90.0))
            .column(Column::auto().at_least(60.0))
            .column(Column::auto().at_least(90.0))
            .column(Column::auto().at_least(100.0))
            .column(Column::auto().at_least(70.0))
            .column(Column::auto().at_least(150.0))
            .column(Column::remainder().clip(true))
            .header(22.0, |mut h| {
                for t in [
                    "", "Caja", "result_id", "Estado BD", "ANTES files", "ANTES items", "NUEVO files", "Págs. en disco", "× modelos",
                    "NUEVO items", "Págs. en BD", "Dif.", "Acción", "Motivo",
                ] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(20.0, idx.len(), |mut row| {
                    let r = &mut self.review_rows[idx[row.index()]];
                    row.col(|ui| {
                        if r.action == Action::Update {
                            ui.checkbox(&mut r.selected, "");
                        }
                    });
                    row.col(|ui| {
                        ui.label(&r.box_key);
                    });
                    row.col(|ui| {
                        ui.label(r.result_id.map(|v| v.to_string()).unwrap_or_default());
                    });
                    row.col(|ui| {
                        ui.label(r.db_status.as_deref().unwrap_or(""));
                    });
                    row.col(|ui| {
                        ui.label(if r.result_id.is_some() { o(r.before_files) } else { String::new() });
                    });
                    row.col(|ui| {
                        ui.label(if r.result_id.is_some() { o(r.before_items) } else { String::new() });
                    });
                    row.col(|ui| {
                        ui.label(if r.new_files.is_some() { o(r.new_files) } else { n(r.files_count) });
                    });
                    row.col(|ui| {
                        ui.label(if r.files_count > 0 || r.new_items.is_some() { n(r.pages_total) } else { String::new() });
                    });
                    row.col(|ui| {
                        ui.label(r.items_factor.map(|k| format!("× {k}")).unwrap_or_default());
                    });
                    row.col(|ui| {
                        ui.label(if r.new_items.is_some() { o(r.new_items) } else { String::new() });
                    });
                    row.col(|ui| {
                        let bd = r.db_pages.map(i64::from).or(r.file_pages);
                        match bd {
                            Some(p) if p > 0 && p != r.pages_total => {
                                ui.colored_label(RED, n(p));
                            }
                            Some(p) => {
                                ui.label(n(p));
                            }
                            None => {}
                        }
                    });
                    row.col(|ui| {
                        if let Some(d) = r.delta_items() {
                            let c = if d > 0 { GREEN } else if d < 0 { RED } else { GRAY };
                            ui.colored_label(c, format!("{}{}", if d > 0 { "+" } else { "" }, n(d)));
                        }
                    });
                    row.col(|ui| {
                        ui.colored_label(action_color(r.action), r.action.as_str());
                    });
                    row.col(|ui| {
                        ui.label(if r.is_duplicate && r.reason.is_empty() { "(caja duplicada: se usó la primera ruta)".to_string() } else { r.reason.clone() });
                    });
                });
            });
    }

    // ───────────────────────── Aplicar ─────────────────────────
    pub fn ui_apply(&mut self, ui: &mut egui::Ui) {
        ui.heading("Aplicar cambios a la BD");
        let sel: Vec<_> = self.review_rows.iter().filter(|r| r.selected && r.action == Action::Update).collect();
        let pages: i64 = sel.iter().map(|r| r.delta_items().unwrap_or(0)).sum();
        if self.review_rows.is_empty() {
            ui.label("Primero genera una revisión (pestaña Revisión).");
        } else {
            ui.label(format!("{} fila(s) de result_status seleccionadas para actualizar (Δ páginas total: {}{}).", n(sel.len() as i64), if pages > 0 { "+" } else { "" }, n(pages)));
            ui.label("Se escriben únicamente total_files y total_items_expected. Antes de escribir se verifica que el valor en BD siga siendo el ANTES de la revisión; si cambió, la fila se omite.");
            let can = !sel.is_empty() && self.busy.is_none();
            if ui.add_enabled(can, egui::Button::new(RichText::new("Aplicar cambios…").strong().color(Color32::WHITE)).fill(Color32::from_rgb(160, 60, 40))).clicked() {
                self.ask_login(LoginPurpose::Apply);
            }
        }
        ui.separator();
        match &self.last_report {
            Some(rep) => {
                ui.strong(format!("Resultado de la aplicación #{}: valores ANTES y DESPUÉS leídos de la BD", rep.application_id));
                ui.label(format!("{} aplicadas · {} omitidas o con conflicto", rep.applied, rep.skipped));
                let rows = rep.rows.clone();
                let id = rep.application_id;
                ui.horizontal(|ui| {
                    if ui.button("Exportar CSV").clicked() {
                        let p = self.exports_dir().join(format!("aplicacion_{id}_{}.csv", stamp()));
                        self.toast = Some(match export::application_csv(&rows, &p) {
                            Ok(()) => (true, format!("Exportado: {}", p.display())),
                            Err(e) => (false, format!("{e:#}")),
                        });
                        open_folder(&self.exports_dir());
                    }
                    if ui.button("Exportar HTML").clicked() {
                        let p = self.exports_dir().join(format!("aplicacion_{id}_{}.html", stamp()));
                        self.toast = Some(match export::application_html(&format!("Aplicación #{id}"), &rows, &p) {
                            Ok(()) => (true, format!("Exportado: {}", p.display())),
                            Err(e) => (false, format!("{e:#}")),
                        });
                        open_folder(&self.exports_dir());
                    }
                });
                application_table(ui, "apply_rows", &rows);
            }
            None => {
                ui.weak("Aquí aparecerá el ANTES y el DESPUÉS real (releído de la BD) cuando apliques.");
            }
        }
    }

    // ───────────────────────── Historial ─────────────────────────
    pub fn ui_history(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Historial de aplicaciones");
            if ui.button("Recargar").clicked() {
                self.apps_dirty = true;
            }
        });
        if self.apps.is_empty() {
            ui.label("Todavía no se ha aplicado nada.");
            return;
        }
        let avail = ui.available_height();
        let mut clicked = None;
        TableBuilder::new(ui)
            .id_salt("apps")
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .max_scroll_height(avail * 0.4)
            .column(Column::auto().at_least(40.0))
            .column(Column::auto().at_least(140.0))
            .column(Column::auto().at_least(80.0))
            .column(Column::auto().at_least(80.0))
            .column(Column::auto().at_least(80.0))
            .column(Column::auto().at_least(90.0))
            .column(Column::remainder())
            .header(20.0, |mut h| {
                for t in ["#", "Fecha", "Tipo", "Usuario BD", "Filas OK", "Omitidas", "Revertida"] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(20.0, self.apps.len(), |mut row| {
                    let a = &self.apps[row.index()];
                    row.set_selected(self.selected_app == Some(a.id));
                    row.col(|ui| {
                        ui.label(a.id.to_string());
                    });
                    row.col(|ui| {
                        ui.label(&a.applied_at);
                    });
                    row.col(|ui| {
                        ui.label(if a.kind == "REVERTIR" { format!("REVERTIR #{}", a.ref_application.unwrap_or(0)) } else { a.kind.clone() });
                    });
                    row.col(|ui| {
                        ui.label(&a.db_user);
                    });
                    row.col(|ui| {
                        ui.label(a.rows_ok.to_string());
                    });
                    row.col(|ui| {
                        ui.label(a.rows_skipped.to_string());
                    });
                    row.col(|ui| {
                        let rev = self.apps.iter().any(|x| x.kind == "REVERTIR" && x.ref_application == Some(a.id));
                        ui.label(if rev { "sí" } else { "" });
                    });
                    if row.response().clicked() {
                        clicked = Some(a.id);
                    }
                });
            });
        if let Some(id) = clicked {
            self.select_app(id);
        }
        ui.separator();
        if let Some(id) = self.selected_app {
            let info = self.apps.iter().find(|a| a.id == id).cloned();
            let rows = self.app_rows.clone();
            ui.horizontal(|ui| {
                ui.strong(format!("Detalle de la aplicación #{id}"));
                if ui.button("Exportar CSV").clicked() {
                    let p = self.exports_dir().join(format!("aplicacion_{id}_{}.csv", stamp()));
                    self.toast = Some(match export::application_csv(&rows, &p) {
                        Ok(()) => (true, format!("Exportado: {}", p.display())),
                        Err(e) => (false, format!("{e:#}")),
                    });
                    open_folder(&self.exports_dir());
                }
                if ui.button("Exportar HTML").clicked() {
                    let p = self.exports_dir().join(format!("aplicacion_{id}_{}.html", stamp()));
                    self.toast = Some(match export::application_html(&format!("Aplicación #{id}"), &rows, &p) {
                        Ok(()) => (true, format!("Exportado: {}", p.display())),
                        Err(e) => (false, format!("{e:#}")),
                    });
                    open_folder(&self.exports_dir());
                }
                let already = self.apps.iter().any(|x| x.kind == "REVERTIR" && x.ref_application == Some(id));
                let revertible = info.as_ref().is_some_and(|a| a.kind == "APLICAR" && a.rows_ok > 0) && !already;
                if ui.add_enabled(revertible && self.busy.is_none(), egui::Button::new("Revertir esta aplicación…")).clicked() {
                    self.ask_login(LoginPurpose::Revert(id));
                }
                if already {
                    ui.weak("(ya revertida)");
                }
            });
            application_table(ui, "hist_rows", &rows);
        }
    }

    // ───────────────────────── Agente / tablas NAS ─────────────────────────
    pub fn ui_agent(&mut self, ui: &mut egui::Ui) {
        let stale = self.agent_view.as_ref().is_none_or(|(t, _)| t.elapsed() > std::time::Duration::from_secs(5));
        if stale {
            self.agent_view = Some((std::time::Instant::now(), crate::app::load_agent_view()));
        }
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(5));
        let view = self.agent_view.as_ref().map(|(_, v)| v.clone()).unwrap_or_default();

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("Tablas NAS_BOX / NAS_FILE");
            ui.label("Compilado por caja y por archivo (nombre, páginas, totales de la caja, ruta de origen y fechas de modificación) en la misma BD de DESD.");
            ui.horizontal(|ui| {
                if ui.add_enabled(self.busy.is_none(), egui::Button::new("Crear tablas NAS…")).clicked() {
                    self.ask_login(LoginPurpose::CreateNasTables);
                }
                if ui.add_enabled(self.busy.is_none() && !self.scanning, egui::Button::new("Sincronizar ahora…")).on_hover_text("Escanea y sube una vez, con el login que indiques. El servicio hace esto solo, cada N minutos.").clicked() {
                    self.save_config();
                    self.ask_login(LoginPurpose::SyncNow);
                }
            });
            ui.weak("Crear tablas requiere un login con permiso de DDL (una sola vez). El script equivalente va en nas_schema.sql, para que lo ejecute el DBA.");

            ui.add_space(12.0);
            ui.separator();
            ui.horizontal(|ui| {
                ui.heading("Servicio de Windows «DESDExtractorAgent»");
                if ui.button("Actualizar").clicked() {
                    self.agent_view = None;
                }
            });
            let color = match view.service.as_str() {
                "en ejecución" => GREEN,
                "detenido" => AMBER,
                _ => GRAY,
            };
            ui.horizontal(|ui| {
                ui.label("Estado del servicio:");
                ui.colored_label(color, view.service.as_str());
            });
            if view.service == "no instalado" {
                ui.weak("Instálalo con instalar-agente.ps1 (como administrador). Ahí también se guarda la clave SQL del agente en el Credential Manager.");
            }

            match (&view.status, &view.status_error) {
                (Some(s), _) => {
                    let g = |k: &str| s.get(k).and_then(|v| v.as_str()).unwrap_or("—").to_string();
                    let num = |k: &str| s.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
                    ui.add_space(6.0);
                    egui::Grid::new("agent_status").num_columns(2).spacing([20.0, 6.0]).show(ui, |ui| {
                        ui.label("Estado del agente");
                        ui.strong(g("state"));
                        ui.end_row();
                        ui.label("Último ciclo");
                        let ok = s.get("last_ok").and_then(|v| v.as_bool());
                        let dur = s.get("duration_secs").and_then(|v| v.as_f64()).map(|d| format!(" · {d:.1} s")).unwrap_or_default();
                        ui.colored_label(
                            match ok {
                                Some(true) => GREEN,
                                Some(false) => RED,
                                None => GRAY,
                            },
                            format!("{}{dur}", g("last_end")),
                        );
                        ui.end_row();
                        ui.label("Próximo ciclo");
                        ui.label(g("next_run"));
                        ui.end_row();
                        ui.label("Vigente en las tablas");
                        ui.label(format!("{} cajas · {} PDFs · {} páginas", n(num("boxes")), n(num("files")), n(num("pages"))));
                        ui.end_row();
                        ui.label("Subido en el último ciclo");
                        ui.label(format!(
                            "{} cajas, {} archivos nuevos/cambiados, {} archivos y {} cajas desactivados, {} recientes pospuestos",
                            num("boxes_upserted"),
                            num("files_upserted"),
                            num("files_deactivated"),
                            num("boxes_deactivated"),
                            num("recent_skipped")
                        ));
                        ui.end_row();
                    });
                    if let Some(e) = s.get("last_error").and_then(|v| v.as_str()) {
                        ui.colored_label(RED, format!("Último error: {e}"));
                    }
                    if let Some(w) = s.get("warnings").and_then(|v| v.as_array()) {
                        for w in w.iter().filter_map(|w| w.as_str()) {
                            ui.colored_label(AMBER, format!("ATENCIÓN {w}"));
                        }
                    }
                    if let Some(r) = s.get("roots").and_then(|v| v.as_array()) {
                        ui.add_space(6.0);
                        ui.strong("Recursos");
                        for r in r {
                            let label = r.get("label").and_then(|v| v.as_str()).unwrap_or("?");
                            if r.get("complete").and_then(|v| v.as_bool()).unwrap_or(false) {
                                ui.colored_label(GREEN, format!("✔ {label}"));
                            } else {
                                let e = r.get("error").and_then(|v| v.as_str()).unwrap_or("escaneo incompleto");
                                ui.colored_label(RED, format!("✘ {label} — {e}"));
                            }
                        }
                    }
                }
                (None, Some(e)) => {
                    ui.weak(e.as_str());
                }
                _ => {}
            }
            ui.add_space(8.0);
            ui.weak(format!("Registros: {}", desd_core::config::agent_dir().join("logs").display()));
            if ui.button("Abrir carpeta del agente").clicked() {
                let d = desd_core::config::agent_dir();
                let _ = std::fs::create_dir_all(&d);
                open_folder(&d);
            }
        });
    }

    // ───────────────────────── Login admin ─────────────────────────
    pub fn ui_login(&mut self, ctx: &egui::Context) {
        let Some(d) = self.login.as_mut() else { return };
        let mut submit = false;
        let mut cancel = false;
        let title = match d.purpose {
            LoginPurpose::TestSql => "Probar conexión SQL",
            LoginPurpose::Review => "Revisar contra la BD (solo lectura)",
            LoginPurpose::Apply => "Aplicar cambios a la BD",
            LoginPurpose::Revert(_) => "Revertir aplicación",
            LoginPurpose::CreateNasTables => "Crear tablas NAS_BOX / NAS_FILE",
            LoginPurpose::SyncNow => "Sincronizar ahora con NAS_BOX / NAS_FILE",
        };
        let need_confirm = matches!(d.purpose, LoginPurpose::Apply | LoginPurpose::Revert(_) | LoginPurpose::CreateNasTables);
        let (sel_rows, sel_pages) = {
            let s: Vec<_> = self.review_rows.iter().filter(|r| r.selected && r.action == Action::Update).collect();
            (s.len(), s.iter().map(|r| r.delta_items().unwrap_or(0)).sum::<i64>())
        };
        egui::Window::new(title).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
            ui.label(format!("Servidor {}:{} · BD {}", self.cfg.sql.host, self.cfg.sql.port, self.cfg.sql.database));
            ui.label("Inicia sesión con el usuario admin de la BD. La clave solo se usa en esta operación y no se guarda.");
            ui.add_space(6.0);
            egui::Grid::new("login").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                ui.label("Usuario");
                ui.add(egui::TextEdit::singleline(&mut d.user).desired_width(220.0));
                ui.end_row();
                ui.label("Clave");
                let r = ui.add(egui::TextEdit::singleline(&mut d.password).password(true).desired_width(220.0));
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !need_confirm {
                    submit = true;
                }
                ui.end_row();
            });
            match d.purpose {
                LoginPurpose::Apply => {
                    ui.add_space(6.0);
                    ui.colored_label(AMBER, format!("Se actualizarán {} fila(s) de result_status (Δ páginas {}).", n(sel_rows as i64), n(sel_pages)));
                    ui.horizontal(|ui| {
                        ui.label("Escribe APLICAR para confirmar:");
                        ui.add(egui::TextEdit::singleline(&mut d.confirm).desired_width(110.0));
                    });
                }
                LoginPurpose::Revert(id) => {
                    ui.add_space(6.0);
                    ui.colored_label(AMBER, format!("Se restaurarán los valores ANTES de la aplicación #{id} (solo en filas que sigan con el valor aplicado)."));
                    ui.horizontal(|ui| {
                        ui.label("Escribe REVERTIR para confirmar:");
                        ui.add(egui::TextEdit::singleline(&mut d.confirm).desired_width(110.0));
                    });
                }
                LoginPurpose::CreateNasTables => {
                    ui.add_space(6.0);
                    ui.colored_label(AMBER, "Se crearán (solo si faltan) las tablas NAS_BOX y NAS_FILE y las vistas NAS_FILE_V y NAS_BOX_RESULT_V. No se modifica result_status ni ninguna tabla existente.");
                    ui.horizontal(|ui| {
                        ui.label("Escribe CREAR para confirmar:");
                        ui.add(egui::TextEdit::singleline(&mut d.confirm).desired_width(110.0));
                    });
                }
                LoginPurpose::SyncNow => {
                    ui.add_space(6.0);
                    ui.colored_label(AMBER, "Escanea la red y escribe SOLO en NAS_BOX / NAS_FILE (nunca en result_status). Necesita que las tablas ya existan.");
                }
                _ => {}
            }
            if let Some(e) = &d.error {
                ui.colored_label(RED, e.as_str());
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Continuar").clicked() {
                    submit = true;
                }
                if ui.button("Cancelar").clicked() {
                    cancel = true;
                }
            });
        });
        if cancel {
            if let Some(mut d) = self.login.take() {
                d.password.clear();
            }
        } else if submit {
            let d = self.login.as_mut().unwrap();
            let expected = match d.purpose {
                LoginPurpose::Apply => Some("APLICAR"),
                LoginPurpose::Revert(_) => Some("REVERTIR"),
                LoginPurpose::CreateNasTables => Some("CREAR"),
                _ => None,
            };
            if d.user.trim().is_empty() || d.password.is_empty() {
                d.error = Some("Indica usuario y clave.".into());
            } else if expected.is_some_and(|e| d.confirm.trim() != e) {
                d.error = Some(format!("Escribe {} para confirmar.", expected.unwrap()));
            } else {
                self.run_login();
            }
        }
    }
}

fn application_table(ui: &mut egui::Ui, id: &str, rows: &[ApplicationRow]) {
    TableBuilder::new(ui)
        .id_salt(id)
        .striped(true)
        .resizable(true)
        .column(Column::auto().at_least(80.0))
        .column(Column::auto().at_least(70.0))
        .column(Column::auto().at_least(90.0))
        .column(Column::auto().at_least(100.0))
        .column(Column::auto().at_least(100.0))
        .column(Column::auto().at_least(110.0))
        .column(Column::auto().at_least(100.0))
        .column(Column::remainder().clip(true))
        .header(22.0, |mut h| {
            for t in ["Caja", "result_id", "ANTES files", "ANTES páginas", "DESPUÉS files", "DESPUÉS páginas", "Resultado", "Detalle"] {
                h.col(|ui| {
                    ui.strong(t);
                });
            }
        })
        .body(|body| {
            body.rows(20.0, rows.len(), |mut row| {
                let r = &rows[row.index()];
                let col = match r.outcome.as_str() {
                    "APLICADA" => GREEN,
                    _ => RED,
                };
                row.col(|ui| {
                    ui.label(&r.box_key);
                });
                row.col(|ui| {
                    ui.label(r.result_id.to_string());
                });
                row.col(|ui| {
                    ui.label(o(r.before_files));
                });
                row.col(|ui| {
                    ui.label(o(r.before_items));
                });
                row.col(|ui| {
                    ui.label(o(r.after_files));
                });
                row.col(|ui| {
                    ui.label(o(r.after_items));
                });
                row.col(|ui| {
                    ui.colored_label(col, &r.outcome);
                });
                row.col(|ui| {
                    ui.label(&r.detail);
                });
            });
        });
}

#[allow(dead_code)]
fn _unused(_: LoginDialog) {}
