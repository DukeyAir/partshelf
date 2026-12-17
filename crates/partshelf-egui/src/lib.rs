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
