//! Aspecto de la aplicación: colores de modo claro y oscuro, tipografía y piezas que se repiten.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use desd_core::config::default_dir;
use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Frame, Margin, RichText, Sense, Stroke, TextStyle};

pub struct Palette {
    pub bg: Color32,
    pub side: Color32,
    pub card: Color32,
    pub line: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub accent_soft: Color32,
    pub on_accent: Color32,
    pub green: Color32,
    pub green_soft: Color32,
    pub amber: Color32,
    pub amber_soft: Color32,
    pub red: Color32,
    pub red_soft: Color32,
    pub field: Color32,
    pub track: Color32,
}

const fn rgb(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

const LIGHT: Palette = Palette {
    bg: rgb(0xf4f5f7),
    side: rgb(0xffffff),
    card: rgb(0xffffff),
    line: rgb(0xdde1e7),
    text: rgb(0x1b2028),
    muted: rgb(0x5d6775),
    accent: rgb(0x1f6feb),
    accent_soft: rgb(0xe8f0fe),
    on_accent: rgb(0xffffff),
    green: rgb(0x17774a),
    green_soft: rgb(0xe3f4ea),
    amber: rgb(0x8a5b00),
    amber_soft: rgb(0xfff1d1),
    red: rgb(0xbd2c34),
    red_soft: rgb(0xfde8e9),
    field: rgb(0xffffff),
    track: rgb(0xe6e8ec),
};

const DARK: Palette = Palette {
    bg: rgb(0x14161a),
    side: rgb(0x1a1d23),
    card: rgb(0x1f232a),
    line: rgb(0x313741),
    text: rgb(0xe9ebef),
    muted: rgb(0xa0a9b4),
    accent: rgb(0x5b96ff),
    accent_soft: rgb(0x1d2d4a),
    on_accent: rgb(0x0b1220),
    green: rgb(0x55cc92),
    green_soft: rgb(0x16352a),
    amber: rgb(0xeab04c),
    amber_soft: rgb(0x3a2d12),
    red: rgb(0xf0767a),
    red_soft: rgb(0x3d1f23),
    field: rgb(0x15181d),
    track: rgb(0x2b3038),
};

static IS_DARK: AtomicBool = AtomicBool::new(false);

pub fn is_dark() -> bool {
    IS_DARK.load(Ordering::Relaxed)
}

pub fn pal() -> &'static Palette {
    if is_dark() {
        &DARK
    } else {
        &LIGHT
    }
}

fn choice_path() -> std::path::PathBuf {
    default_dir().join("tema.txt")
}

/// Tipografía del sistema (Segoe UI) y tema guardado. Se llama una vez al arrancar.
pub fn init(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let windir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_default();
    let mut load = |name: &str, file: &str| {
        let data = std::fs::read(windir.join("Fonts").join(file)).ok()?;
        fonts.font_data.insert(name.into(), Arc::new(egui::FontData::from_owned(data)));
        Some(name.to_string())
    };
    let (regular, bold, mono) = (load("ui", "segoeui.ttf"), load("ui-bold", "segoeuib.ttf"), load("ui-mono", "consola.ttf"));
    if let Some(f) = regular {
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, f);
    }
    if let Some(f) = mono {
        fonts.families.entry(FontFamily::Monospace).or_default().insert(0, f);
    }
    // «bold» existe siempre: sin Segoe queda igual que la letra normal.
    let mut family = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    if let Some(f) = bold {
        family.insert(0, f);
    }
    fonts.families.insert(bold_family(), family);
    ctx.set_fonts(fonts);
    apply(ctx, std::fs::read_to_string(choice_path()).is_ok_and(|t| t.trim() == "oscuro"));
}

/// Cambia de modo y lo recuerda para la próxima vez.
pub fn choose(ctx: &egui::Context, dark: bool) {
    apply(ctx, dark);
    let _ = std::fs::create_dir_all(default_dir());
    let _ = std::fs::write(choice_path(), if dark { "oscuro" } else { "claro" });
}

