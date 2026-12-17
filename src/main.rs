//! Partshelf as a program of its own: the browser in a window.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use partshelf_egui::Browser;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Partshelf")
            .with_inner_size([1180.0, 720.0])
            .with_min_inner_size([760.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native("Partshelf", options, Box::new(|cc| Ok(Box::new(App(Browser::new(&cc.egui_ctx))))))
}

struct App(Browser);

impl eframe::App for App {
    fn ui(&mut self, ui: &mut eframe::egui::Ui, _frame: &mut eframe::Frame) {
        self.0.show(ui);
    }
}
