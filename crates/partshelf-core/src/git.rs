//! The Git layer. Every operation runs the installed `git` (and `git-lfs`)
//! programs, so the projects stay ordinary repositories that any other Git
//! client can use too.
//!
//! Large files are kept "on the server" until they are needed: a clone holds
//! only small LFS pointers, and [`Repo::fetch_file`] downloads one file.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;

use crate::config::Config;

const LFS_POINTER_PREFIX: &str = "version https://git-lfs.github.com/spec/v1";
/// A pointer file is tiny; anything larger is real content.
const LFS_POINTER_MAX: u64 = 1024;

/// What surrounds every Git call: sign-in for HTTPS and the author of versions.
#[derive(Debug, Clone, Default)]
pub struct GitEnv {
    vars: Vec<(String, String)>,
}

impl GitEnv {
    /// Builds the environment from the settings. `login` is the signed-in
    /// user's name, used for HTTPS sign-in with the API token.
    pub fn from_config(config: &Config, login: &str) -> Self {
        let mut vars = Vec::new();
        let token = config.effective_token();
        if !config.use_ssh && config.has_server() && !token.is_empty() {
            // The token travels in the environment, not on the command line,
            // so it does not show up in the process list.
            let user = if login.is_empty() { "token" } else { login };
            let basic = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{token}"));
            vars.push(("GIT_CONFIG_COUNT".into(), "1".into()));
            vars.push(("GIT_CONFIG_KEY_0".into(), format!("http.{}/.extraheader", config.base_url())));
            vars.push(("GIT_CONFIG_VALUE_0".into(), format!("Authorization: Basic {basic}")));
        }
        if !config.author_name.trim().is_empty() {
            vars.push(("GIT_AUTHOR_NAME".into(), config.author_name.trim().into()));
            vars.push(("GIT_COMMITTER_NAME".into(), config.author_name.trim().into()));
        }
        if !config.author_email.trim().is_empty() {
            vars.push(("GIT_AUTHOR_EMAIL".into(), config.author_email.trim().into()));
            vars.push(("GIT_COMMITTER_EMAIL".into(), config.author_email.trim().into()));
        }
        Self { vars }
    }

    /// Adds one variable. Used by tests and for one-off settings.
    pub fn with(mut self, key: &str, value: &str) -> Self {
        self.vars.push((key.into(), value.into()));
        self
    }
}

fn command(dir: Option<&Path>, env: &GitEnv) -> Command {
    let mut cmd = Command::new("git");
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::null())
        // Never wait for a password on a terminal nobody can see.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    for (key, value) in &env.vars {
        cmd.env(key, value);
    }
    hide_console(&mut cmd);
    cmd
}

/// On Windows a console program started from a window opens a console of its own.
#[cfg(windows)]
fn hide_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_cmd: &mut Command) {}

fn finish(output: Output, what: &str) -> Result<Vec<u8>> {
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
    bail!("git {what} failed: {detail}")
}

fn run_bytes<I, S>(dir: Option<&Path>, env: &GitEnv, args: I) -> Result<Vec<u8>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<_> = args.into_iter().map(|a| a.as_ref().to_os_string()).collect();
    let what = args
        .iter()
        .find(|a| !a.to_string_lossy().starts_with('-') && !a.to_string_lossy().contains('='))
        .map(|a| a.to_string_lossy().to_string())
        .unwrap_or_default();
    let output = command(dir, env)
        .args(&args)
        .output()
        .context("git could not be started: is Git installed and on the PATH?")?;
    finish(output, &what)
}

fn run<I, S>(dir: Option<&Path>, env: &GitEnv, args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    Ok(String::from_utf8_lossy(&run_bytes(dir, env, args)?).into_owned())
}

/// The versions of Git and Git LFS, or an error that says which one is missing.
pub fn check_tools() -> Result<(String, String)> {
    let env = GitEnv::default();
    let git = run(None, &env, ["--version"])?.trim().to_string();
    let lfs = run(None, &env, ["lfs", "version"])
        .map_err(|_| anyhow!("Git LFS is not installed: install it from git-lfs.com"))?
        .trim()
        .to_string();
    Ok((git, lfs))
}

/// The `.gitattributes` text that sends the given extensions through LFS,
/// whatever their letter case.
pub fn gitattributes(extensions: &[String]) -> String {
    let mut text = String::from("# Written by Partshelf: these files are stored as whole versions through Git LFS.\n");
    for extension in extensions {
        let extension = extension.trim().trim_start_matches('.');
        if extension.is_empty() {
            continue;
        }
        let mut pattern = String::from("*.");
        for ch in extension.chars() {
            if ch.is_ascii_alphabetic() {
                pattern.push('[');
                pattern.push(ch.to_ascii_lowercase());
                pattern.push(ch.to_ascii_uppercase());
                pattern.push(']');
            } else {
                pattern.push(ch);
            }
        }
        text.push_str(&format!("{pattern} filter=lfs diff=lfs merge=lfs -text\n"));
    }
    text
}