fn apply(ctx: &egui::Context, dark: bool) {
    IS_DARK.store(dark, Ordering::Relaxed);
    let p = pal();
    let theme = if dark { egui::Theme::Dark } else { egui::Theme::Light };
    ctx.set_theme(theme);

    let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.panel_fill = p.bg;
    v.window_fill = p.card;
    v.window_stroke = Stroke::new(1.0, p.line);
    v.window_corner_radius = CornerRadius::same(14);
    v.menu_corner_radius = CornerRadius::same(10);
    v.extreme_bg_color = p.field;
    v.faint_bg_color = p.bg;
    v.hyperlink_color = p.accent;
    v.weak_text_color = Some(p.muted);
    v.warn_fg_color = p.amber;
    v.error_fg_color = p.red;
    v.selection.bg_fill = p.accent_soft;
    v.selection.stroke = Stroke::new(1.0, p.accent);
    let w = &mut v.widgets;
    for (state, fill, stroke) in [
        (&mut w.noninteractive, p.card, p.line),
        (&mut w.inactive, p.card, p.line),
        (&mut w.hovered, p.accent_soft, p.accent),
        (&mut w.active, p.accent_soft, p.accent),
        (&mut w.open, p.accent_soft, p.line),
    ] {
        state.weak_bg_fill = fill;
        state.bg_fill = fill;
        state.bg_stroke = Stroke::new(1.0, stroke);
        state.fg_stroke = Stroke::new(1.0, p.text);
        state.corner_radius = CornerRadius::same(8);
    }
    w.inactive.bg_fill = p.track;
    ctx.set_visuals_of(theme, v);

    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(12.0, 5.0);
        s.spacing.interact_size.y = 30.0;
        s.text_styles = [
            (TextStyle::Small, FontId::new(12.0, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(14.0, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(14.0, FontFamily::Proportional)),
            (TextStyle::Heading, FontId::new(21.0, bold_family())),
            (TextStyle::Monospace, FontId::new(12.5, FontFamily::Monospace)),
        ]
        .into();
    });
}

fn bold_family() -> FontFamily {
    FontFamily::Name("bold".into())
}

pub fn bold(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(FontId::new(size, bold_family()))
}

pub fn title(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(bold(title, 21.0));
        ui.add(egui::Label::new(RichText::new(subtitle).color(pal().muted)).wrap());
    });
}

pub fn card_frame() -> Frame {
    let p = pal();
    Frame::new().fill(p.card).stroke(Stroke::new(1.0, p.line)).corner_radius(12).inner_margin(Margin::symmetric(16, 14))
}

/// Tarjeta a todo el ancho disponible.
pub fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    card_frame()
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Blue,
    Green,
    Amber,
    Red,
    Gray,
}

impl Tone {
    /// (texto, fondo)
    pub fn colors(self) -> (Color32, Color32) {
        let p = pal();
        match self {
            Tone::Blue => (p.accent, p.accent_soft),
            Tone::Green => (p.green, p.green_soft),
            Tone::Amber => (p.amber, p.amber_soft),
            Tone::Red => (p.red, p.red_soft),
            Tone::Gray => (p.muted, p.track),
        }
    }
}

/// Etiqueta redondeada de estado; responde al clic para las que llevan a otro sitio.
pub fn pill(ui: &mut egui::Ui, tone: Tone, text: &str) -> egui::Response {
    let (fg, bg) = tone.colors();
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::new(12.5, bold_family()), fg);
    let (rect, response) = ui.allocate_exact_size(galley.size() + egui::vec2(20.0, 6.0), Sense::click());
    ui.painter().rect_filled(rect, rect.height() / 2.0, bg);
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, fg);
    response
}

pub fn primary(text: &str) -> egui::Button<'static> {
    let p = pal();
    egui::Button::new(bold(text, 14.0).color(p.on_accent)).fill(p.accent).stroke(Stroke::NONE).min_size(egui::vec2(0.0, 36.0))
}

/// Filtro en forma de pastilla: el elegido va invertido.
pub fn chip(ui: &mut egui::Ui, selected: bool, text: &str) -> egui::Response {
    let p = pal();
    let (fg, bg, line) = if selected { (p.card, p.text, p.text) } else { (p.text, p.card, p.line) };
    ui.add(egui::Button::new(RichText::new(text).color(fg)).fill(bg).stroke(Stroke::new(1.0, line)).corner_radius(16))
}

/// Casilla con relleno de color; `None` = «algunas» (la de la cabecera). Devuelve la respuesta del clic.
pub fn checkbox(ui: &mut egui::Ui, on: Option<bool>) -> egui::Response {
    let p = pal();
    let (rect, response) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), Sense::click());
    let filled = on != Some(false);
    let fade = |c: Color32| if ui.is_enabled() { c } else { c.gamma_multiply(0.45) };
    let fill = fade(if filled { p.accent } else { p.field });
    let line = fade(if filled || response.hovered() { p.accent } else { p.muted });
    ui.painter().rect(rect, 5.0, fill, Stroke::new(1.5, line), egui::StrokeKind::Inside);
    let at = |x: f32, y: f32| rect.min + egui::vec2(x, y);
    let mark = Stroke::new(2.0, fade(p.on_accent));
    match on {
        Some(true) => {
            ui.painter().line_segment([at(4.5, 9.5), at(7.8, 12.5)], mark);
            ui.painter().line_segment([at(7.8, 12.5), at(13.5, 6.0)], mark);
        }
        None => {
            ui.painter().line_segment([at(5.0, 9.0), at(13.0, 9.0)], mark);
        }
        Some(false) => {}
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Dos o tres opciones excluyentes en una sola pista. Devuelve `true` si cambió.
pub fn segmented<T: Copy + PartialEq>(ui: &mut egui::Ui, current: &mut T, options: &[(T, &str)]) -> bool {
    let p = pal();
    let mut changed = false;
    Frame::new().fill(p.track).corner_radius(9).inner_margin(3).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.spacing_mut().interact_size.y = 24.0;
            for (value, label) in options {
                let on = *current == *value;
                let text = RichText::new(*label).size(13.0).color(if on { p.text } else { p.muted });
                let button = egui::Button::new(text).fill(if on { p.card } else { Color32::TRANSPARENT }).stroke(Stroke::NONE).corner_radius(7);
                if ui.add(button).clicked() && !on {
                    *current = *value;
                    changed = true;
                }
            }
        });
    });
    changed
}

