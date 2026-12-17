//! The browser in a side column of another program, as a host such as
//! SolidCraft shows it: `cargo run --example side_panel`.

use eframe::egui;
use partshelf_egui::Browser;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("Partshelf in a side panel").with_inner_size([1100.0, 720.0]),
        ..Default::default()
    };
    eframe::run_native(
        "partshelf-side-panel",
        options,
        Box::new(|cc| {
            let mut browser = Browser::new(&cc.egui_ctx);
            browser.set_open_in_host(true);
            Ok(Box::new(Host { browser, opened: Vec::new() }))
        }),
    )
}

struct Host {
    browser: Browser,
    opened: Vec<String>,
}

impl eframe::App for Host {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::left("host-side").default_size(340.0).min_size(260.0).show(ui, |ui| self.browser.show(ui));
        for file in self.browser.take_opened() {
            self.opened.push(file.display().to_string());
        }
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("The host's own view");
            ui.label("Files opened in the browser arrive here:");
            for file in &self.opened {
                ui.monospace(file);
            }
        });
    }
}