/// How a file in the folder differs from the last saved version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Not saved as a version yet.
    New,
    /// Changed since the last version.
    Modified,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    /// Path inside the project, with `/` between the parts.
    pub path: String,
    pub is_dir: bool,
    /// Size of the content, also for a file that is not downloaded.
    pub size: u64,
    /// True while only the LFS pointer is here and the content is on the server.
    pub on_server_only: bool,
}

#[derive(Debug, Clone)]
pub struct Version {
    /// 1 for the oldest version.
    pub number: u32,
    pub commit: String,
    pub author: String,
    /// `2026-12-17 14:35`
    pub date: String,
    pub comment: String,
    /// The file's path at that version (it may have been renamed since).
    pub path: String,
}

/// What a background check against the server found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Incoming {
    /// Versions on the server that this computer does not have yet.
    pub versions: u32,
    /// Files those versions touch, by project path.
    pub files: Vec<String>,
    /// True when the versions were taken over into the folder.
    pub applied: bool,
    /// Versions of this computer that went out to the server during the check.
    pub sent: u32,
}

/// What the history says about one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileInfo {
    /// Saved versions, renames and moves included.
    pub versions: u32,
    /// The newest version: `2026-12-17 14:35`, who, and its comment.
    pub date: String,
    pub author: String,
    pub comment: String,
    /// The first version.
    pub created: String,
    pub created_by: String,
}

/// A file checked out on the server (a Git LFS lock): only its owner saves
/// new versions of it until it is checked in again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lock {
    pub id: String,
    pub path: String,
    /// The server account that holds it.
    pub owner: String,
    /// `2026-12-17 14:35` (UTC)
    pub since: String,
}

/// Reads the locks `git lfs locks --json` and `git lfs lock --json` print: a
/// list, or a single lock.
pub fn parse_locks(json: &str) -> Result<Vec<Lock>> {
    #[derive(serde::Deserialize)]
    struct Owner {
        #[serde(default)]
        name: String,
    }
    #[derive(serde::Deserialize)]
    struct Raw {
        #[serde(default)]
        id: String,
        path: String,
        #[serde(default)]
        owner: Option<Owner>,
        #[serde(default)]
        locked_at: String,
    }
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Shape {
        Many(Vec<Raw>),
        One(Raw),
    }
    let json = json.trim();
    if json.is_empty() {
        return Ok(Vec::new());
    }
    let raw = match serde_json::from_str::<Shape>(json).context("read the server's check-outs")? {
        Shape::Many(list) => list,
        Shape::One(one) => vec![one],
    };
    Ok(raw
        .into_iter()
        .map(|r| Lock {
            id: r.id,
            path: r.path,
            owner: r.owner.map(|o| o.name).unwrap_or_default(),
            since: r.locked_at.chars().take(16).collect::<String>().replace('T', " "),
        })
        .collect())
}

/// A file that was deleted and can be brought back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deleted {
    pub path: String,
    /// The version that deleted it; the file is in the one before.
    pub commit: String,
    pub author: String,
    /// `2026-12-17 14:35`
    pub date: String,
}

#[derive(Debug, Clone)]
pub struct Repo {
    pub path: PathBuf,
    pub env: GitEnv,
}

impl Repo {
    pub fn open(path: impl Into<PathBuf>, env: GitEnv) -> Self {
        Self { path: path.into(), env }
    }

    pub fn is_repo(path: &Path) -> bool {
        path.join(".git").exists()
    }

