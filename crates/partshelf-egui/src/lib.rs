//! The Partshelf browser as an egui widget.
//!
//! The standalone app puts it in a window of its own; a host such as SolidCraft
//! draws it into one of its panels:
//!
//! ```ignore
//! let browser = partshelf_egui::Browser::new(ctx);
//! // every frame:
//! browser.show(ui);
//! for file in browser.take_opened() { /* open it in the host */ }
//! ```

mod browser;

pub use browser::Browser;
pub use partshelf_core as core;

/// Whether the host should show the browser's panel, as last remembered,
/// without creating a [`Browser`].
pub fn host_panel_open() -> bool {
    partshelf_core::config::Config::load().host_panel_open
}

/// Remembers whether the host shows the browser's panel, without a [`Browser`].
pub fn remember_host_panel_open(open: bool) -> anyhow::Result<()> {
    let mut config = partshelf_core::config::Config::load();
    if config.host_panel_open != open {
        config.host_panel_open = open;
        config.save()?;
    }
    Ok(())
}
