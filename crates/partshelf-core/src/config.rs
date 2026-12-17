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
    /// Save a version, and send it, whenever the host program (SolidCraft)
    /// saves a file of a project, if the file changed.
    pub version_on_host_save: bool,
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
            version_on_host_save: true,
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

    /// Writes the settings. A token goes into the system's keyring (Secret
    /// Service, Keychain, Credential Manager) when there is one, and only
    /// then into the file, which only its owner can read.
    pub fn save(&self) -> Result<()> {
        let file = Self::file();
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let mut on_disk = self.clone();
        let token = self.token.trim();
        if !token.is_empty() && self.has_server() && keyring::store(&self.base_url(), token).is_ok() {
            on_disk.token.clear();
        }
        let text = toml::to_string_pretty(&on_disk).context("encode the settings")?;
        write_private(&file, &text).with_context(|| format!("write {}", file.display()))?;
        Ok(())
    }

    /// The token: from the settings, else from the system's keyring, else
    /// from `PARTSHELF_TOKEN`.
    pub fn effective_token(&self) -> String {
        if !self.token.trim().is_empty() {
            return self.token.trim().to_string();
        }
        if self.has_server()
            && let Some(token) = keyring::load(&self.base_url())
        {
            return token;
        }
        std::env::var("PARTSHELF_TOKEN").unwrap_or_default().trim().to_string()
    }

    /// Whether a token for this server is kept in the system's keyring.
    pub fn token_in_keyring(&self) -> bool {
        self.has_server() && keyring::load(&self.base_url()).is_some()
    }

    /// Removes this server's token from the keyring and the settings.
    pub fn forget_token(&mut self) -> Result<()> {
        self.token.clear();
        if self.has_server() {
            keyring::remove(&self.base_url())?;
        }
        self.save()
    }

    /// The server address without a trailing slash.
    pub fn base_url(&self) -> String {
        self.forgejo_url.trim().trim_end_matches('/').to_string()
    }

    pub fn has_server(&self) -> bool {
        !self.base_url().is_empty()
    }
}

/// The settings file can hold a token, so only its owner may read it, from
/// the moment it is created.
#[cfg(unix)]
fn write_private(file: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut out = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(file)?;
    out.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    out.write_all(text.as_bytes())
}

#[cfg(not(unix))]
fn write_private(file: &std::path::Path, text: &str) -> std::io::Result<()> {
    std::fs::write(file, text)
}

/// The tokens in the system's keyring, one per server address. Set
/// `PARTSHELF_NO_KEYRING` to leave the keyring alone (tests do).
mod keyring {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use anyhow::Result;

    const SERVICE: &str = "partshelf";

    /// Looked-up tokens, so every Git call does not ask the keyring again.
    static CACHE: Mutex<Option<HashMap<String, Option<String>>>> = Mutex::new(None);

    fn off() -> bool {
        std::env::var_os("PARTSHELF_NO_KEYRING").is_some()
    }

    fn entry(server: &str) -> Result<keyring::Entry> {
        Ok(keyring::Entry::new(SERVICE, server)?)
    }

    fn remember(server: &str, token: Option<String>) {
        if let Ok(mut cache) = CACHE.lock() {
            cache.get_or_insert_with(HashMap::new).insert(server.to_string(), token);
        }
    }

    pub fn load(server: &str) -> Option<String> {
        if off() {
            return None;
        }
        if let Ok(cache) = CACHE.lock()
            && let Some(known) = cache.as_ref().and_then(|c| c.get(server))
        {
            return known.clone();
        }
        let token = entry(server).ok().and_then(|e| e.get_password().ok()).filter(|t| !t.trim().is_empty());
        remember(server, token.clone());
        token
    }

    pub fn store(server: &str, token: &str) -> Result<()> {
        if off() {
            anyhow::bail!("the keyring is turned off");
        }
        entry(server)?.set_password(token)?;
        remember(server, Some(token.to_string()));
        Ok(())
    }

    /// Removes the server's token. Without a keyring there is none to remove.
    pub fn remove(server: &str) -> Result<()> {
        remember(server, None);
        if off() {
            return Ok(());
        }
        match entry(server).map(|e| e.delete_credential()) {
            Ok(Err(keyring::Error::NoEntry | keyring::Error::PlatformFailure(_) | keyring::Error::NoStorageAccess(_)))
            | Ok(Ok(()))
            | Err(_) => Ok(()),
            Ok(Err(error)) => Err(error.into()),
        }
    }
}