    fn git<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        run(Some(&self.path), &self.env, args)
    }

    /// Clones a project. Large files stay on the server until they are opened.
    pub fn clone_from(url: &str, dest: &Path, env: GitEnv) -> Result<Self> {
        if dest.exists() && std::fs::read_dir(dest).map(|mut d| d.next().is_some()).unwrap_or(false) {
            bail!("{} already exists and is not empty", dest.display());
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let clone_env = env.clone().with("GIT_LFS_SKIP_SMUDGE", "1");
        run(None, &clone_env, [OsStr::new("clone"), OsStr::new(url), dest.as_os_str()])?;
        let repo = Self::open(dest, env);
        repo.git(["lfs", "install", "--local", "--skip-smudge"])?;
        Ok(repo)
    }

    /// Starts a new project in an empty or missing folder, with its first version.
    pub fn init(dest: &Path, lfs_extensions: &[String], env: GitEnv) -> Result<Self> {
        std::fs::create_dir_all(dest).with_context(|| format!("create {}", dest.display()))?;
        if Self::is_repo(dest) {
            bail!("{} is already a project", dest.display());
        }
        let repo = Self::open(dest, env);
        repo.git(["init", "-b", "main"])?;
        repo.git(["lfs", "install", "--local", "--skip-smudge"])?;
        std::fs::write(dest.join(".gitattributes"), gitattributes(lfs_extensions))
            .context("write .gitattributes")?;
        repo.git(["add", "--", ".gitattributes"])?;
        repo.git(["commit", "-m", "Create project"])?;
        Ok(repo)
    }

    pub fn set_remote(&self, url: &str) -> Result<()> {
        if self.remote_url().is_some() {
            self.git(["remote", "set-url", "origin", url])?;
        } else {
            self.git(["remote", "add", "origin", url])?;
        }
        Ok(())
    }

    pub fn remote_url(&self) -> Option<String> {
        self.git(["remote", "get-url", "origin"]).ok().map(|s| s.trim().to_string())
    }

    /// The files and folders in one folder of the project, folders first.
    pub fn list_dir(&self, rel: &str) -> Result<Vec<Entry>> {
        let dir = self.abs(rel);
        let mut entries = Vec::new();
        for item in std::fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
            let item = item?;
            let name = item.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let meta = item.metadata()?;
            let path = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let (size, on_server_only) = if meta.is_file() {
                match pointer_size(&item.path(), meta.len()) {
                    Some(size) => (size, true),
                    None => (meta.len(), false),
                }
            } else {
                (0, false)
            };
            entries.push(Entry { name, path, is_dir: meta.is_dir(), size, on_server_only });
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(entries)
    }

    /// Every file and folder of the project whose name contains `query`,
    /// ignoring case, sorted by path.
    pub fn find(&self, query: &str) -> Result<Vec<Entry>> {
        let query = query.trim().to_lowercase();
        let mut found = Vec::new();
        let mut folders = vec![String::new()];
        while let Some(dir) = folders.pop() {
            for entry in self.list_dir(&dir)? {
                if entry.is_dir {
                    folders.push(entry.path.clone());
                }
                if entry.name.to_lowercase().contains(&query) {
                    found.push(entry);
                }
            }
        }
        found.sort_by_key(|e| e.path.to_lowercase());
        Ok(found)
    }

    /// Files that differ from the last saved version, by project path.
    pub fn changes(&self) -> Result<HashMap<String, Change>> {
        let out = self.git(["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
        let mut changes = HashMap::new();
        let mut parts = out.split('\0');
        while let Some(part) = parts.next() {
            if part.len() < 4 {
                continue;
            }
            let (code, path) = part.split_at(3);
            let code = code.trim_end();
            if code.starts_with('R') || code.starts_with('C') {
                // A rename or copy is followed by the path it came from.
                parts.next();
            }
            let change = if code == "??" { Change::New } else { Change::Modified };
            changes.insert(path.to_string(), change);
        }
        Ok(changes)
    }

    /// How many versions each file has, by project path.
    pub fn version_counts(&self) -> Result<HashMap<String, u32>> {
        Ok(self.file_info()?.into_iter().map(|(path, info)| (path, info.versions)).collect())
    }

    /// The history of every file in one pass, by its current path. A file
    /// that was renamed or moved keeps the versions it had under its old name.
    pub fn file_info(&self) -> Result<HashMap<String, FileInfo>> {
        let out = match self.git(["log", "-M", "--name-status", "-z", "--format=%x1e%an%x1f%aI%x1f%s%x1f"]) {
            Ok(out) => out,
            // A project without any version yet.
            Err(_) => return Ok(HashMap::new()),
        };
        let mut info: HashMap<String, FileInfo> = HashMap::new();
        // Old name -> the name it has now, filled while walking back in time.
        let mut renamed: HashMap<String, String> = HashMap::new();
        let resolve = |renamed: &HashMap<String, String>, path: &str| -> String {
            let mut path = path.to_string();
            let mut hops = 0;
            while let Some(next) = renamed.get(&path) {
                path = next.clone();
                hops += 1;
                if hops > 64 {
                    break;
                }
            }
            path
        };
        for record in out.split('\x1e').filter(|r| !r.trim().is_empty()) {
            let fields: Vec<&str> = record.splitn(4, '\x1f').collect();
            if fields.len() < 4 {
                continue;
            }
            let date: String = fields[1].chars().take(16).collect::<String>().replace('T', " ");
            let mut tokens = fields[3].split('\0').map(|t| t.trim_matches('\n')).filter(|t| !t.is_empty());
            while let Some(status) = tokens.next() {
                let path = if status.starts_with('R') || status.starts_with('C') {
                    let (Some(old), Some(new)) = (tokens.next(), tokens.next()) else { break };
                    let current = resolve(&renamed, new);
                    if status.starts_with('R') {
                        renamed.insert(old.to_string(), current.clone());
                    }
                    current
                } else {
                    let Some(path) = tokens.next() else { break };
                    if status.starts_with('D') {
                        continue;
                    }
                    resolve(&renamed, path)
                };
                let entry = info.entry(path).or_default();
                if entry.versions == 0 {
                    entry.date = date.clone();
                    entry.author = fields[0].to_string();
                    entry.comment = fields[2].to_string();
                }
                entry.versions += 1;
                entry.created = date.clone();
                entry.created_by = fields[0].to_string();
            }
        }
        Ok(info)
    }

    /// Versions that exist here and have not reached the server yet.
    /// `None` when the project has no server copy to compare with.
    pub fn unsent(&self) -> Option<u32> {
        self.git(["rev-list", "--count", "@{upstream}..HEAD"])
            .ok()
            .and_then(|s| s.trim().parse().ok())
    }

    /// The versions of one file, newest first.
    pub fn versions(&self, path: &str) -> Result<Vec<Version>> {
        let out = self.git([
            "log",
            "--follow",
            "--name-only",
            "--format=%x1e%H%x1f%an%x1f%aI%x1f%s%x1f",
            "--",
            path,
        ])?;
        let mut versions = Vec::new();
        for record in out.split('\x1e').filter(|r| !r.trim().is_empty()) {
            let fields: Vec<&str> = record.split('\x1f').collect();
            if fields.len() < 5 {
                continue;
            }
            let at_path = fields[4].lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or(path);
            versions.push(Version {
                number: 0,
                commit: fields[0].trim().to_string(),
                author: fields[1].to_string(),
                date: fields[2].chars().take(16).collect::<String>().replace('T', " "),
                comment: fields[3].to_string(),
                path: at_path.to_string(),
            });
        }
        // `--follow` also follows a copy back to its original. A copy starts
        // its own history, so stop at the first older name that still exists.
        let current: std::collections::HashSet<String> =
            self.git(["ls-files", "-z"])?.split('\0').filter(|p| !p.is_empty()).map(str::to_string).collect();
        if let Some(cut) = versions.iter().position(|v| v.path != path && current.contains(&v.path)) {
            versions.truncate(cut);
        }
        let total = versions.len() as u32;
        for (index, version) in versions.iter_mut().enumerate() {
            version.number = total - index as u32;
        }
        Ok(versions)
    }

    /// Saves a version. `paths` limits it to some files; `None` saves every change.
    /// Returns `false` when there was nothing to save.
    pub fn save(&self, paths: Option<&[String]>, comment: &str) -> Result<bool> {
        let comment = if comment.trim().is_empty() { "Save" } else { comment.trim() };
        match paths {
            None => {
                self.git(["add", "-A"])?;
                if self.git(["diff", "--cached", "--quiet"]).is_ok() {
                    return Ok(false);
                }
                self.git(["commit", "-m", comment])?;
            }
            Some(paths) => {
                let mut add = vec!["add".to_string(), "-A".into(), "--".into()];
                add.extend(paths.iter().cloned());
                self.git(&add)?;
                let mut check = vec!["diff".to_string(), "--cached".into(), "--quiet".into(), "--".into()];
                check.extend(paths.iter().cloned());
                if self.git(&check).is_ok() {
                    return Ok(false);
                }
                let mut commit = vec!["commit".to_string(), "-m".into(), comment.to_string(), "--".into()];
                commit.extend(paths.iter().cloned());
                self.git(&commit)?;
            }
        }
        Ok(true)
    }

    /// Sends the saved versions to the server.
    pub fn send(&self) -> Result<()> {
        if self.remote_url().is_none() {
            bail!("this project has no server copy yet");
        }
        self.git(["push", "-u", "origin", "HEAD"])?;
        Ok(())
    }

    /// Brings in the versions others saved. Large files stay on the server.
    pub fn receive(&self) -> Result<()> {
        if self.remote_url().is_none() {
            return Ok(());
        }
        self.git(["fetch", "origin"])?;
        let branch = self.git(["rev-parse", "--abbrev-ref", "HEAD"])?.trim().to_string();
        let remote = format!("origin/{branch}");
        if self.git(["rev-parse", "--verify", "--quiet", &remote]).is_err() {
            // The server copy is still empty.
            return Ok(());
        }
        self.git(["merge", "--ff-only", &remote]).map_err(|_| {
            anyhow!(
                "the server and this computer both have new versions of this project; \
                 that needs a manual merge with a Git client"
            )
        })?;
        Ok(())
    }

    /// Downloads the content of one file that is on the server only.
    /// Looks for new versions on the server and takes them over when that is
    /// safe: only when nothing in the folder is unsaved and the history allows
    /// a fast-forward. Otherwise the versions are only reported. Versions saved
    /// here that have not reached the server yet are sent along the way.
    pub fn check_server(&self) -> Result<Incoming> {
        let mut found = Incoming::default();
        if self.remote_url().is_none() {
            return Ok(found);
        }
        self.git(["fetch", "--quiet", "origin"])?;
        let branch = self.git(["rev-parse", "--abbrev-ref", "HEAD"])?.trim().to_string();
        let remote = format!("origin/{branch}");
        if self.git(["rev-parse", "--verify", "--quiet", &remote]).is_err() {
            // The server copy is still empty.
            return Ok(found);
        }
        let count = |range: &str| -> Result<u32> {
            Ok(self.git(["rev-list", "--count", range])?.trim().parse().unwrap_or(0))
        };
        let behind = count(&format!("HEAD..{remote}"))?;
        let ahead = count(&format!("{remote}..HEAD"))?;
        if behind == 0 {
            if ahead > 0 {
                self.send()?;
                found.sent = ahead;
            }
            return Ok(found);
        }
        found.versions = behind;
        found.files = self
            .git(["diff", "--name-only", "-z", &format!("HEAD...{remote}")])?
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect();
        if ahead == 0 && self.changes()?.is_empty() {
            self.git(["merge", "--ff-only", "--quiet", &remote])?;
            found.applied = true;
        }
        Ok(found)
    }

    pub fn fetch_file(&self, path: &str) -> Result<()> {
        self.git(["lfs", "pull", "--include", path])?;
        Ok(())
    }

    /// Writes the content one version of a file had to `dest`.
    pub fn export_version(&self, version: &Version, dest: &Path) -> Result<()> {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let rev_path = format!("{}:{}", version.commit, version.path);
        let mut bytes = run_bytes(Some(&self.path), &self.env, ["cat-file", "blob", rev_path.as_str()])?;
        // Git holds only a pointer for an LFS file. `git lfs smudge` turns it
        // into the content, downloading it when it is not here yet.
        if bytes.len() as u64 <= LFS_POINTER_MAX && bytes.starts_with(LFS_POINTER_PREFIX.as_bytes()) {
            bytes = self.smudge(&bytes, &version.path)?;
        }
        if dest.exists() {
            make_writable(dest);
        }
        std::fs::write(dest, bytes).with_context(|| format!("write {}", dest.display()))?;
        Ok(())
    }

    /// Turns an LFS pointer into the content it stands for.
    fn smudge(&self, pointer: &[u8], path: &str) -> Result<Vec<u8>> {
        use std::io::Write as _;
        let mut child = command(Some(&self.path), &self.env)
            .args(["lfs", "smudge", "--", path])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("git lfs could not be started")?;
        // The pointer is far smaller than a pipe buffer, so this cannot block.
        child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("git lfs has no input"))?
            .write_all(pointer)
            .context("hand the pointer to git lfs")?;
        finish(child.wait_with_output().context("wait for git lfs")?, "lfs smudge")
    }

    /// Makes an old version the current one again, as a new version on top.
    pub fn restore(&self, version: &Version, path: &str) -> Result<bool> {
        self.export_version(version, &self.abs(path))?;
        let name = path.rsplit('/').next().unwrap_or(path);
        self.save(Some(&[path.to_string()]), &format!("Restore version {} of {name}", version.number))
    }

    /// Creates a folder. Git keeps no empty folders, so it gets a placeholder file.
    pub fn new_folder(&self, rel: &str) -> Result<()> {
        let dir = self.abs(rel);
        if dir.exists() {
            bail!("{rel} already exists");
        }
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        std::fs::write(dir.join(".gitkeep"), "").context("write the folder placeholder")?;
        self.save(Some(&[format!("{rel}/.gitkeep")]), &format!("Add folder {rel}"))?;
        Ok(())
    }

    /// Copies files from elsewhere into a folder of the project.
    /// Returns the project paths of the copies.
    pub fn import(&self, files: &[PathBuf], rel_dir: &str) -> Result<Vec<String>> {
        let mut added = Vec::new();
        for file in files {
            let name = file
                .file_name()
                .ok_or_else(|| anyhow!("{} has no file name", file.display()))?
                .to_string_lossy()
                .to_string();
            let rel = if rel_dir.is_empty() { name } else { format!("{rel_dir}/{name}") };
            if file.is_dir() {
                self.import_dir(file, &rel, &mut added)?;
                continue;
            }
            if !file.is_file() {
                bail!("{} is neither a file nor a folder", file.display());
            }
            let dest = self.abs(&rel);
            if dest != *file {
                std::fs::copy(file, &dest)
                    .with_context(|| format!("copy {} into the project", file.display()))?;
            }
            added.push(rel);
        }
        Ok(added)
    }

    /// Copies a folder with everything in it, except hidden files and folders.
    /// An empty folder gets a placeholder, so it is kept.
    fn import_dir(&self, dir: &Path, rel: &str, added: &mut Vec<String>) -> Result<()> {
        if self.path.starts_with(dir) {
            bail!("{} holds the project itself", dir.display());
        }
        let dest = self.abs(rel);
        std::fs::create_dir_all(&dest).with_context(|| format!("create {}", dest.display()))?;
        let mut any = false;
        let mut items: Vec<_> = std::fs::read_dir(dir)
            .with_context(|| format!("read {}", dir.display()))?
            .flatten()
            .collect();
        items.sort_by_key(|i| i.file_name());
        for item in items {
            let name = item.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let child = format!("{rel}/{name}");
            let kind = item.file_type()?;
            if kind.is_dir() {
                self.import_dir(&item.path(), &child, added)?;
                any = true;
            } else if kind.is_file() {
                std::fs::copy(item.path(), self.abs(&child))
                    .with_context(|| format!("copy {} into the project", item.path().display()))?;
                added.push(child);
                any = true;
            }
        }
        if !any {
            std::fs::write(dest.join(".gitkeep"), "").context("write the folder placeholder")?;
            added.push(format!("{rel}/.gitkeep"));
        }
        Ok(())
    }

    /// Renames or moves a file or folder, as a new version. The history
    /// follows it. Something not saved yet is only moved on disk.
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.move_many(&[(from.to_string(), to.to_string())])
    }

    /// Renames or moves several files and folders as one version. Everything
    /// is checked first, so either all of them move or none.
    pub fn move_many(&self, moves: &[(String, String)]) -> Result<()> {
        let moves: Vec<&(String, String)> = moves.iter().filter(|(from, to)| from != to).collect();
        if moves.is_empty() {
            return Ok(());
        }
        let mut targets = std::collections::HashSet::new();
        for (from, to) in &moves {
            if to.starts_with(&format!("{from}/")) {
                bail!("a folder cannot be moved into itself");
            }
            if !self.abs(from).exists() {
                bail!("{from} does not exist");
            }
            if self.abs(to).exists() || !targets.insert(to.as_str()) {
                bail!("{to} already exists");
            }
        }
        let mut tracked_any = false;
        for (from, to) in &moves {
            let target = self.abs(to);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
            }
            if self.git(["ls-files", "--", from])?.trim().is_empty() {
                std::fs::rename(self.abs(from), &target).with_context(|| format!("move {from} to {to}"))?;
            } else {
                self.git(["mv", "--", from, to])?;
                tracked_any = true;
            }
        }
        if !tracked_any {
            return Ok(());
        }
        // Only the moves go into the version: changes in the files that are
        // not saved yet stay unsaved.
        let comment = if let [(from, to)] = moves.as_slice() {
            let (old_dir, old_name) = split(from);
            let (new_dir, new_name) = split(to);
            if old_dir == new_dir {
                format!("Rename {old_name} to {new_name}")
            } else if new_dir.is_empty() {
                format!("Move {old_name} to the top folder")
            } else {
                format!("Move {old_name} to {new_dir}")
            }
        } else {
            let dirs: std::collections::HashSet<&str> = moves.iter().map(|(_, to)| split(to).0).collect();
            match dirs.into_iter().collect::<Vec<_>>().as_slice() {
                [""] => format!("Move {} items to the top folder", moves.len()),
                [dir] => format!("Move {} items to {dir}", moves.len()),
                _ => format!("Move {} items", moves.len()),
            }
        };
        self.git(["commit", "-m", &comment])?;
        Ok(())
    }

    /// Copies a file or folder inside the project and saves the copy as a new
    /// file with its own history. A file that is only on the server is copied
    /// as such, without downloading it.
    pub fn copy(&self, from: &str, to: &str) -> Result<()> {
        let (source, target) = (self.abs(from), self.abs(to));
        if !source.exists() {
            bail!("{from} does not exist");
        }
        if target.exists() {
            bail!("{to} already exists");
        }
        if to.starts_with(&format!("{from}/")) {
            bail!("a folder cannot be copied into itself");
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let mut added = Vec::new();
        if source.is_dir() {
            self.import_dir(&source, to, &mut added)?;
        } else {
            std::fs::copy(&source, &target).with_context(|| format!("copy {from}"))?;
            make_writable(&target);
            added.push(to.to_string());
        }
        let name = split(from).1;
        self.save(Some(&added), &format!("Copy {name} to {to}"))?;
        Ok(())
    }

    /// Makes the content of `source`, a file from elsewhere, the new version
    /// of `path`. Returns false when the content is the same as before.
    pub fn replace_with(&self, path: &str, source: &Path, comment: &str) -> Result<bool> {
        let target = self.abs(path);
        if !target.is_file() {
            bail!("{path} is not a file in the project");
        }
        if source == target {
            bail!("that is the file itself");
        }
        make_writable(&target);
        std::fs::copy(source, &target).with_context(|| format!("copy {}", source.display()))?;
        let comment = if comment.trim().is_empty() {
            let from = source.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            format!("New version of {} from {from}", split(path).1)
        } else {
            comment.trim().to_string()
        };
        self.save(Some(&[path.to_string()]), &comment)
    }

    /// Bytes the downloaded large files take in the project's Git folder:
    /// the current versions that were opened, and older ones.
    pub fn lfs_storage(&self) -> u64 {
        dir_size(&self.path.join(".git").join("lfs").join("objects"))
    }

    /// Removes the downloaded copies of old versions of large files that the
    /// server keeps, and returns the bytes freed. Current versions and
    /// anything not sent to the server yet stay.
    pub fn prune(&self) -> Result<u64> {
        let before = self.lfs_storage();
        let mut args = vec![
            "-c",
            "lfs.fetchrecentrefsdays=0",
            "-c",
            "lfs.fetchrecentcommitsdays=0",
            "-c",
            "lfs.fetchrecentremoterefs=false",
            "-c",
            "lfs.pruneoffsetdays=0",
            "lfs",
            "prune",
        ];
        // Ask an HTTP server whether it really has each copy before deleting it.
        if self.remote_url().is_some_and(|url| url.starts_with("http")) {
            args.push("--verify-remote");
        }
        self.git(args)?;
        Ok(before.saturating_sub(self.lfs_storage()))
    }

    /// Makes a large file "only on the server" again: the folder keeps a small
    /// placeholder and the downloaded copy is deleted. Only for a file with no
    /// unsaved changes whose version has reached the server. Returns the bytes freed.
    pub fn free_up(&self, path: &str) -> Result<u64> {
        let attr = self.git(["check-attr", "filter", "--", path])?;
        if !attr.trim_end().ends_with(": lfs") {
            bail!("{path} is kept in full in every copy of the project; only large files can stay on the server");
        }
        if self.changes()?.contains_key(path) {
            bail!("{path} has changes that are not saved as a version yet");
        }
        if self.unsent() != Some(0) {
            bail!("send this project's versions to the server first (Sync)");
        }
        let pointer = run_bytes(Some(&self.path), &self.env, ["cat-file", "blob", &format!(":{path}")])?;
        let text = String::from_utf8_lossy(&pointer);
        let oid = text
            .lines()
            .find_map(|line| line.strip_prefix("oid sha256:"))
            .map(str::trim)
            .filter(|oid| oid.len() == 64 && oid.chars().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(|| anyhow!("{path} is not stored as a large file"))?;
        let file = self.abs(path);
        make_writable(&file);
        std::fs::write(&file, &pointer).with_context(|| format!("write {}", file.display()))?;
        // Staging the placeholder stages the same pointer as before: no change,
        // and Git stops thinking the file was edited.
        self.git(["add", "--", path])?;
        let object = self.path.join(".git").join("lfs").join("objects").join(&oid[..2]).join(&oid[2..4]).join(oid);
        let freed = std::fs::metadata(&object).map(|m| m.len()).unwrap_or(0);
        if object.exists() {
            std::fs::remove_file(&object).with_context(|| format!("remove {}", object.display()))?;
        }
        Ok(freed)
    }

    /// The files checked out on the server. Empty for a project without a server.
    pub fn locks(&self) -> Result<Vec<Lock>> {
        // Only an HTTP server keeps check-outs; a remote folder has none.
        if !self.remote_url().is_some_and(|url| url.starts_with("http")) {
            return Ok(Vec::new());
        }
        parse_locks(&self.git(["lfs", "locks", "--json"])?)
    }

    /// Checks a file out: from now on only this account saves new versions of it.
    pub fn lock(&self, path: &str) -> Result<Lock> {
        if !self.remote_url().is_some_and(|url| url.starts_with("http")) {
            bail!("check-out needs a server: this project is not on one");
        }
        let out = self.git(["lfs", "lock", "--json", "--", path])?;
        parse_locks(&out)?.into_iter().next().ok_or_else(|| anyhow!("the server did not confirm the check-out"))
    }

    /// Checks a file in again. `force` also ends someone else's check-out,
    /// where the server allows it (an administrator of the project).
    pub fn unlock(&self, path: &str, force: bool) -> Result<()> {
        if force {
            self.git(["lfs", "unlock", "--force", "--", path])?;
        } else {
            self.git(["lfs", "unlock", "--", path])?;
        }
        Ok(())
    }

    /// Files deleted in earlier versions that are not in the project now,
    /// newest first. Folder placeholders are left out.
    pub fn deleted(&self) -> Result<Vec<Deleted>> {
        let out = self.git([
            "log",
            "--diff-filter=D",
            "-M",
            "--name-only",
            "-z",
            "--format=%x1e%H%x1f%an%x1f%aI%x1f",
        ])?;
        let current: std::collections::HashSet<String> = self
            .git(["ls-files", "-z"])?
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect();
        let mut seen = std::collections::HashSet::new();
        let mut found = Vec::new();
        for record in out.split('\x1e').filter(|r| !r.trim().is_empty()) {
            let fields: Vec<&str> = record.splitn(4, '\x1f').collect();
            if fields.len() < 4 {
                continue;
            }
            for path in fields[3].split(['\0', '\n']).map(str::trim).filter(|p| !p.is_empty()) {
                if path.ends_with(".gitkeep") || current.contains(path) || !seen.insert(path.to_string()) {
                    continue;
                }
                found.push(Deleted {
                    path: path.to_string(),
                    commit: fields[0].trim().to_string(),
                    author: fields[1].to_string(),
                    date: fields[2].chars().take(16).collect::<String>().replace('T', " "),
                });
            }
        }
        Ok(found)
    }

    /// Brings a deleted file back as it was before it was deleted, as a new version.
    pub fn undelete(&self, deleted: &Deleted) -> Result<()> {
        if self.abs(&deleted.path).exists() {
            bail!("{} exists again; rename it first", deleted.path);
        }
        let before = Version {
            number: 0,
            commit: format!("{}^", deleted.commit),
            author: String::new(),
            date: String::new(),
            comment: String::new(),
            path: deleted.path.clone(),
        };
        self.export_version(&before, &self.abs(&deleted.path))?;
        let name = deleted.path.rsplit('/').next().unwrap_or(&deleted.path);
        self.save(Some(std::slice::from_ref(&deleted.path)), &format!("Restore deleted {name}"))?;
        Ok(())
    }

    /// Removes a file or folder, as a new version. Older versions keep it.
    pub fn delete(&self, path: &str) -> Result<()> {
        self.delete_many(&[path.to_string()])
    }

    /// Removes several files and folders as one version.
    pub fn delete_many(&self, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut tracked = Vec::new();
        for path in paths {
            if !self.git(["ls-files", "--", path])?.trim().is_empty() {
                tracked.push(path.clone());
            }
        }
        for path in paths {
            let abs = self.abs(path);
            if abs.is_dir() {
                std::fs::remove_dir_all(&abs).with_context(|| format!("remove {}", abs.display()))?;
            } else if abs.exists() {
                std::fs::remove_file(&abs).with_context(|| format!("remove {}", abs.display()))?;
            }
        }
        // Something that was never saved is only removed from the folder.
        let comment = match tracked.as_slice() {
            [] => return Ok(()),
            [path] => format!("Delete {path}"),
            _ => format!("Delete {} items", tracked.len()),
        };
        self.save(Some(&tracked), &comment)?;
        Ok(())
    }

    /// The place on disk of a project path.
    pub fn abs(&self, rel: &str) -> PathBuf {
        let mut path = self.path.clone();
        for part in rel.split('/').filter(|p| !p.is_empty()) {
            path.push(part);
        }
        path
    }
}

/// If the file is an LFS pointer, the size of the content it stands for.
fn pointer_size(file: &Path, len: u64) -> Option<u64> {
    if len > LFS_POINTER_MAX {
        return None;
    }
    let text = std::fs::read_to_string(file).ok()?;
    if !text.starts_with(LFS_POINTER_PREFIX) {
        return None;
    }
    text.lines()
        .find_map(|line| line.strip_prefix("size "))
        .and_then(|size| size.trim().parse().ok())
}

/// Marks a file read-only, so an old version is not edited by mistake.
/// Splits a project path into its folder and its name.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// Bytes of all files under `dir`; 0 when it does not exist.
pub fn dir_size(dir: &Path) -> u64 {
    let Ok(items) = std::fs::read_dir(dir) else { return 0 };
    items
        .flatten()
        .map(|item| match item.file_type() {
            Ok(kind) if kind.is_dir() => dir_size(&item.path()),
            Ok(kind) if kind.is_file() => item.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

/// Deletes a folder with everything in it, read-only files included.
pub fn remove_tree(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    fn unlock(dir: &Path) {
        if let Ok(items) = std::fs::read_dir(dir) {
            for item in items.flatten() {
                let path = item.path();
                make_writable(&path);
                if path.is_dir() {
                    unlock(&path);
                }
            }
        }
    }
    unlock(dir);
    std::fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()))
}

pub fn make_read_only(file: &Path) {
    if let Ok(meta) = std::fs::metadata(file) {
        let mut permissions = meta.permissions();
        permissions.set_readonly(true);
        let _ = std::fs::set_permissions(file, permissions);
    }
}

fn make_writable(file: &Path) {
    if let Ok(meta) = std::fs::metadata(file) {
        let mut permissions = meta.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(file, permissions);
    }
}

#[cfg(test)]
mod tests {
    use super::gitattributes;

    #[test]
    fn attributes_match_any_letter_case() {
        let text = gitattributes(&["stl".to_string(), ".3mf".to_string(), " ".to_string()]);
        assert!(text.contains("*.[sS][tT][lL] filter=lfs diff=lfs merge=lfs -text\n"));
        assert!(text.contains("*.3[mM][fF] filter=lfs"));
        assert_eq!(text.lines().filter(|l| l.starts_with('*')).count(), 2);
    }
}
