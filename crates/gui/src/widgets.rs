//! Piezas de interfaz compartidas.

use eframe::egui::{self, Color32};

/// Interruptor de encendido/apagado. Devuelve `true` si el usuario lo pulsó (no cambia `on` por su cuenta).
pub fn toggle(ui: &mut egui::Ui, on: bool) -> egui::Response {
    let size = egui::vec2(44.0, 24.0);
    let (rect, mut response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, ui.is_enabled(), on, ""));
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool_responsive(response.id, on);
        let radius = 0.5 * rect.height();
        // Gris medio: el botón blanco tiene que verse también en modo claro.
        let off = crate::theme::pal().muted.gamma_multiply(0.55);
        let lit = Color32::from_rgb(46, 158, 99);
        let fill = if on { lit } else { off };
        ui.painter().rect_filled(rect, radius, if ui.is_enabled() { fill } else { fill.gamma_multiply(0.5) });
        ui.painter().rect_stroke(rect, radius, egui::Stroke::new(1.0, if on { lit } else { off }), egui::StrokeKind::Inside);
        let x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), t);
        ui.painter().circle_filled(egui::pos2(x, rect.center().y), 0.75 * radius, Color32::WHITE);
    }
    response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    response
}
