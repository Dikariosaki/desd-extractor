//! Piezas de interfaz compartidas.

use eframe::egui::{self, Color32, RichText};

/// Interruptor de encendido/apagado. Devuelve `true` si el usuario lo pulsó (no cambia `on` por su cuenta).
pub fn toggle(ui: &mut egui::Ui, on: bool) -> egui::Response {
    let size = ui.spacing().interact_size.y * egui::vec2(2.4, 1.25);
    let (rect, mut response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, ui.is_enabled(), on, ""));
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool_responsive(response.id, on);
        let radius = 0.5 * rect.height();
        let off = Color32::from_rgb(80, 80, 86);
        let lit = Color32::from_rgb(60, 160, 90);
        let fill = if on { lit } else { off };
        ui.painter().rect_filled(rect, radius, if ui.is_enabled() { fill } else { fill.gamma_multiply(0.5) });
        let x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), t);
        ui.painter().circle_filled(egui::pos2(x, rect.center().y), 0.75 * radius, Color32::WHITE);
    }
    response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    response
}

/// Tarjeta con un número grande. Devuelve `true` si se pulsó «Ver».
pub fn card(ui: &mut egui::Ui, title: &str, value: &str, color: Color32, hint: &str, action: bool) -> bool {
    let mut clicked = false;
    egui::Frame::group(ui.style()).inner_margin(12.0).show(ui, |ui| {
        ui.set_width(200.0);
        ui.set_min_height(92.0);
        ui.vertical(|ui| {
            ui.weak(title);
            ui.label(RichText::new(value).size(28.0).strong().color(color));
            ui.weak(hint);
            if action {
                clicked = ui.button("Ver").clicked();
            }
        });
    });
    clicked
}
