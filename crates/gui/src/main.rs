#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod azure_ui;
mod home;
mod problems;
mod tabs;
mod theme;
mod widgets;
mod wizard;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default().with_inner_size([1320.0, 820.0]).with_min_inner_size([980.0, 620.0]).with_title("DESD Extractor"),
        ..Default::default()
    };
    eframe::run_native("DESD Extractor", options, Box::new(|cc| Ok(Box::new(app::App::new(cc)))))
}