/// Aviso a todo el ancho con un botón opcional. Devuelve `true` si se pulsó.
pub fn banner(ui: &mut egui::Ui, tone: Tone, strong: &str, text: &str, action: Option<&str>) -> bool {
    let (fg, bg) = tone.colors();
    let mut clicked = false;
    Frame::new().fill(bg).corner_radius(10).inner_margin(Margin::symmetric(14, 9)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let room = ui.available_width() - if action.is_some() { 170.0 } else { 0.0 };
            ui.vertical(|ui| {
                ui.set_max_width(room.max(200.0));
                ui.spacing_mut().item_spacing.y = 2.0;
                if !strong.is_empty() {
                    ui.label(bold(strong, 14.0).color(fg));
                }
                if !text.is_empty() {
                    ui.add(egui::Label::new(text).wrap());
                }
            });
            if let Some(a) = action {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| clicked = ui.button(a).clicked());
            }
        });
    });
    clicked
}

/// Paso numerado de un asistente: título, resumen y marca de «listo».
pub fn step(ui: &mut egui::Ui, width: f32, number: usize, title: &str, summary: &str, selected: bool, done: bool) -> egui::Response {
    let p = pal();
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 58.0), Sense::click());
    let line = if selected { Stroke::new(2.0, p.accent) } else { Stroke::new(1.0, if response.hovered() { p.accent } else { p.line }) };
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect(rect, 12.0, p.card, line, egui::StrokeKind::Inside);
    let centre = egui::pos2(rect.left() + 28.0, rect.center().y);
    let (circle, ink, mark) = if selected {
        (p.accent, p.on_accent, number.to_string())
    } else if done {
        (p.green_soft, p.green, String::new())
    } else {
        (p.track, p.text, number.to_string())
    };
    painter.circle_filled(centre, 14.0, circle);
    painter.text(centre, egui::Align2::CENTER_CENTER, mark, FontId::new(14.0, bold_family()), ink);
    if done && !selected {
        let tick = Stroke::new(2.0, p.green);
        painter.line_segment([centre + egui::vec2(-5.0, 0.5), centre + egui::vec2(-1.5, 4.0)], tick);
        painter.line_segment([centre + egui::vec2(-1.5, 4.0), centre + egui::vec2(5.5, -3.5)], tick);
    }
    let x = rect.left() + 52.0;
    painter.text(egui::pos2(x, rect.top() + 19.0), egui::Align2::LEFT_CENTER, title, FontId::new(14.0, bold_family()), p.text);
    painter.text(egui::pos2(x, rect.top() + 39.0), egui::Align2::LEFT_CENTER, summary, FontId::proportional(12.5), p.muted);
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Entrada del menú lateral.
pub fn nav_item(ui: &mut egui::Ui, label: &str, selected: bool, badge: usize) -> egui::Response {
    let p = pal();
    let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 36.0), Sense::click());
    if selected || response.hovered() {
        ui.painter().rect_filled(rect, 8.0, if selected { p.accent_soft } else { p.track });
    }
    let font = if selected { FontId::new(14.0, bold_family()) } else { FontId::proportional(14.0) };
    let color = if selected { p.accent } else { p.muted };
    ui.painter().text(egui::pos2(rect.left() + 10.0, rect.center().y), egui::Align2::LEFT_CENTER, label, font, color);
    if badge > 0 {
        let galley = ui.painter().layout_no_wrap(badge.to_string(), FontId::new(12.0, bold_family()), p.amber);
        let size = egui::vec2((galley.size().x + 14.0).max(22.0), 18.0);
        let pill = egui::Rect::from_center_size(egui::pos2(rect.right() - 10.0 - size.x / 2.0, rect.center().y), size);
        ui.painter().rect_filled(pill, 9.0, p.amber_soft);
        ui.painter().galley(pill.center() - galley.size() / 2.0, galley, p.amber);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Barra de avance con el carril visible (por defecto es blanco sobre blanco en modo claro).
pub fn progress(ui: &mut egui::Ui, share: f32) {
    let p = pal();
    ui.scope(|ui| {
        ui.visuals_mut().extreme_bg_color = p.track;
        ui.add(egui::ProgressBar::new(share).desired_height(10.0).fill(p.accent));
    });
}
