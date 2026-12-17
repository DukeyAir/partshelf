//! Partshelf: a project and file browser for CAD data, backed by Git + Git LFS
//! on a Forgejo (or Gitea) server.
//!
//! This crate holds everything that does not draw: configuration, the Git
//! layer, the Forgejo API client and the preview pictures. The browser itself
//! is the `partshelf-egui` crate.

pub mod config;
pub mod forgejo;
pub mod git;
pub mod thumbs;

/// Formats a byte count for people: `1.4 MB`.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::human_size;

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1_400_000), "1.4 MB");
        assert_eq!(human_size(52_000_000_000), "52.0 GB");
    }
}
