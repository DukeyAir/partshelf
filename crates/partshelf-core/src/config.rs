//! Settings, stored as TOML in the user's configuration folder.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// File extensions that are stored through Git LFS, as whole file versions.
pub const DEFAULT_LFS_EXTENSIONS: [&str; 10] = [
    "stl", "3mf", "step", "stp", "iges", "igs", "obj", "glb", "pdf", "zip",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Base address of the server, for example `https://git.example.org`.
    pub forgejo_url: String,
    /// User or organisation that owns the project repositories.
    /// Empty means the signed-in user.
    pub owner: String,
    /// API token. When empty, the `PARTSHELF_TOKEN` environment variable is used.
    pub token: String,
    /// Clone and push over SSH instead of HTTPS.
    pub use_ssh: bool,
    /// Folder that holds the local copies of the projects.
    pub workspace: PathBuf,
    /// Program that opens CAD files. Empty means the system's default program.
    pub cad_program: String,
    /// SolidCraft's command-line program, which draws the previews of meshes
    /// and STEP files. Empty means `solidcraft-cli` on the `PATH`.
    pub solidcraft_cli: String,
    /// Name and e-mail written into versions. Empty means Git's own settings.
    pub author_name: String,
    pub author_email: String,
    /// Extensions stored through Git LFS in new projects.
    pub lfs_extensions: Vec<String>,
    /// Show the files as a list with columns instead of tiles.
    pub list_view: bool,
    /// Whether the Partshelf panel of a host program (SolidCraft) is open.
    pub host_panel_open: bool,
}

impl Default for Config {
    fn default() -> Self {
        let workspace = dirs::document_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Partshelf");
        Self {
            forgejo_url: String::new(),
            owner: String::new(),
            token: String::new(),
            use_ssh: false,
            workspace,
            cad_program: String::new(),
            solidcraft_cli: String::new(),
            author_name: String::new(),
            author_email: String::new(),
            lfs_extensions: DEFAULT_LFS_EXTENSIONS.iter().map(|e| e.to_string()).collect(),
            list_view: false,
            host_panel_open: true,
        }
    }
}

impl Config {
    /// The folder for the settings file. `PARTSHELF_HOME` overrides it, which
    /// keeps tests and a second profile away from the real settings.
    pub fn home() -> PathBuf {
        if let Some(dir) = std::env::var_os("PARTSHELF_HOME") {
            return PathBuf::from(dir);
        }
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("partshelf")
    }

    /// The folder old versions are written to when they are opened.
    pub fn cache_dir() -> PathBuf {
        if let Some(dir) = std::env::var_os("PARTSHELF_HOME") {
            return PathBuf::from(dir).join("cache");
        }
        dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("partshelf")
    }

    fn file() -> PathBuf {
        Self::home().join("config.toml")
    }

    /// Reads the settings. A missing file gives the defaults.
    pub fn load() -> Self {
        std::fs::read_to_string(Self::file())
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let file = Self::file();
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let text = toml::to_string_pretty(self).context("encode the settings")?;
        std::fs::write(&file, text).with_context(|| format!("write {}", file.display()))?;
        restrict_to_owner(&file);
        Ok(())
    }

    /// The token from the settings, or from `PARTSHELF_TOKEN`.
    pub fn effective_token(&self) -> String {
        if !self.token.trim().is_empty() {
            return self.token.trim().to_string();
        }
        std::env::var("PARTSHELF_TOKEN").unwrap_or_default().trim().to_string()
    }

    /// The server address without a trailing slash.
    pub fn base_url(&self) -> String {
        self.forgejo_url.trim().trim_end_matches('/').to_string()
    }

    pub fn has_server(&self) -> bool {
        !self.base_url().is_empty()
    }
}

/// The settings file can hold a token, so only its owner may read it.
#[cfg(unix)]
fn restrict_to_owner(file: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_to_owner(_file: &std::path::Path) {}
