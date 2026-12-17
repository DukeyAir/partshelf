//! The Partshelf browser: projects on the left, the files of a folder as tiles
//! or a list in the middle, the details and versions of the selected file on
//! the right.
//!
//! Nothing here blocks on Git or the network: every such job runs on a worker
//! thread and reports back with a [`Msg`].

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Layout, RichText, Sense, Stroke, StrokeKind, Vec2,
};

use partshelf_core::config::Config;
use partshelf_core::forgejo::{Client, RemoteProject};
use partshelf_core::git::{self, Change, Deleted, Entry, FileInfo, GitEnv, Incoming, Lock, Repo, Version};
use partshelf_core::human_size;
use partshelf_core::thumbs::{self, Picture};

const TILE: Vec2 = Vec2::new(150.0, 158.0);
/// Narrower than this, the browser shows one column instead of three.
const COMPACT_BELOW: f32 = 640.0;
/// How often the open project is compared with the server in the background.
const CHECK_EVERY: Duration = Duration::from_secs(60);


/// What a worker thread reports when its job is done.
enum Msg {
    Login(Result<String>),
    Remote(Result<Vec<RemoteProject>>),
    RepoState {
        project: String,
        changes: HashMap<String, Change>,
        info: HashMap<String, FileInfo>,
        unsent: Option<u32>,
    },
    Versions { path: String, list: Result<Vec<Version>> },
    /// An action finished: show the text, then read the folder again.
    Done(Result<String>),
    /// A project was created or fetched: open it.
    ProjectReady(Result<String>),
    /// The server's check-outs of the open project. Not counted as busy when
    /// it comes from the background check.
    Locks { project: String, result: Result<Vec<Lock>>, counted: bool, note: Option<String> },
    /// A file is ready to be opened by the host program.
    OpenInHost(Result<PathBuf>),
    /// The background check against the server finished. Not counted as busy.
    Checked { project: String, result: Result<Incoming> },
    /// The deleted files of the open project, for the Deleted files window.
    Deleted { project: String, list: Result<Vec<Deleted>> },
    /// A preview picture is ready, or the file gives none. Not counted as busy.
    Thumb { file: PathBuf, stamp: Stamp, result: Result<Option<Picture>> },
}

/// The project paths being dragged onto a folder.
#[derive(Clone)]
struct DragItems(Vec<String>);

/// The order of the files; folders always come first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Name,
    Modified,
    Size,
    Versions,
}

/// A file's size and modification time: a preview belongs to one such state.
type Stamp = (u64, u128);

/// The preview of one file.
enum Thumb {
    Loading(Stamp),
    Ready(Stamp, egui::TextureHandle),
    Missing(Stamp),
}

impl Thumb {
    fn stamp(&self) -> Stamp {
        match self {
            Thumb::Loading(s) | Thumb::Ready(s, _) | Thumb::Missing(s) => *s,
        }
    }
}

/// The whole browser. Create it once and call [`Browser::show`] every frame.
pub struct Browser {
    config: Config,
    login: String,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    /// One Git job at a time per program, so two jobs never fight over a project.
    git_lock: Arc<Mutex<()>>,
    busy: usize,
    status: String,
    status_is_error: bool,
    tools_error: Option<String>,

    remote: Vec<RemoteProject>,
    local: Vec<String>,
    project: Option<String>,
    dir: String,
    entries: Vec<Entry>,
    changes: HashMap<String, Change>,
    info: HashMap<String, FileInfo>,
    unsent: Option<u32>,
    /// The item whose details show on the right, and the last one clicked.
    selected: Option<String>,
    /// Every selected item, `selected` among them.
    picked: BTreeSet<String>,
    search: String,
    /// Matches in the whole project while `search` is not empty.
    found: Option<Vec<Entry>>,
    sort: Sort,
    sort_descending: bool,
    /// Items marked with Copy, waiting for Paste.
    clipboard: Vec<String>,
    /// The server's check-outs (Git LFS locks) by path.
    locks: HashMap<String, Lock>,
    /// Asking before ending someone else's check-out.
    confirm_force_unlock: Option<Lock>,
    /// The version list opened from a version badge: the file and where.
    version_menu: Option<(String, egui::Pos2)>,
    /// Clean up window: bytes of downloaded large files and of read-only
    /// copies of old versions, measured when it opened.
    cleanup: Option<(u64, u64)>,
    versions_for: String,
    versions: Vec<Version>,
    comment: String,
    was_focused: bool,
    /// Files open in the host instead of an outside program: see [`Browser::take_opened`].
    open_in_host: bool,
    opened: Vec<PathBuf>,
    /// One column instead of three, in a narrow place.
    compact: bool,
    /// Versions on the server that could not be taken over automatically.
    incoming: u32,
    /// Why the last background check failed, if it did.
    check_error: Option<String>,
    last_check: Option<Instant>,
    checking: bool,
    /// Previews by absolute file path.
    thumbs: HashMap<PathBuf, Thumb>,
    /// One preview is drawn at a time: each `solidcraft-cli` run is heavy.
    thumb_lock: Arc<Mutex<()>>,
    /// A preview problem is told once, not for every file.
    thumb_error_told: bool,

    settings_open: bool,
    settings: Config,
    new_project_open: bool,
    new_project_name: String,
    new_project_description: String,
    new_folder_open: bool,
    new_folder_name: String,
    confirm_delete: Option<Vec<String>>,
    /// Rename window: the path and the new name being typed.
    rename: Option<(String, String)>,
    /// Move window: the paths, the folders they can go to, and the one chosen.
    move_to: Option<(Vec<String>, Vec<String>, String)>,
    deleted_open: bool,
    deleted: Option<Vec<Deleted>>,
}

impl Browser {
    /// Reads the settings and opens the first local project. The jobs it
    /// starts wake the window through `ctx` when they finish.
    pub fn new(ctx: &egui::Context) -> Self {
        let (tx, rx) = channel();
        let config = Config::load();
        let mut app = Self {
            settings: config.clone(),
            config,
            login: String::new(),
            tx,
            rx,
            git_lock: Arc::new(Mutex::new(())),
            busy: 0,
            status: String::new(),
            status_is_error: false,
            tools_error: git::check_tools().err().map(|e| e.to_string()),
            remote: Vec::new(),
            local: Vec::new(),
            project: None,
            dir: String::new(),
            entries: Vec::new(),
            changes: HashMap::new(),
            info: HashMap::new(),
            unsent: None,
            selected: None,
            picked: BTreeSet::new(),
            search: String::new(),
            found: None,
            sort: Sort::Name,
            sort_descending: false,
            clipboard: Vec::new(),
            locks: HashMap::new(),
            confirm_force_unlock: None,
            cleanup: None,
            version_menu: None,
            versions_for: String::new(),
            versions: Vec::new(),
            comment: String::new(),
            was_focused: true,
            open_in_host: false,
            opened: Vec::new(),
            compact: false,
            incoming: 0,
            check_error: None,
            last_check: None,
            checking: false,
            thumbs: HashMap::new(),
            thumb_lock: Arc::new(Mutex::new(())),
            thumb_error_told: false,
            settings_open: false,
            new_project_open: false,
            new_project_name: String::new(),
            new_project_description: String::new(),
            new_folder_open: false,
            new_folder_name: String::new(),
            confirm_delete: None,
            rename: None,
            move_to: None,
            deleted_open: false,
            deleted: None,
        };
        app.scan_local();
        app.connect(ctx);
        if let Some(first) = app.local.first().cloned() {
            app.open_project(ctx, &first);
        }
        app
    }

    // ----- workers ---------------------------------------------------------

    fn spawn(&mut self, ctx: &egui::Context, job: impl FnOnce() -> Msg + Send + 'static) {
        self.busy += 1;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(job());
            ctx.request_repaint();
        });
    }

    /// Runs a job that uses Git on the open project.
    fn spawn_git(
        &mut self,
        ctx: &egui::Context,
        job: impl FnOnce(&Repo) -> Msg + Send + 'static,
    ) {
        let Some(repo) = self.repo() else { return };
        let lock = self.git_lock.clone();
        self.spawn(ctx, move || {
            let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            job(&repo)
        });
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            if !matches!(msg, Msg::Checked { .. } | Msg::Thumb { .. } | Msg::Locks { counted: false, .. }) {
                self.busy = self.busy.saturating_sub(1);
            }
            match msg {
                Msg::Login(Ok(login)) => {
                    self.login = login;
                }
                Msg::Login(Err(error)) => self.fail(error),
                Msg::Remote(Ok(projects)) => self.remote = projects,
                Msg::Remote(Err(error)) => self.fail(error),
                Msg::RepoState { project, changes, info, unsent } => {
                    if self.project.as_deref() == Some(project.as_str()) {
                        self.changes = changes;
                        self.info = info;
                        self.unsent = unsent;
                    }
                }
                Msg::Versions { path, list } => {
                    if self.selected.as_deref() == Some(path.as_str()) {
                        match list {
                            Ok(list) => {
                                self.versions = list;
                                self.versions_for = path;
                            }
                            Err(error) => self.fail(error),
                        }
                    }
                }
                Msg::Done(result) => {
                    match result {
                        Ok(text) => self.say(text),
                        Err(error) => self.fail(error),
                    }
                    self.reload(ctx);
                    if self.deleted_open {
                        self.load_deleted(ctx);
                    }
                }
                Msg::Locks { project, result, counted: _, note } => {
                    if self.project.as_deref() != Some(project.as_str()) {
                        continue;
                    }
                    match result {
                        Ok(locks) => {
                            self.locks = locks.into_iter().map(|lock| (lock.path.clone(), lock)).collect();
                            if let Some(note) = note {
                                self.say(note);
                            }
                        }
                        // The background check stays quiet; a check-out the user asked for says why it failed.
                        Err(error) => {
                            if note.is_some() {
                                self.fail(error);
                            }
                        }
                    }
                }
                Msg::OpenInHost(result) => match result {
                    Ok(file) => {
                        self.say(format!("Opened {}", file.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()));
                        self.opened.push(file);
                    }
                    Err(error) => self.fail(error),
                },
                Msg::ProjectReady(result) => match result {
                    Ok(name) => {
                        self.say(format!("{name} is ready"));
                        self.scan_local();
                        self.refresh_remote(ctx);
                        self.open_project(ctx, &name);
                    }
                    Err(error) => self.fail(error),
                },
                Msg::Deleted { project, list } => {
                    if self.project.as_deref() == Some(project.as_str()) {
                        match list {
                            Ok(list) => self.deleted = Some(list),
                            Err(error) => self.fail(error),
                        }
                    }
                }
                Msg::Thumb { file, stamp, result } => {
                    if self.thumbs.get(&file).map(Thumb::stamp) != Some(stamp) {
                        continue;
                    }
                    let thumb = match result {
                        Ok(Some(picture)) => {
                            let image = egui::ColorImage::from_rgba_unmultiplied(
                                [picture.width as usize, picture.height as usize],
                                &picture.rgba,
                            );
                            let name = file.display().to_string();
                            Thumb::Ready(stamp, ctx.load_texture(name, image, egui::TextureOptions::LINEAR))
                        }
                        Ok(None) => Thumb::Missing(stamp),
                        Err(error) => {
                            if !self.thumb_error_told {
                                self.thumb_error_told = true;
                                self.fail(error);
                            }
                            Thumb::Missing(stamp)
                        }
                    };
                    self.thumbs.insert(file, thumb);
                }
                Msg::Checked { project, result } => {
                    self.checking = false;
                    if self.project.as_deref() != Some(project.as_str()) {
                        continue;
                    }
                    match result {
                        Ok(found) => {
                            self.check_error = None;
                            self.incoming = if found.applied { 0 } else { found.versions };
                            if found.applied {
                                self.say(format!(
                                    "Received {} new version(s) from the server: {}",
                                    found.versions,
                                    list_files(&found.files)
                                ));
                            } else if found.sent > 0 {
                                self.say(format!("Sent {} version(s) to the server", found.sent));
                            }
                            if found.applied || found.sent > 0 {
                                self.reload(ctx);
                            }
                        }
                        Err(error) => self.check_error = Some(format!("{error:#}")),
                    }
                }
            }
        }
    }

    /// Compares the open project with the server now and then, without
    /// showing the spinner. Skipped while another job runs.
    fn check_server(&mut self, ctx: &egui::Context) {
        let due = self.last_check.is_none_or(|t| t.elapsed() >= CHECK_EVERY);
        if !due || self.checking || self.busy > 0 || !self.config.has_server() {
            return;
        }
        let (Some(repo), Some(project)) = (self.repo(), self.project.clone()) else { return };
        self.last_check = Some(Instant::now());
        self.checking = true;
        let lock = self.git_lock.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let (result, locks) = {
                let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                (repo.check_server(), repo.locks())
            };
            let _ = tx.send(Msg::Checked { project: project.clone(), result });
            let _ = tx.send(Msg::Locks { project, result: locks, counted: false, note: None });
            ctx.request_repaint();
        });
    }

    fn say(&mut self, text: impl Into<String>) {
        self.status = text.into();
        self.status_is_error = false;
    }

    fn fail(&mut self, error: anyhow::Error) {
        self.status = format!("{error:#}");
        self.status_is_error = true;
    }

    // ----- state -----------------------------------------------------------

    fn git_env(&self) -> GitEnv {
        GitEnv::from_config(&self.config, &self.login)
    }

    fn repo(&self) -> Option<Repo> {
        let project = self.project.as_ref()?;
        Some(Repo::open(self.config.workspace.join(project), self.git_env()))
    }

    fn scan_local(&mut self) {
        let mut names = Vec::new();
        if let Ok(dir) = std::fs::read_dir(&self.config.workspace) {
            for item in dir.flatten() {
                if Repo::is_repo(&item.path()) {
                    names.push(item.file_name().to_string_lossy().to_string());
                }
            }
        }
        names.sort_by_key(|n| n.to_lowercase());
        self.local = names;
    }

    /// Signs in and reads the project list from the server.
    fn connect(&mut self, ctx: &egui::Context) {
        if !self.config.has_server() || self.config.effective_token().is_empty() {
            return;
        }
        let (base, token) = (self.config.base_url(), self.config.effective_token());
        self.spawn(ctx, move || Msg::Login(Client::new(&base, &token).and_then(|c| c.whoami())));
        self.refresh_remote(ctx);
    }

    fn refresh_remote(&mut self, ctx: &egui::Context) {
        if !self.config.has_server() || self.config.effective_token().is_empty() {
            return;
        }
        let (base, token, owner) =
            (self.config.base_url(), self.config.effective_token(), self.config.owner.clone());
        self.spawn(ctx, move || {
            Msg::Remote(Client::new(&base, &token).and_then(|c| c.list_projects(&owner)))
        });
    }

    fn open_project(&mut self, ctx: &egui::Context, name: &str) {
        self.project = Some(name.to_string());
        self.dir.clear();
        self.selected = None;
        self.picked.clear();
        self.search.clear();
        self.found = None;
        self.clipboard.clear();
        self.locks.clear();
        self.versions.clear();
        self.changes.clear();
        self.info.clear();
        self.unsent = None;
        self.incoming = 0;
        self.check_error = None;
        self.last_check = None;
        self.reload(ctx);
    }

    fn enter(&mut self, ctx: &egui::Context, dir: &str) {
        self.dir = dir.to_string();
        self.selected = None;
        self.picked.clear();
        self.search.clear();
        self.found = None;
        self.versions.clear();
        self.reload(ctx);
    }

    /// Reads the open folder again and asks Git what changed.
    fn reload(&mut self, ctx: &egui::Context) {
        let Some(repo) = self.repo() else {
            self.entries.clear();
            return;
        };
        if !repo.abs(&self.dir).is_dir() {
            self.dir.clear();
        }
        match repo.list_dir(&self.dir) {
            Ok(entries) => self.entries = entries,
            Err(error) => self.fail(error),
        }
        self.found = if self.search.trim().is_empty() { None } else { repo.find(&self.search).ok() };
        let shown: BTreeSet<String> = self.shown().iter().map(|e| e.path.clone()).collect();
        self.picked.retain(|path| shown.contains(path));
        if let Some(selected) = &self.selected
            && !shown.contains(selected) {
                self.selected = None;
                self.versions.clear();
            }
        let project = self.project.clone().unwrap_or_default();
        self.spawn_git(ctx, move |repo| Msg::RepoState {
            project,
            changes: repo.changes().unwrap_or_default(),
            info: repo.file_info().unwrap_or_default(),
            unsent: repo.unsent(),
        });
        if let Some(path) = self.selected.clone() {
            self.load_versions(ctx, path);
        }
        self.request_thumbs(ctx);
    }

    /// Asks for the previews of the files in the open folder that have none
    /// for their current state. Files that are only on the server get none.
    fn request_thumbs(&mut self, ctx: &egui::Context) {
        let Some(repo) = self.repo() else { return };
        for entry in self.shown() {
            if entry.is_dir || entry.on_server_only || !thumbs::supported(&entry.name) {
                continue;
            }
            let file = repo.abs(&entry.path);
            let Some(stamp) = thumbs::stamp(&file) else { continue };
            if self.thumbs.get(&file).map(Thumb::stamp) == Some(stamp) {
                continue;
            }
            self.thumbs.insert(file.clone(), Thumb::Loading(stamp));
            let (tx, ctx, lock) = (self.tx.clone(), ctx.clone(), self.thumb_lock.clone());
            let cli = self.config.solidcraft_cli.clone();
            std::thread::spawn(move || {
                let result = {
                    let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    thumbs::preview(&file, &cli)
                };
                let _ = tx.send(Msg::Thumb { file, stamp, result });
                ctx.request_repaint();
            });
        }
    }

    /// The preview texture of a tile, when it is ready.
    fn thumb_of(&self, entry: &Entry) -> Option<egui::TextureHandle> {
        let repo = self.repo()?;
        match self.thumbs.get(&repo.abs(&entry.path))? {
            Thumb::Ready(_, texture) => Some(texture.clone()),
            _ => None,
        }
    }

    /// Makes one item the only selected one.
    fn select(&mut self, ctx: &egui::Context, path: &str) {
        self.picked.clear();
        self.picked.insert(path.to_string());
        self.focus(ctx, path);
    }

    /// Shows the details of an item, leaving the rest of the selection as it is.
    fn focus(&mut self, ctx: &egui::Context, path: &str) {
        if self.selected.as_deref() == Some(path) {
            return;
        }
        self.selected = Some(path.to_string());
        self.versions.clear();
        self.versions_for.clear();
        self.load_versions(ctx, path.to_string());
    }

    fn load_versions(&mut self, ctx: &egui::Context, path: String) {
        self.spawn_git(ctx, move |repo| Msg::Versions { list: repo.versions(&path), path });
    }

    /// The change state of a file, or of anything inside a folder.
    fn change_of(&self, entry: &Entry) -> Option<Change> {
        if !entry.is_dir {
            return self.changes.get(&entry.path).copied();
        }
        let prefix = format!("{}/", entry.path);
        let mut found = None;
        for (path, change) in &self.changes {
            if path.starts_with(&prefix) {
                if *change == Change::Modified {
                    return Some(Change::Modified);
                }
                found = Some(*change);
            }
        }
        found
    }

    // ----- actions ---------------------------------------------------------

    fn open_entry(&mut self, ctx: &egui::Context, entry: &Entry) {
        if entry.is_dir {
            self.enter(ctx, &entry.path.clone());
            return;
        }
        let (path, on_server_only, name) = (entry.path.clone(), entry.on_server_only, entry.name.clone());
        let program = self.config.cad_program.clone();
        if on_server_only {
            self.say(format!("Downloading {name}…"));
        }
        let host = self.open_in_host && opens_in_host(&name);
        self.spawn_git(ctx, move |repo| {
            let ready = || -> Result<PathBuf> {
                if on_server_only {
                    repo.fetch_file(&path)?;
                }
                Ok(repo.abs(&path))
            };
            if host {
                return Msg::OpenInHost(ready());
            }
            Msg::Done(ready().and_then(|file| {
                launch(&program, &file)?;
                Ok(format!("Opened {name}"))
            }))
        });
    }

    fn download(&mut self, ctx: &egui::Context, entry: &Entry) {
        let (path, name) = (entry.path.clone(), entry.name.clone());
        self.say(format!("Downloading {name}…"));
        self.spawn_git(ctx, move |repo| {
            Msg::Done(repo.fetch_file(&path).map(|_| format!("Downloaded {name}")))
        });
    }

    /// Saves a version of some files (`None`: of every change) and sends it.
    /// Whether files with this name go through Git LFS in new projects.
    fn is_large_file(&self, name: &str) -> bool {
        let extension = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
        self.config.lfs_extensions.iter().any(|e| e.eq_ignore_ascii_case(&extension))
    }

    /// How a tile shows the file's check-out: `Some(true)` mine, `Some(false)` someone else's.
    fn lock_state(&self, path: &str) -> Option<bool> {
        self.lock_of(path).map(|lock| self.is_mine(lock))
    }

    /// The check-out of a file, if it has one.
    fn lock_of(&self, path: &str) -> Option<&Lock> {
        self.locks.get(path)
    }

    /// Whether this account holds the check-out.
    fn is_mine(&self, lock: &Lock) -> bool {
        !self.login.is_empty() && lock.owner.eq_ignore_ascii_case(&self.login)
    }

    /// Refuses a change to items someone else has checked out, with a message
    /// that names who. Items inside a folder count for the folder.
    fn blocked(&mut self, paths: &[String]) -> bool {
        let other = self
            .locks
            .values()
            .find(|lock| {
                !self.is_mine(lock)
                    && paths.iter().any(|path| lock.path == *path || lock.path.starts_with(&format!("{path}/")))
            })
            .cloned();
        if let Some(lock) = other {
            self.fail(anyhow!("{} is checked out by {} since {}", lock.path, lock.owner, lock.since));
            return true;
        }
        false
    }

    /// Checks a file out on the server, so only this account saves it.
    fn check_out(&mut self, ctx: &egui::Context, path: String) {
        let project = self.project.clone().unwrap_or_default();
        self.say(format!("Checking out {path}…"));
        self.spawn_git(ctx, move |repo| {
            let result = repo.lock(&path).and_then(|_| repo.locks());
            Msg::Locks { project, result, counted: true, note: Some(format!("Checked out {path}")) }
        });
    }

    /// Checks a file in again. `force` ends someone else's check-out.
    fn check_in(&mut self, ctx: &egui::Context, path: String, force: bool) {
        let project = self.project.clone().unwrap_or_default();
        self.spawn_git(ctx, move |repo| {
            let result = repo.unlock(&path, force).and_then(|_| repo.locks());
            Msg::Locks { project, result, counted: true, note: Some(format!("Checked in {path}")) }
        });
    }

    fn save(&mut self, ctx: &egui::Context, paths: Option<Vec<String>>) {
        let touched: Vec<String> = paths.clone().unwrap_or_else(|| self.changes.keys().cloned().collect());
        if self.blocked(&touched) {
            return;
        }
        let comment = std::mem::take(&mut self.comment);
        self.spawn_git(ctx, move |repo| {
            Msg::Done((|| {
                if !repo.save(paths.as_deref(), &comment)? {
                    return Ok("Nothing has changed since the last version".to_string());
                }
                Ok(send_note(repo, "Saved a new version"))
            })())
        });
    }

    fn sync(&mut self, ctx: &egui::Context) {
        self.say("Syncing…");
        self.incoming = 0;
        self.spawn_git(ctx, move |repo| {
            Msg::Done((|| {
                if repo.remote_url().is_none() {
                    return Ok("This project is only on this computer".to_string());
                }
                repo.receive()?;
                repo.send()?;
                Ok("In sync with the server".to_string())
            })())
        });
        self.refresh_remote(ctx);
    }

    fn add_files(&mut self, ctx: &egui::Context, files: Vec<PathBuf>) {
        if files.is_empty() {
            return;
        }
        let dir = self.dir.clone();
        let count = files.len();
        self.spawn_git(ctx, move |repo| {
            Msg::Done((|| {
                let added = repo.import(&files, &dir)?;
                let comment = if count == 1 {
                    format!("Add {}", added[0].rsplit('/').next().unwrap_or(&added[0]))
                } else {
                    format!("Add {count} files")
                };
                if !repo.save(Some(&added), &comment)? {
                    return Ok("These files are already saved in this state".to_string());
                }
                Ok(send_note(repo, &format!("Added {count} file(s)")))
            })())
        });
    }

    fn create_folder(&mut self, ctx: &egui::Context) {
        let name = self.new_folder_name.trim().to_string();
        if let Err(error) = check_name(&name) {
            self.fail(error);
            return;
        }
        let rel = if self.dir.is_empty() { name.clone() } else { format!("{}/{name}", self.dir) };
        self.new_folder_open = false;
        self.new_folder_name.clear();
        self.spawn_git(ctx, move |repo| {
            Msg::Done(repo.new_folder(&rel).map(|_| send_note(repo, &format!("Added folder {name}"))))
        });
    }

    /// Renames or moves a file or folder and selects it at its new place.
    fn rename_to(&mut self, ctx: &egui::Context, from: String, to: String) {
        if self.blocked(std::slice::from_ref(&from)) {
            return;
        }
        if let Err(error) = check_name(to.rsplit('/').next().unwrap_or(&to)) {
            self.fail(error);
            return;
        }
        if self.selected.as_deref() == Some(from.as_str()) {
            self.selected = Some(to.clone());
            self.versions.clear();
            self.versions_for.clear();
        }
        self.spawn_git(ctx, move |repo| {
            Msg::Done(repo.rename(&from, &to).map(|_| send_note(repo, &format!("Moved {from} to {to}"))))
        });
    }

    /// Every folder of the open project, `""` for the top one, except the
    /// given ones and what is inside them.
    fn folders_except(&self, paths: &[String]) -> Vec<String> {
        fn walk(dir: &std::path::Path, rel: &str, skip: &[String], out: &mut Vec<String>) {
            let Ok(items) = std::fs::read_dir(dir) else { return };
            let mut names: Vec<String> = items
                .flatten()
                .filter(|i| i.file_type().is_ok_and(|t| t.is_dir()))
                .map(|i| i.file_name().to_string_lossy().to_string())
                .filter(|n| !n.starts_with('.'))
                .collect();
            names.sort_by_key(|n| n.to_lowercase());
            for name in names {
                let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
                if skip.contains(&child) {
                    continue;
                }
                out.push(child.clone());
                walk(&dir.join(&name), &child, skip, out);
            }
        }
        let mut out = vec![String::new()];
        if let Some(repo) = self.repo() {
            walk(&repo.path, "", paths, &mut out);
        }
        out
    }

    fn ask_rename(&mut self, entry: &Entry) {
        self.rename = Some((entry.path.clone(), entry.name.clone()));
    }

    fn ask_move(&mut self, paths: Vec<String>) {
        let folders = self.folders_except(&paths);
        let here = paths
            .first()
            .and_then(|p| p.rsplit_once('/').map(|(dir, _)| dir.to_string()))
            .unwrap_or_default();
        self.move_to = Some((paths, folders, here));
    }

    /// Moves items into a folder (`""`: the top one) as one version.
    fn move_into(&mut self, ctx: &egui::Context, paths: Vec<String>, folder: String) {
        if self.blocked(&paths) {
            return;
        }
        let moves: Vec<(String, String)> = paths
            .into_iter()
            .filter(|path| *path != folder)
            .map(|path| {
                let name = path.rsplit('/').next().unwrap_or(&path).to_string();
                let to = if folder.is_empty() { name } else { format!("{folder}/{name}") };
                (path, to)
            })
            .filter(|(from, to)| from != to)
            .collect();
        if moves.is_empty() {
            return;
        }
        self.picked = moves.iter().map(|(_, to)| to.clone()).collect();
        if let Some(selected) = &self.selected
            && let Some((_, to)) = moves.iter().find(|(from, _)| from == selected)
        {
            self.selected = Some(to.clone());
            self.versions.clear();
            self.versions_for.clear();
        }
        let count = moves.len();
        self.spawn_git(ctx, move |repo| {
            Msg::Done(repo.move_many(&moves).map(|_| send_note(repo, &format!("Moved {count} item(s)"))))
        });
    }

    /// The items a command on `entry` applies to: the whole selection when
    /// `entry` is part of it, otherwise `entry` alone.
    fn targets(&self, entry: &Entry) -> Vec<String> {
        if self.picked.contains(&entry.path) {
            self.picked.iter().cloned().collect()
        } else {
            vec![entry.path.clone()]
        }
    }

    /// Copies the items on the clipboard into the open folder. A name that
    /// is taken gets " copy" (and a number) added.
    fn paste(&mut self, ctx: &egui::Context) {
        let Some(repo) = self.repo() else { return };
        let mut taken: BTreeSet<String> = BTreeSet::new();
        let mut copies = Vec::new();
        for from in self.clipboard.clone() {
            let name = from.rsplit('/').next().unwrap_or(&from).to_string();
            let (stem, ext) = match name.rsplit_once('.') {
                Some((stem, ext)) if !stem.is_empty() && !repo.abs(&from).is_dir() => (stem.to_string(), format!(".{ext}")),
                _ => (name.clone(), String::new()),
            };
            let at = |name: &str| if self.dir.is_empty() { name.to_string() } else { format!("{}/{name}", self.dir) };
            let mut to = at(&name);
            let mut n = 1;
            while repo.abs(&to).exists() || taken.contains(&to) {
                let suffix = if n == 1 { " copy".to_string() } else { format!(" copy {n}") };
                to = at(&format!("{stem}{suffix}{ext}"));
                n += 1;
            }
            taken.insert(to.clone());
            copies.push((from, to));
        }
        if copies.is_empty() {
            return;
        }
        let count = copies.len();
        self.spawn_git(ctx, move |repo| {
            Msg::Done((|| {
                for (from, to) in &copies {
                    repo.copy(from, to)?;
                }
                Ok(send_note(repo, &format!("Pasted {count} item(s)")))
            })())
        });
    }

    /// Asks for a file and makes it the next version of `path`.
    fn upload_version(&mut self, ctx: &egui::Context, path: String) {
        if self.blocked(std::slice::from_ref(&path)) {
            return;
        }
        let Some(source) = rfd::FileDialog::new().set_title(format!("New version of {path}")).pick_file() else {
            return;
        };
        let comment = std::mem::take(&mut self.comment);
        self.spawn_git(ctx, move |repo| {
            Msg::Done((|| {
                if !repo.replace_with(&path, &source, &comment)? {
                    return Ok("That file is the same as the current version".to_string());
                }
                Ok(send_note(repo, "Saved the new version"))
            })())
        });
    }

    /// What the middle shows: the open folder, or the search results, in the
    /// chosen order with folders first.
    fn shown(&self) -> Vec<Entry> {
        let mut entries = self.found.clone().unwrap_or_else(|| self.entries.clone());
        let info = |e: &Entry| self.info.get(&e.path).cloned().unwrap_or_default();
        entries.sort_by(|a, b| {
            let order = match self.sort {
                Sort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                Sort::Modified => info(a).date.cmp(&info(b).date),
                Sort::Size => a.size.cmp(&b.size),
                Sort::Versions => info(a).versions.cmp(&info(b).versions),
            };
            let order = if self.sort_descending { order.reverse() } else { order };
            b.is_dir.cmp(&a.is_dir).then(order).then_with(|| a.path.cmp(&b.path))
        });
        entries
    }

    /// Clicks, the menu and dragging, the same for a tile and a list row.
    fn handle_item(&mut self, ctx: &egui::Context, entry: &Entry, response: &egui::Response, shown: &[Entry]) {
        if response.double_clicked() {
            self.open_entry(ctx, entry);
        } else if response.clicked() {
            let modifiers = ctx.input(|i| i.modifiers);
            if modifiers.command {
                if !self.picked.remove(&entry.path) {
                    self.picked.insert(entry.path.clone());
                }
                self.focus(ctx, &entry.path);
            } else if modifiers.shift
                && let Some(anchor) = self.selected.clone()
                && let Some(from) = shown.iter().position(|e| e.path == anchor)
                && let Some(to) = shown.iter().position(|e| e.path == entry.path)
            {
                let (low, high) = (from.min(to), from.max(to));
                self.picked = shown[low..=high].iter().map(|e| e.path.clone()).collect();
            } else {
                self.select(ctx, &entry.path);
            }
        }
        if response.secondary_clicked() && !self.picked.contains(&entry.path) {
            self.select(ctx, &entry.path);
        }
        response.context_menu(|ui| self.entry_menu(ui, ctx, entry));

        if response.dragged() {
            if !self.picked.contains(&entry.path) {
                self.select(ctx, &entry.path);
            }
            response.dnd_set_drag_payload(DragItems(self.targets(entry)));
        }
        if entry.is_dir
            && let Some(items) = response.dnd_release_payload::<DragItems>()
            && !items.0.contains(&entry.path)
        {
            self.move_into(ctx, items.0.clone(), entry.path.clone());
        }
    }
    fn open_deleted(&mut self, ctx: &egui::Context) {
        self.deleted_open = true;
        self.load_deleted(ctx);
    }

    /// Shows a file or folder of the project in the system's file manager.
    fn show_in_file_manager(&mut self, rel: &str) {
        let Some(repo) = self.repo() else { return };
        if let Err(error) = open::that(repo.abs(rel)) {
            self.fail(anyhow!("the folder could not be shown: {error}"));
        }
    }

    fn add_files_dialog(&mut self, ctx: &egui::Context) {
        if let Some(files) = rfd::FileDialog::new().set_title("Add files to the project").pick_files() {
            self.add_files(ctx, files);
        }
    }

    fn add_folders_dialog(&mut self, ctx: &egui::Context) {
        if let Some(folders) = rfd::FileDialog::new().set_title("Add folders to the project").pick_folders() {
            self.add_files(ctx, folders);
        }
    }

    /// The commands for the open folder, for its toolbar and its context menu.
    fn folder_menu(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if ui.button("Add files…").clicked() {
            self.add_files_dialog(ctx);
            ui.close();
        }
        if ui.button("Add folder…").clicked() {
            self.add_folders_dialog(ctx);
            ui.close();
        }
        if ui.button("New folder…").clicked() {
            self.new_folder_open = true;
            ui.close();
        }
        if !self.clipboard.is_empty() && ui.button(format!("Paste {} item(s)", self.clipboard.len())).clicked() {
            self.paste(ctx);
            ui.close();
        }
        if ui.button("Deleted files…").clicked() {
            self.open_deleted(ctx);
            ui.close();
        }
        if ui.button("Clean up…").on_hover_text("Free the room old versions take on this computer").clicked() {
            self.open_cleanup();
            ui.close();
        }
        if ui.button("Show in file manager").clicked() {
            let dir = self.dir.clone();
            self.show_in_file_manager(&dir);
            ui.close();
        }
    }

    /// The right-click menu of a tile or row.
    fn entry_menu(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, entry: &Entry) {
        let targets = self.targets(entry);
        let many = targets.len() > 1;
        if many {
            ui.weak(format!("{} items", targets.len()));
            ui.separator();
        } else {
            if ui.button("Open").clicked() {
                self.open_entry(ctx, entry);
                ui.close();
            }
            if entry.on_server_only && ui.button("Download").clicked() {
                self.download(ctx, entry);
                ui.close();
            }
            if !entry.is_dir && self.change_of(entry).is_some() && ui.button("Save version").clicked() {
                self.save(ctx, Some(vec![entry.path.clone()]));
                ui.close();
            }
            if !entry.is_dir && ui.button("Upload new version…").clicked() {
                ui.close();
                self.upload_version(ctx, entry.path.clone());
            }
            if !entry.is_dir && self.config.has_server() {
                self.check_out_buttons(ui, ctx, entry, true);
            }
            if !entry.is_dir
                && !entry.on_server_only
                && self.is_large_file(&entry.name)
                && self.change_of(entry).is_none()
                && ui.button("Free up space").on_hover_text("Delete the copy on this computer; it stays on the server").clicked()
            {
                self.free_up(ctx, entry.path.clone());
                ui.close();
            }
            ui.separator();
            if ui.button("Rename…").clicked() {
                self.ask_rename(entry);
                ui.close();
            }
        }
        if ui.button("Move…").clicked() {
            self.ask_move(targets.clone());
            ui.close();
        }
        if ui.button("Copy").clicked() {
            self.clipboard = targets.clone();
            self.say(format!("{} item(s) copied: right-click a free space to paste", targets.len()));
            ui.close();
        }
        if !many && ui.button("Show in file manager").clicked() {
            let rel = if entry.is_dir {
                entry.path.clone()
            } else {
                entry.path.rsplit_once('/').map(|(dir, _)| dir.to_string()).unwrap_or_default()
            };
            self.show_in_file_manager(&rel);
            ui.close();
        }
        ui.separator();
        let label = if many { format!("Delete {} items…", targets.len()) } else { "Delete…".to_string() };
        if ui.button(label).clicked() {
            self.confirm_delete = Some(targets);
            ui.close();
        }
    }

    /// Check out, Check in, or End check-out, in a menu (`menu`) or the details.
    fn check_out_buttons(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, entry: &Entry, menu: bool) {
        let clicked = match self.lock_of(&entry.path).cloned() {
            None => {
                let clicked = ui.button("Check out").on_hover_text("Only you can save new versions until you check it in").clicked();
                if clicked {
                    self.check_out(ctx, entry.path.clone());
                }
                clicked
            }
            Some(lock) if self.is_mine(&lock) => {
                let clicked = ui.button("Check in").on_hover_text("Others can save new versions again").clicked();
                if clicked {
                    self.check_in(ctx, entry.path.clone(), false);
                }
                clicked
            }
            Some(lock) => {
                let clicked = ui
                    .button("End check-out…")
                    .on_hover_text(format!("Checked out by {} since {}", lock.owner, lock.since))
                    .clicked();
                if clicked {
                    self.confirm_force_unlock = Some(lock);
                }
                clicked
            }
        };
        if clicked && menu {
            ui.close();
        }
    }

    /// The folder of the read-only copies of old versions of the open project.
    fn version_copies(&self) -> Option<PathBuf> {
        self.project.as_ref().map(|project| Config::cache_dir().join(project))
    }

    fn open_cleanup(&mut self) {
        let Some(repo) = self.repo() else { return };
        let copies = self.version_copies().map(|dir| git::dir_size(&dir)).unwrap_or(0);
        self.cleanup = Some((repo.lfs_storage(), copies));
    }

    /// Removes downloaded copies of old versions and the read-only copies.
    fn clean_up(&mut self, ctx: &egui::Context) {
        let copies = self.version_copies();
        self.say("Cleaning up…");
        self.spawn_git(ctx, move |repo| {
            Msg::Done((|| {
                let mut freed = repo.prune()?;
                if let Some(dir) = copies {
                    freed += git::dir_size(&dir);
                    git::remove_tree(&dir)?;
                }
                Ok(format!("Freed {} on this computer", human_size(freed)))
            })())
        });
    }

    /// Deletes the downloaded copy of a large file; it stays on the server.
    fn free_up(&mut self, ctx: &egui::Context, path: String) {
        self.spawn_git(ctx, move |repo| {
            Msg::Done(repo.free_up(&path).map(|freed| format!("Freed {} ({path} stays on the server)", human_size(freed))))
        });
    }

    /// Makes a version badge clickable: it selects the file and lists its versions.
    fn version_button(&mut self, ui: &mut egui::Ui, entry: &Entry, area: egui::Rect) {
        let id = ui.scope_id().with(("versions", &entry.path));
        let response = ui.interact(area, id, Sense::click()).on_hover_text("Versions");
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if response.clicked() {
            let ctx = ui.ctx().clone();
            self.select(&ctx, &entry.path);
            self.version_menu = Some((entry.path.clone(), area.left_bottom() + Vec2::new(0.0, 4.0)));
        }
    }

    /// The version list under a badge, Fusion style: open an older version
    /// read-only, or make it the current one.
    fn version_menu(&mut self, ctx: &egui::Context) {
        let Some((path, at)) = self.version_menu.clone() else { return };
        let mut chosen: Option<(Version, bool)> = None;
        let area = egui::Area::new(egui::Id::NULL.with("partshelf-version-menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(at)
            .constrain(true)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_min_width(380.0);
                    ui.strong(path.rsplit('/').next().unwrap_or(&path));
                    ui.separator();
                    if self.versions_for != path {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.weak("Loading versions…");
                        });
                        return;
                    }
                    // The newest ones; the details on the right list them all.
                    const SHOWN: usize = 10;
                    {
                        for (index, version) in self.versions.iter().take(SHOWN).enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(format!("v{}", version.number)).strong());
                                ui.vertical(|ui| {
                                    ui.label(&version.comment);
                                    ui.weak(format!("{} · {}", version.date, version.author));
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if index == 0 {
                                        ui.weak("current");
                                    } else {
                                        if ui.small_button("Restore").on_hover_text("Make this version the current one, as a new version on top").clicked() {
                                            chosen = Some((version.clone(), true));
                                        }
                                        if ui.small_button("Open").on_hover_text("Open a read-only copy of this version").clicked() {
                                            chosen = Some((version.clone(), false));
                                        }
                                    }
                                });
                            });
                            ui.separator();
                        }
                    }
                    if self.versions.len() > SHOWN {
                        ui.weak(format!("{} older versions: see the details on the right", self.versions.len() - SHOWN));
                    }
                });
            });
        if let Some((version, restore)) = chosen {
            self.version_menu = None;
            if restore {
                self.restore_version(ctx, &version, path);
            } else {
                self.open_version(ctx, &version);
            }
            return;
        }
        // A click elsewhere, or Escape, closes it.
        let clicked_outside = ctx.input(|i| i.pointer.any_pressed())
            && ctx.input(|i| i.pointer.interact_pos()).is_some_and(|pos| !area.response.rect.contains(pos));
        if clicked_outside || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.version_menu = None;
        }
    }

    fn load_deleted(&mut self, ctx: &egui::Context) {
        let project = self.project.clone().unwrap_or_default();
        self.deleted = None;
        self.spawn_git(ctx, move |repo| Msg::Deleted { project, list: repo.deleted() });
    }

    fn undelete(&mut self, ctx: &egui::Context, deleted: Deleted) {
        self.say(format!("Bringing back {}…", deleted.path));
        self.spawn_git(ctx, move |repo| {
            Msg::Done(repo.undelete(&deleted).map(|_| send_note(repo, &format!("Brought back {}", deleted.path))))
        });
    }

    fn delete(&mut self, ctx: &egui::Context, paths: Vec<String>) {
        if self.blocked(&paths) {
            return;
        }
        self.selected = None;
        self.picked.clear();
        self.versions.clear();
        let count = paths.len();
        self.spawn_git(ctx, move |repo| {
            Msg::Done(repo.delete_many(&paths).map(|_| send_note(repo, &format!("Deleted {count} item(s)"))))
        });
    }

    fn open_version(&mut self, ctx: &egui::Context, version: &Version) {
        let Some(project) = self.project.clone() else { return };
        let version = version.clone();
        let program = self.config.cad_program.clone();
        self.say(format!("Opening version {}…", version.number));
        let host = self.open_in_host && opens_in_host(&version.path);
        self.spawn_git(ctx, move |repo| {
            let name = version.path.rsplit('/').next().unwrap_or(&version.path).to_string();
            let ready = || -> Result<PathBuf> {
                // Each version gets a folder of its own, so the file keeps its name.
                let dest = Config::cache_dir()
                    .join(&project)
                    .join(format!("v{}-{}", version.number, &version.commit[..8.min(version.commit.len())]))
                    .join(&name);
                repo.export_version(&version, &dest)?;
                git::make_read_only(&dest);
                Ok(dest)
            };
            if host {
                return Msg::OpenInHost(ready());
            }
            Msg::Done(ready().and_then(|dest| {
                launch(&program, &dest)?;
                Ok(format!("Opened version {} of {name} (read-only copy)", version.number))
            }))
        });
    }

    fn restore_version(&mut self, ctx: &egui::Context, version: &Version, path: String) {
        if self.blocked(std::slice::from_ref(&path)) {
            return;
        }
        let version = version.clone();
        self.spawn_git(ctx, move |repo| {
            Msg::Done((|| {
                if !repo.restore(&version, &path)? {
                    return Ok(format!("Version {} is already the current one", version.number));
                }
                Ok(send_note(repo, &format!("Version {} is the current one again", version.number)))
            })())
        });
    }

    fn create_project(&mut self, ctx: &egui::Context) {
        let name = self.new_project_name.trim().to_string();
        if let Err(error) = check_name(&name) {
            self.fail(error);
            return;
        }
        let description = self.new_project_description.trim().to_string();
        let config = self.config.clone();
        let env = self.git_env();
        let lock = self.git_lock.clone();
        self.new_project_open = false;
        self.new_project_name.clear();
        self.new_project_description.clear();
        self.say(format!("Creating {name}…"));
        self.spawn(ctx, move || {
            let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            Msg::ProjectReady((|| {
                let dest = config.workspace.join(&name);
                if dest.exists() {
                    return Err(anyhow!("{} already exists", dest.display()));
                }
                let token = config.effective_token();
                if config.has_server() && !token.is_empty() {
                    // The server copy comes first: a name that is taken stops here,
                    // before anything is written on this computer.
                    let remote = Client::new(&config.base_url(), &token)?
                        .create_project(&config.owner, &name, &description)?;
                    let repo = Repo::init(&dest, &config.lfs_extensions, env)?;
                    repo.set_remote(project_url(&config, &remote))?;
                    repo.send()?;
                } else {
                    Repo::init(&dest, &config.lfs_extensions, env)?;
                }
                Ok(name)
            })())
        });
    }

    fn fetch_project(&mut self, ctx: &egui::Context, remote: &RemoteProject) {
        let url = project_url(&self.config, remote).to_string();
        let name = remote.name.clone();
        let dest = self.config.workspace.join(&name);
        let env = self.git_env();
        let lock = self.git_lock.clone();
        self.say(format!("Getting {name}…"));
        self.spawn(ctx, move || {
            let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            Msg::ProjectReady(Repo::clone_from(&url, &dest, env).map(|_| name))
        });
    }

    fn apply_settings(&mut self, ctx: &egui::Context) {
        self.config = self.settings.clone();
        match self.config.save() {
            Ok(()) if !self.config.token.trim().is_empty() && !self.config.token_in_keyring() => {
                self.say("Settings saved. No system keyring was found, so the token is in the settings file, readable only by you.")
            }
            Ok(()) => self.say("Settings saved"),
            Err(error) => self.fail(error),
        }
        self.settings_open = false;
        // Previews that failed may work with the new settings.
        self.thumbs.retain(|_, thumb| matches!(thumb, Thumb::Ready(..)));
        self.thumb_error_told = false;
        self.login.clear();
        self.remote.clear();
        self.scan_local();
        self.connect(ctx);
        if self.project.as_ref().is_some_and(|p| !self.local.contains(p)) {
            self.project = None;
            self.entries.clear();
        }
    }

    // ----- host --------------------------------------------------------------

    /// Hands files that are opened to the host instead of an outside program:
    /// SolidCraft's own designs and the formats it imports. Collect them with
    /// [`Browser::take_opened`] after each [`Browser::show`].
    pub fn set_open_in_host(&mut self, on: bool) {
        self.open_in_host = on;
    }

    /// The files opened since the last call, for the host to open.
    pub fn take_opened(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.opened)
    }

    /// Remembers whether the host shows the browser's panel, in the
    /// browser's own settings file.
    pub fn set_host_panel_open(&mut self, open: bool) {
        if self.config.host_panel_open == open {
            return;
        }
        self.config.host_panel_open = open;
        self.settings.host_panel_open = open;
        if let Err(error) = self.config.save() {
            self.fail(error);
        }
    }

    /// Tells the browser that the host saved `file`. When the file is in one
    /// of the projects and the setting is on, its new content becomes a
    /// version, commented "Saved in `host`", and is sent to the server. An
    /// unchanged file gives no version.
    pub fn host_saved(&mut self, ctx: &egui::Context, file: &std::path::Path, host: &str) {
        if self.project.is_some() {
            self.reload(ctx);
        }
        if !self.config.version_on_host_save {
            return;
        }
        let Some((project, rel)) = self.locate(file) else { return };
        // Check-outs are known for the open project.
        if self.project.as_deref() == Some(project.as_str()) && self.blocked(std::slice::from_ref(&rel)) {
            return;
        }
        let repo = Repo::open(self.config.workspace.join(&project), GitEnv::from_config(&self.config, &self.login));
        let comment = format!("Saved in {host}");
        let name = rel.rsplit('/').next().unwrap_or(&rel).to_string();
        let lock = self.git_lock.clone();
        self.spawn(ctx, move || {
            let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            Msg::Done((|| {
                if !repo.save(Some(std::slice::from_ref(&rel)), &comment)? {
                    return Ok(format!("{name} is unchanged: no new version"));
                }
                Ok(send_note(&repo, &format!("Saved a new version of {name}")))
            })())
        });
    }

    /// The project and the path inside it of a file in the projects folder.
    fn locate(&self, file: &std::path::Path) -> Option<(String, String)> {
        let workspace = self.config.workspace.canonicalize().ok()?;
        let file = file.canonicalize().ok()?;
        let inside = file.strip_prefix(&workspace).ok()?;
        let mut parts = inside.components().map(|c| c.as_os_str().to_string_lossy().to_string());
        let project = parts.next()?;
        let rel: Vec<String> = parts.collect();
        if rel.is_empty() || !workspace.join(&project).join(".git").exists() {
            return None;
        }
        Some((project, rel.join("/")))
    }

    /// The project folder the browser has open, if any.
    pub fn project_folder(&self) -> Option<PathBuf> {
        self.repo().map(|repo| repo.path)
    }

    /// Tells the browser that files may have changed on disk, for example
    /// after the host saved one: the folder is read again.
    pub fn files_changed(&mut self, ctx: &egui::Context) {
        self.reload(ctx);
    }

    /// Draws the browser into `ui`, filling it.
    pub fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.receive(&ctx);

        // Files change outside this window (the CAD program saves them), so
        // look again whenever the window gets the focus back.
        let focused = ctx.input(|i| i.focused);
        if focused && !self.was_focused {
            self.reload(&ctx);
        }
        self.was_focused = focused;

        self.check_server(&ctx);
        ctx.request_repaint_after(Duration::from_secs(5));

        // Files dropped onto the browser are added to the open folder. Drops
        // elsewhere in a host's window are the host's.
        let area = ui.max_rect();
        let (dropped, at) = ctx.input(|i| {
            let files: Vec<PathBuf> = i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect();
            (files, i.pointer.latest_pos())
        });
        let over = at.is_none_or(|pos| area.contains(pos));
        if !dropped.is_empty() && over && self.project.is_some() {
            self.add_files(&ctx, dropped);
        }

        // A narrow place, such as a side column of a host, gets one column:
        // the project as a menu at the top, the details under the files.
        self.compact = ui.available_width() < COMPACT_BELOW;
        if self.compact {
            egui::Panel::top("partshelf-compact-top").show(ui, |ui| {
                ui.add_space(2.0);
                self.compact_bar(ui);
                ui.add_space(2.0);
            });
            egui::Panel::bottom("partshelf-compact-status").show(ui, |ui| self.status_bar(ui));
            if self.selected.is_some() || self.picked.len() > 1 {
                egui::Panel::bottom("partshelf-compact-details")
                    .resizable(true)
                    .default_size(260.0)
                    .min_size(120.0)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical().id_salt("partshelf-details-scroll").show(ui, |ui| self.details(ui));
                    });
            }
            egui::CentralPanel::default().show(ui, |ui| self.browser(ui));
        } else {
            egui::Panel::top("partshelf-top").show(ui, |ui| {
                ui.add_space(4.0);
                self.top_bar(ui);
                ui.add_space(4.0);
            });
            egui::Panel::bottom("partshelf-status").show(ui, |ui| self.status_bar(ui));
            egui::Panel::left("partshelf-projects").default_size(210.0).min_size(170.0).show(ui, |ui| self.project_list(ui));
            egui::Panel::right("partshelf-details").default_size(300.0).min_size(280.0).show(ui, |ui| self.details(ui));
            egui::CentralPanel::default().show(ui, |ui| self.browser(ui));
        }
        self.windows(&ctx);
    }

    /// The top of the one-column layout: the project as a menu, Sync and Settings.
    fn compact_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal_wrapped(|ui| {
            let title = self.project.clone().unwrap_or_else(|| "Projects".to_string());
            ui.menu_button(RichText::new(title).strong(), |ui| {
                ui.set_min_width(220.0);
                self.project_list(ui);
            });
            if ui.add_enabled(self.project.is_some(), egui::Button::new("Sync")).clicked() {
                self.sync(&ctx);
            }
            if ui.button("Settings").clicked() {
                self.settings = self.config.clone();
                self.settings_open = true;
            }
            if self.busy > 0 {
                ui.spinner();
            }
        });
        if self.incoming > 0 {
            ui.label(
                RichText::new(format!("{} new version(s) on the server", self.incoming)).color(Color32::from_rgb(90, 160, 235)),
            );
        }
        if let Some(unsent) = self.unsent.filter(|n| *n > 0) {
            ui.label(RichText::new(format!("{unsent} version(s) not sent yet")).color(Color32::from_rgb(230, 160, 60)));
        }
        if let Some(error) = &self.check_error {
            ui.weak("server not reachable").on_hover_text(error.as_str());
        }
    }

    // ----- drawing ---------------------------------------------------------

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.heading("Partshelf");
            ui.separator();
            if ui.add_enabled(self.project.is_some(), egui::Button::new("Sync")).clicked() {
                self.sync(&ctx);
            }
            if ui.button("Refresh").clicked() {
                self.scan_local();
                self.refresh_remote(&ctx);
                self.reload(&ctx);
            }
            if self.incoming > 0 {
                let text = RichText::new(format!("{} new version(s) on the server", self.incoming))
                    .color(Color32::from_rgb(90, 160, 235));
                ui.label(text).on_hover_text(
                    "Not taken over automatically because this folder has unsaved changes \
                     or versions of its own. Save them, then press Sync.",
                );
            }
            if let Some(error) = &self.check_error {
                ui.weak("server not reachable").on_hover_text(error.as_str());
            }
            if let Some(unsent) = self.unsent.filter(|n| *n > 0) {
                ui.label(
                    RichText::new(format!("{unsent} version(s) not sent yet")).color(Color32::from_rgb(230, 160, 60)),
                );
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Settings").clicked() {
                    self.settings = self.config.clone();
                    self.settings_open = true;
                }
                if !self.login.is_empty() {
                    ui.weak(format!("signed in as {}", self.login));
                } else if !self.config.has_server() {
                    ui.weak("no server set");
                }
                if self.busy > 0 {
                    ui.spinner();
                }
            });
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let red = Color32::from_rgb(235, 100, 100);
            let (text, color) = if let Some(error) = &self.tools_error {
                (error.clone(), Some(red))
            } else if self.status_is_error {
                (self.status.clone(), Some(red))
            } else {
                (self.status.clone(), None)
            };
            let text = match color {
                Some(color) => RichText::new(&text).color(color),
                None => RichText::new(&text),
            };
            // A long message is cut to the width; the whole of it shows on hover.
            ui.add(egui::Label::new(text).truncate());
        });
    }

    fn project_list(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.strong("Projects");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("New…").clicked() {
                    self.new_project_open = true;
                }
            });
        });
        ui.separator();
        let scroll = if self.compact {
            egui::ScrollArea::vertical().auto_shrink([false, true]).max_height(360.0)
        } else {
            egui::ScrollArea::vertical().auto_shrink([false, false])
        };
        scroll.show(ui, |ui| {
            let mut open = None;
            for name in &self.local {
                let current = self.project.as_deref() == Some(name.as_str());
                if ui.selectable_label(current, name).clicked() {
                    open = Some(name.clone());
                    ui.close();
                }
            }
            if let Some(name) = open {
                self.open_project(&ctx, &name);
            }
            if self.local.is_empty() {
                ui.weak("No projects on this computer yet.");
            }

            let on_server: Vec<RemoteProject> = self
                .remote
                .iter()
                .filter(|r| !self.local.contains(&r.name))
                .cloned()
                .collect();
            if !on_server.is_empty() {
                ui.add_space(10.0);
                ui.weak("On the server");
                for remote in &on_server {
                    ui.horizontal(|ui| {
                        if ui.small_button("Get").clicked() {
                            self.fetch_project(&ctx, remote);
                        }
                        ui.label(&remote.name).on_hover_text(if remote.description.is_empty() {
                            remote.full_name.clone()
                        } else {
                            format!("{}\n{}", remote.full_name, remote.description)
                        });
                    });
                }
            }
        });
    }

    fn details(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if self.picked.len() > 1 {
            let targets: Vec<String> = self.picked.iter().cloned().collect();
            ui.add_space(8.0);
            ui.strong(format!("{} items selected", targets.len()));
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button("Move…").clicked() {
                    self.ask_move(targets.clone());
                }
                if ui.button("Copy").clicked() {
                    self.clipboard = targets.clone();
                    self.say(format!("{} item(s) copied: right-click a free space to paste", targets.len()));
                }
                if ui.button("Delete…").clicked() {
                    self.confirm_delete = Some(targets.clone());
                }
            });
            ui.add_space(6.0);
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                for path in &targets {
                    ui.weak(path);
                }
            });
            return;
        }
        let Some(entry) = self
            .selected
            .as_ref()
            .and_then(|path| self.shown().into_iter().find(|e| &e.path == path))
        else {
            ui.add_space(8.0);
            ui.weak("Select a file to see its versions.");
            return;
        };
        ui.add_space(4.0);
        if let Some(texture) = self.thumb_of(&entry) {
            let size = texture.size_vec2();
            let tallest = if self.compact { 120.0 } else { 220.0 };
            let scale = (ui.available_width() / size.x).min(tallest / size.y);
            ui.add(egui::Image::new((texture.id(), size * scale)));
            ui.add_space(4.0);
        }
        ui.strong(&entry.name);
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Open").clicked() {
                self.open_entry(&ctx, &entry);
            }
            if entry.on_server_only && ui.button("Download").clicked() {
                self.download(&ctx, &entry);
            }
            if !entry.is_dir && ui.button("Upload new version…").clicked() {
                self.upload_version(&ctx, entry.path.clone());
            }
            if !entry.is_dir && self.config.has_server() {
                self.check_out_buttons(ui, &ctx, &entry, false);
            }
            if ui.button("Rename…").clicked() {
                self.ask_rename(&entry);
            }
            if ui.button("Move…").clicked() {
                self.ask_move(vec![entry.path.clone()]);
            }
            if ui.button("Delete…").clicked() {
                self.confirm_delete = Some(vec![entry.path.clone()]);
            }
        });

        if self.change_of(&entry).is_some() {
            ui.add_space(8.0);
            ui.label("Save as a new version");
            ui.add(
                egui::TextEdit::singleline(&mut self.comment)
                    .hint_text("What changed? (optional)")
                    .desired_width(f32::INFINITY),
            );
            if ui.button("Save version").clicked() {
                self.save(&ctx, Some(vec![entry.path.clone()]));
            }
        }

        // Properties.
        ui.add_space(10.0);
        ui.separator();
        ui.strong("Properties");
        let info = self.info.get(&entry.path).cloned().unwrap_or_default();
        let (_, kind) = kind_color(&entry);
        let location = entry.path.rsplit_once('/').map(|(dir, _)| dir.to_string()).unwrap_or_default();
        egui::Grid::new("properties").num_columns(2).spacing([10.0, 4.0]).show(ui, |ui| {
            let line = |ui: &mut egui::Ui, label: &str, value: String| {
                ui.weak(label);
                ui.label(value);
                ui.end_row();
            };
            line(ui, "Type", if entry.is_dir { "Folder".to_string() } else { kind.to_uppercase() });
            line(ui, "Location", if location.is_empty() { "(top folder)".to_string() } else { location });
            if !entry.is_dir {
                line(ui, "Size", human_size(entry.size));
                let state = match (self.change_of(&entry), entry.on_server_only) {
                    (_, true) => "on the server, not downloaded",
                    (Some(Change::New), _) => "new, not saved as a version yet",
                    (Some(Change::Modified), _) => "changed since the last version",
                    (None, _) => "saved",
                };
                line(ui, "State", state.to_string());
                if let Some(lock) = self.lock_of(&entry.path) {
                    let who = if self.is_mine(lock) { "you".to_string() } else { lock.owner.clone() };
                    line(ui, "Checked out", format!("by {who} since {}", lock.since));
                }
                if info.versions > 0 {
                    line(ui, "Versions", info.versions.to_string());
                    line(ui, "Modified", format!("{} · {}", info.date, info.author));
                    line(ui, "Created", format!("{} · {}", info.created, info.created_by));
                }
            }
        });
        if entry.is_dir {
            return;
        }

        ui.add_space(10.0);
        ui.separator();
        ui.strong("Versions");
        if self.versions_for != entry.path {
            ui.weak("Loading…");
            return;
        }
        if self.versions.is_empty() {
            ui.weak("No saved version yet.");
            return;
        }
        let versions = self.versions.clone();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for (index, version) in versions.iter().enumerate() {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("v{}", version.number)).strong());
                    ui.weak(&version.date);
                    if index == 0 {
                        ui.weak("· current");
                    }
                });
                ui.label(&version.comment);
                ui.horizontal(|ui| {
                    ui.weak(&version.author);
                    if index > 0 {
                        if ui.small_button("Open").on_hover_text("Open a read-only copy of this version").clicked() {
                            self.open_version(&ctx, version);
                        }
                        if ui
                            .small_button("Restore")
                            .on_hover_text("Make this version the current one, as a new version on top")
                            .clicked()
                        {
                            self.restore_version(&ctx, version, entry.path.clone());
                        }
                    }
                });
                ui.separator();
            }
        });
    }

    fn browser(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let Some(project) = self.project.clone() else {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.heading("No project open");
                ui.label("Create a project, or get one from the server on the left.");
                if !self.config.has_server() {
                    ui.add_space(6.0);
                    ui.weak("Without a server address in Settings, projects stay on this computer.");
                }
            });
            return;
        };

        // Where we are. Each part is also a place to drop items on.
        ui.horizontal_wrapped(|ui| {
            let mut crumbs = vec![(String::new(), project.clone())];
            let mut walked = String::new();
            for part in self.dir.clone().split('/').filter(|p| !p.is_empty()) {
                if !walked.is_empty() {
                    walked.push('/');
                }
                walked.push_str(part);
                crumbs.push((walked.clone(), part.to_string()));
            }
            for (index, (path, label)) in crumbs.into_iter().enumerate() {
                if index > 0 {
                    ui.weak("/");
                }
                let text = if index == 0 { RichText::new(label).strong() } else { RichText::new(label) };
                let response = ui.link(text);
                if response.dnd_hover_payload::<DragItems>().is_some() {
                    ui.painter().rect_stroke(
                        response.rect.expand(3.0),
                        CornerRadius::same(4),
                        Stroke::new(1.5, ui.visuals().selection.bg_fill),
                        StrokeKind::Outside,
                    );
                }
                if let Some(items) = response.dnd_release_payload::<DragItems>() {
                    self.move_into(&ctx, items.0.clone(), path.clone());
                } else if response.clicked() {
                    self.enter(&ctx, &path);
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            if self.compact {
                ui.menu_button("Add…", |ui| self.folder_menu(ui, &ctx));
            } else {
                self.folder_menu(ui, &ctx);
            }
            if !self.changes.is_empty() {
                ui.separator();
                ui.add(
                    egui::TextEdit::singleline(&mut self.comment)
                        .hint_text("What changed? (optional)")
                        .desired_width(220.0),
                );
                let label = format!("Save all changes ({})", self.changes.len());
                if ui.button(label).clicked() {
                    self.save(&ctx, None);
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            let search = ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Search this project")
                    .desired_width(if self.compact { 150.0 } else { 220.0 }),
            );
            if search.changed() {
                self.reload(&ctx);
            }
            if !self.search.is_empty() && ui.small_button("Clear").on_hover_text("Clear the search").clicked() {
                self.search.clear();
                self.reload(&ctx);
            }
            ui.separator();
            ui.weak("Sort");
            let names = [(Sort::Name, "Name"), (Sort::Modified, "Modified"), (Sort::Size, "Size"), (Sort::Versions, "Versions")];
            let current = names.iter().find(|(s, _)| *s == self.sort).map(|(_, n)| *n).unwrap_or("Name");
            egui::ComboBox::from_id_salt("sort").selected_text(current).width(90.0).show_ui(ui, |ui| {
                for (sort, name) in names {
                    ui.selectable_value(&mut self.sort, sort, name);
                }
            });
            let arrow = if self.sort_descending { "Descending" } else { "Ascending" };
            if ui.small_button(arrow).clicked() {
                self.sort_descending = !self.sort_descending;
            }
            let compact = self.compact;
            let mut toggle = |ui: &mut egui::Ui| {
                let mut list = self.config.list_view;
                ui.selectable_value(&mut list, true, "List");
                ui.selectable_value(&mut list, false, "Tiles");
                if list != self.config.list_view {
                    self.config.list_view = list;
                    self.settings.list_view = list;
                    if let Err(error) = self.config.save() {
                        self.fail(error);
                    }
                }
            };
            if compact {
                ui.separator();
                toggle(ui);
            } else {
                ui.with_layout(Layout::right_to_left(Align::Center), toggle);
            }
        });
        ui.separator();

        // Right-clicking free space gives the folder's commands, a click there
        // clears the selection. The items are added after this, so they lie
        // on top and keep their own handling.
        let free = ui.interact(ui.available_rect_before_wrap(), ui.scope_id().with("free-space"), Sense::click());
        if free.clicked() {
            self.picked.clear();
            self.selected = None;
            self.versions.clear();
        }
        free.context_menu(|ui| self.folder_menu(ui, &ctx));

        let shown = self.shown();
        if let Some(found) = &self.found {
            ui.weak(format!("{} result(s) in the whole project", found.len()));
            ui.add_space(4.0);
        }
        if shown.is_empty() {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| {
                if self.found.is_some() {
                    ui.weak("Nothing matches the search.");
                } else {
                    ui.weak("This folder is empty. Drop files here, or use Add files.");
                }
            });
            return;
        }
        let searching = self.found.is_some();
        if self.config.list_view {
            if let Some(sort) = list_header(ui, self.sort, self.sort_descending, searching) {
                if sort == self.sort {
                    self.sort_descending = !self.sort_descending;
                } else {
                    self.sort = sort;
                    self.sort_descending = false;
                }
            }
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for entry in &shown {
                    let picked = self.picked.contains(&entry.path);
                    let info = self.info.get(&entry.path).cloned().unwrap_or_default();
                    let thumb = self.thumb_of(entry);
                    let lock = self.lock_state(&entry.path);
                    let response = row(ui, entry, picked, &info, self.change_of(entry), thumb.as_ref(), searching, lock);
                    self.handle_item(&ctx, entry, &response, &shown);
                    if info.versions > 1 && !entry.is_dir {
                        let column = columns(response.rect, searching).versions;
                        self.version_button(ui, entry, column);
                    }
                }
            });
        } else {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::splat(10.0);
                    for entry in &shown {
                        let picked = self.picked.contains(&entry.path);
                        let versions = self.info.get(&entry.path).map(|i| i.versions).unwrap_or(0);
                        let thumb = self.thumb_of(entry);
                        let lock = self.lock_state(&entry.path);
                        let response = tile(ui, entry, picked, versions, self.change_of(entry), thumb.as_ref(), lock);
                        let response = if searching { response.on_hover_text(&entry.path) } else { response };
                        self.handle_item(&ctx, entry, &response, &shown);
                        if versions > 1
                            && let Some(badge) = version_badge(response.rect, versions, entry)
                        {
                            self.version_button(ui, entry, badge);
                        }
                    }
                });
            });
        }
    }

    fn windows(&mut self, ctx: &egui::Context) {
        self.version_menu(ctx);
        if self.settings_open {
            let mut open = true;
            let mut apply = false;
            egui::Window::new("Settings").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
                egui::Grid::new("settings").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label("Server address");
                    ui.add(egui::TextEdit::singleline(&mut self.settings.forgejo_url).hint_text("https://git.example.org").desired_width(320.0));
                    ui.end_row();
                    ui.label("Owner");
                    ui.add(egui::TextEdit::singleline(&mut self.settings.owner).hint_text("user or organisation; empty: you").desired_width(320.0));
                    ui.end_row();
                    ui.label("API token");
                    let kept = self.settings.has_server() && self.settings.token_in_keyring();
                    ui.vertical(|ui| {
                        let hint = if kept { "kept in the system keyring" } else { "or set PARTSHELF_TOKEN" };
                        ui.add(egui::TextEdit::singleline(&mut self.settings.token).password(true).hint_text(hint).desired_width(320.0));
                        if kept {
                            ui.horizontal(|ui| {
                                ui.weak("A new token here replaces the kept one.");
                                if ui.small_button("Forget token").clicked() {
                                    // The saved settings, not the edits in this window, are written.
                                    match self.config.forget_token() {
                                        Ok(()) => {
                                            self.settings.token.clear();
                                            self.say("The token was removed from the keyring");
                                        }
                                        Err(error) => self.fail(error),
                                    }
                                }
                            });
                        }
                    });
                    ui.end_row();
                    ui.label("Transfer");
                    ui.checkbox(&mut self.settings.use_ssh, "Use SSH instead of HTTPS with the token");
                    ui.end_row();
                    ui.label("Projects folder");
                    ui.horizontal(|ui| {
                        let mut text = self.settings.workspace.display().to_string();
                        if ui.add(egui::TextEdit::singleline(&mut text).desired_width(250.0)).changed() {
                            self.settings.workspace = PathBuf::from(text);
                        }
                        if ui.button("Choose…").clicked()
                            && let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                self.settings.workspace = dir;
                            }
                    });
                    ui.end_row();
                    ui.label("CAD program");
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.settings.cad_program).hint_text("empty: the system's default program").desired_width(250.0));
                        if ui.button("Choose…").clicked()
                            && let Some(file) = rfd::FileDialog::new().pick_file() {
                                self.settings.cad_program = file.display().to_string();
                            }
                    });
                    ui.end_row();
                    ui.label("SolidCraft CLI");
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.settings.solidcraft_cli).hint_text("empty: solidcraft-cli on the PATH").desired_width(250.0));
                        if ui.button("Choose…").clicked()
                            && let Some(file) = rfd::FileDialog::new().pick_file() {
                                self.settings.solidcraft_cli = file.display().to_string();
                            }
                    });
                    ui.end_row();
                    ui.label("Author name");
                    ui.add(egui::TextEdit::singleline(&mut self.settings.author_name).hint_text("empty: Git's own setting").desired_width(320.0));
                    ui.end_row();
                    ui.label("Author e-mail");
                    ui.add(egui::TextEdit::singleline(&mut self.settings.author_email).hint_text("empty: Git's own setting").desired_width(320.0));
                    ui.end_row();
                    ui.label("In SolidCraft");
                    ui.checkbox(&mut self.settings.version_on_host_save, "Every save of a changed file is a new version");
                    ui.end_row();
                });
                ui.add_space(6.0);
                ui.weak("The token is kept in the system keyring, or in the settings file (readable by you only) when there is none.");
                ui.add_space(6.0);
                if ui.button("Save settings").clicked() {
                    apply = true;
                }
            });
            if apply {
                self.apply_settings(ctx);
            } else if !open {
                self.settings_open = false;
            }
        }

        if self.new_project_open {
            let mut open = true;
            let mut create = false;
            egui::Window::new("New project").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label("Name");
                ui.add(egui::TextEdit::singleline(&mut self.new_project_name).desired_width(300.0));
                ui.label("Description");
                ui.add(egui::TextEdit::singleline(&mut self.new_project_description).desired_width(300.0));
                ui.add_space(4.0);
                if self.config.has_server() && !self.config.effective_token().is_empty() {
                    ui.weak("Creates a private repository on the server and a copy on this computer.");
                } else {
                    ui.weak("No server is set: the project is created on this computer only.");
                }
                ui.add_space(4.0);
                if ui.button("Create project").clicked() {
                    create = true;
                }
            });
            if create {
                self.create_project(ctx);
            } else if !open {
                self.new_project_open = false;
            }
        }

        if self.new_folder_open {
            let mut open = true;
            let mut create = false;
            egui::Window::new("New folder").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
                let field = ui.add(egui::TextEdit::singleline(&mut self.new_folder_name).hint_text("Folder name").desired_width(260.0));
                let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Create folder").clicked() || enter {
                    create = true;
                }
            });
            if create {
                self.create_folder(ctx);
            } else if !open {
                self.new_folder_open = false;
            }
        }

        if let Some((path, mut name)) = self.rename.clone() {
            let mut open = true;
            let mut apply = false;
            egui::Window::new("Rename").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("New name for {path}"));
                let field = ui.add(egui::TextEdit::singleline(&mut name).desired_width(280.0));
                let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Rename").clicked() || enter {
                    apply = true;
                }
            });
            if apply {
                self.rename = None;
                let name = name.trim().to_string();
                let to = match path.rsplit_once('/') {
                    Some((dir, _)) => format!("{dir}/{name}"),
                    None => name,
                };
                self.rename_to(ctx, path, to);
            } else if open {
                self.rename = Some((path, name));
            } else {
                self.rename = None;
            }
        }

        if let Some((paths, folders, mut chosen)) = self.move_to.clone() {
            let mut open = true;
            let mut apply = false;
            egui::Window::new("Move").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
                match paths.as_slice() {
                    [path] => ui.label(format!("Move {path} to")),
                    _ => ui.label(format!("Move {} items to", paths.len())),
                };
                egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                    for folder in &folders {
                        let label = if folder.is_empty() { "(top folder)".to_string() } else { folder.clone() };
                        ui.selectable_value(&mut chosen, folder.clone(), label);
                    }
                });
                ui.add_space(6.0);
                if ui.button("Move").clicked() {
                    apply = true;
                }
            });
            if apply {
                self.move_to = None;
                self.move_into(ctx, paths, chosen);
            } else if open {
                self.move_to = Some((paths, folders, chosen));
            } else {
                self.move_to = None;
            }
        }

        if let Some((lfs, copies)) = self.cleanup {
            let mut open = true;
            let mut go = false;
            egui::Window::new("Clean up").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
                egui::Grid::new("cleanup").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                    ui.label("Downloaded large files");
                    ui.label(human_size(lfs));
                    ui.end_row();
                    ui.label("Read-only copies of old versions");
                    ui.label(human_size(copies));
                    ui.end_row();
                });
                ui.add_space(6.0);
                ui.weak("Clean up removes the downloaded copies of old versions that the server keeps.");
                ui.weak("Current files stay. To free one of them too, right-click it and choose Free up space.");
                ui.weak("The server keeps every version; this changes nothing there.");
                ui.add_space(6.0);
                if ui.button("Clean up").clicked() {
                    go = true;
                }
            });
            if go {
                self.cleanup = None;
                self.clean_up(ctx);
            } else if !open {
                self.cleanup = None;
            }
        }

        if let Some(lock) = self.confirm_force_unlock.clone() {
            let mut open = true;
            let mut end = false;
            egui::Window::new("End check-out").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
                ui.label(format!("{} is checked out by {} since {}.", lock.path, lock.owner, lock.since));
                ui.weak("Ending it lets others save new versions. Work they have not saved yet may then clash with theirs.");
                ui.add_space(6.0);
                if ui.button("End check-out").clicked() {
                    end = true;
                }
            });
            if end {
                self.confirm_force_unlock = None;
                self.check_in(ctx, lock.path, true);
            } else if !open {
                self.confirm_force_unlock = None;
            }
        }

        if self.deleted_open {
            let mut open = true;
            let mut bring_back = None;
            egui::Window::new("Deleted files").open(&mut open).collapsible(false).default_width(420.0).show(ctx, |ui| {
                ui.weak("Files deleted from this project. Bringing one back makes its last state a new version.");
                ui.add_space(6.0);
                match &self.deleted {
                    None => {
                        ui.spinner();
                    }
                    Some(list) if list.is_empty() => {
                        ui.weak("Nothing was deleted.");
                    }
                    Some(list) => {
                        egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                            egui::Grid::new("deleted").num_columns(3).spacing([12.0, 6.0]).striped(true).show(ui, |ui| {
                                for item in list {
                                    ui.label(&item.path);
                                    ui.weak(format!("{} · {}", item.date, item.author));
                                    if ui.button("Bring back").clicked() {
                                        bring_back = Some(item.clone());
                                    }
                                    ui.end_row();
                                }
                            });
                        });
                    }
                }
            });
            if let Some(item) = bring_back {
                self.undelete(ctx, item);
            }
            if !open {
                self.deleted_open = false;
                self.deleted = None;
            }
        }

        if let Some(paths) = self.confirm_delete.clone() {
            let mut open = true;
            let mut decided = None;
            egui::Window::new("Delete").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
                match paths.as_slice() {
                    [path] => ui.label(format!("Delete {path}?")),
                    _ => ui.label(format!("Delete {} items?", paths.len())),
                };
                ui.weak("Deleted files can be brought back under Deleted files.");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Delete").clicked() {
                        decided = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decided = Some(false);
                    }
                });
            });
            match decided {
                Some(true) => {
                    self.confirm_delete = None;
                    self.delete(ctx, paths);
                }
                Some(false) => self.confirm_delete = None,
                None if !open => self.confirm_delete = None,
                None => {}
            }
        }
    }
}

// ----- helpers -------------------------------------------------------------

/// Sends the saved versions and says how that went. A failed send is not an
/// error of the save: the version exists and goes out with the next sync.
fn send_note(repo: &Repo, done: &str) -> String {
    if repo.remote_url().is_none() {
        return format!("{done} (on this computer only)");
    }
    match repo.send() {
        Ok(()) => format!("{done} and sent it to the server"),
        Err(error) => format!("{done} on this computer; sending failed: {error:#}"),
    }
}

/// A few file names for a status line.
fn list_files(files: &[String]) -> String {
    let names: Vec<&str> = files.iter().take(3).map(|f| f.rsplit('/').next().unwrap_or(f)).collect();
    let mut text = names.join(", ");
    if files.len() > names.len() {
        text.push_str(&format!(" and {} more", files.len() - names.len()));
    }
    text
}

fn project_url<'a>(config: &Config, remote: &'a RemoteProject) -> &'a str {
    if config.use_ssh && !remote.ssh_url.is_empty() { &remote.ssh_url } else { &remote.clone_url }
}

/// Names become folder and repository names, so keep them plain.
fn check_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(anyhow!("a name is needed"));
    }
    let plain = name.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '));
    if !plain || name.starts_with('.') || name.ends_with('.') || name.ends_with(' ') {
        return Err(anyhow!("use letters, digits, spaces, - _ and . in the name"));
    }
    Ok(())
}

/// Whether a host CAD program (SolidCraft) opens this file itself.
fn opens_in_host(name: &str) -> bool {
    let extension = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    matches!(
        extension.as_str(),
        "sc" | "scprt" | "scasm" | "solidcraft" | "step" | "stp" | "iges" | "igs" | "stl" | "3mf" | "obj" | "glb" | "gltf"
    )
}

/// Opens a file: native and STEP files with the chosen CAD program, anything
/// else (and everything when no program is chosen) with the system's default.
fn launch(program: &str, file: &std::path::Path) -> Result<()> {
    let extension = file.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let cad = matches!(extension.as_str(), "sc" | "scprt" | "scasm" | "solidcraft" | "step" | "stp");
    if cad && !program.trim().is_empty() {
        std::process::Command::new(program.trim())
            .arg(file)
            .spawn()
            .with_context(|| format!("start {program}"))?;
        return Ok(());
    }
    open::that(file).with_context(|| format!("open {}", file.display()))
}

fn kind_color(entry: &Entry) -> (Color32, String) {
    if entry.is_dir {
        return (Color32::from_rgb(196, 148, 62), "folder".into());
    }
    let extension = entry.name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    let color = match extension.as_str() {
        "sc" | "scprt" | "scasm" | "solidcraft" | "json" => Color32::from_rgb(64, 124, 200),
        "step" | "stp" | "iges" | "igs" => Color32::from_rgb(46, 150, 140),
        "stl" | "obj" | "glb" => Color32::from_rgb(140, 100, 190),
        "3mf" => Color32::from_rgb(86, 156, 84),
        _ => Color32::from_rgb(110, 114, 122),
    };
    (color, if extension.is_empty() { "file".into() } else { extension })
}

fn shorten(name: &str, max: usize) -> String {
    if name.chars().count() <= max {
        return name.to_string();
    }
    let head: String = name.chars().take(max.saturating_sub(1)).collect();
    format!("{head}…")
}

/// Draws one file or folder tile and returns its click response.
fn tile(
    ui: &mut egui::Ui,
    entry: &Entry,
    selected: bool,
    versions: u32,
    change: Option<Change>,
    thumb: Option<&egui::TextureHandle>,
    lock: Option<bool>,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(TILE, Sense::click_and_drag());
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let dropping = entry.is_dir && response.dnd_hover_payload::<DragItems>().is_some();
    let visuals = ui.visuals();
    let painter = ui.painter_at(rect);
    let background = if selected {
        visuals.selection.bg_fill.gamma_multiply(0.45)
    } else if response.hovered() {
        visuals.widgets.hovered.weak_bg_fill
    } else {
        visuals.faint_bg_color
    };
    painter.rect_filled(rect, CornerRadius::same(8), background);
    if selected || dropping {
        let width = if dropping { 2.5 } else { 1.5 };
        painter.rect_stroke(rect, CornerRadius::same(8), Stroke::new(width, visuals.selection.bg_fill), StrokeKind::Inside);
    }

    // The preview block: the kind's colour with the extension on it.
    let (color, kind) = kind_color(entry);
    let preview = egui::Rect::from_min_size(rect.min + Vec2::new(12.0, 12.0), Vec2::new(TILE.x - 24.0, 96.0));
    // A file that is only on the server gets an outline instead of a filled
    // block, plus a download arrow, so it stands apart in any theme.
    let label_color = if let Some(texture) = thumb {
        // The preview on a neutral card, with the kind in a corner.
        painter.rect_filled(preview, CornerRadius::same(6), visuals.widgets.inactive.weak_bg_fill);
        let [w, h] = texture.size_vec2().into();
        let scale = ((preview.width() - 6.0) / w).min((preview.height() - 6.0) / h);
        let picture = egui::Rect::from_center_size(preview.center(), Vec2::new(w, h) * scale);
        painter.image(
            texture.id(),
            picture,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        let tag = painter.layout_no_wrap(kind.to_uppercase(), FontId::proportional(10.0), Color32::WHITE);
        let tag_rect = egui::Rect::from_min_size(
            egui::pos2(preview.left() + 4.0, preview.bottom() - tag.size().y - 8.0),
            tag.size() + Vec2::new(8.0, 4.0),
        );
        painter.rect_filled(tag_rect, CornerRadius::same(4), color);
        painter.galley(tag_rect.min + Vec2::new(4.0, 2.0), tag, Color32::WHITE);
        None
    } else if entry.on_server_only {
        let [r, g, b, _] = color.to_array();
        painter.rect_filled(preview, CornerRadius::same(6), Color32::from_rgba_unmultiplied(r, g, b, 28));
        painter.rect_stroke(preview, CornerRadius::same(6), Stroke::new(2.0, color), StrokeKind::Inside);
        let tip = preview.right_bottom() + Vec2::new(-14.0, -8.0);
        let stroke = Stroke::new(2.0, color);
        painter.line_segment([tip - Vec2::new(0.0, 14.0), tip], stroke);
        painter.line_segment([tip, tip + Vec2::new(-5.0, -5.0)], stroke);
        painter.line_segment([tip, tip + Vec2::new(5.0, -5.0)], stroke);
        Some(color)
    } else {
        painter.rect_filled(preview, CornerRadius::same(6), color);
        Some(Color32::WHITE)
    };
    if let Some(label_color) = label_color {
        painter.text(
            preview.center(),
            Align2::CENTER_CENTER,
            kind.to_uppercase(),
            FontId::proportional(if kind.len() > 5 { 13.0 } else { 17.0 }),
            label_color,
        );
    }

    // Check-out, bottom right of the picture.
    if let Some(mine) = lock {
        let center = preview.right_bottom() + Vec2::new(-14.0, -14.0);
        painter.circle_filled(center, 11.0, Color32::from_black_alpha(160));
        paint_padlock(&painter, center, lock_color(mine));
    }
    // Version badge, top right: clicking it lists the versions.
    if let Some(badge) = version_badge(rect, versions, entry) {
        let hovered = ui.rect_contains_pointer(badge);
        let fill = if hovered { visuals.selection.bg_fill } else { Color32::from_black_alpha(150) };
        painter.rect_filled(badge, CornerRadius::same(9), fill);
        let text = format!("v{versions}");
        painter.text(badge.center(), Align2::CENTER_CENTER, text, FontId::proportional(12.0), Color32::WHITE);
    }

    // Change marker, top left.
    if let Some(change) = change {
        let color = match change {
            Change::New => Color32::from_rgb(110, 200, 110),
            Change::Modified => Color32::from_rgb(240, 170, 60),
        };
        painter.circle_filled(preview.left_top() + Vec2::new(11.0, 11.0), 5.5, color);
        painter.circle_stroke(preview.left_top() + Vec2::new(11.0, 11.0), 5.5, Stroke::new(1.0, Color32::from_black_alpha(160)));
    }

    painter.text(
        egui::pos2(rect.center().x, preview.bottom() + 8.0),
        Align2::CENTER_TOP,
        shorten(&entry.name, 19),
        FontId::proportional(13.0),
        visuals.text_color(),
    );
    let note = if entry.is_dir {
        String::new()
    } else if entry.on_server_only {
        format!("{} · on server", human_size(entry.size))
    } else {
        human_size(entry.size)
    };
    painter.text(
        egui::pos2(rect.center().x, preview.bottom() + 26.0),
        Align2::CENTER_TOP,
        note,
        FontId::proportional(11.0),
        visuals.weak_text_color(),
    );

    let state = match (change, entry.on_server_only) {
        (_, true) => "\nNot downloaded yet: it is fetched when you open it",
        (Some(Change::New), _) => "\nNew: not saved as a version yet",
        (Some(Change::Modified), _) => "\nChanged since the last version",
        (None, _) => "",
    };
    response.on_hover_text(format!("{}{state}", entry.name))
}

/// Where a tile's version badge lies, if it has one.
fn version_badge(tile: egui::Rect, versions: u32, entry: &Entry) -> Option<egui::Rect> {
    if versions == 0 || entry.is_dir {
        return None;
    }
    let preview = egui::Rect::from_min_size(tile.min + Vec2::new(12.0, 12.0), Vec2::new(TILE.x - 24.0, 96.0));
    let width = 21.0 + 7.0 * versions.to_string().len() as f32;
    Some(egui::Rect::from_min_size(preview.right_top() + Vec2::new(-width - 4.0, 4.0), Vec2::new(width, 18.0)))
}

/// Where the columns of the list view lie inside a row.
struct Columns {
    icon: egui::Rect,
    name: egui::Rect,
    folder: Option<egui::Rect>,
    versions: egui::Rect,
    modified: egui::Rect,
    by: egui::Rect,
    size: egui::Rect,
}

const ROW_HEIGHT: f32 = 30.0;

fn columns(rect: egui::Rect, with_folder: bool) -> Columns {
    let column = |left: f32, width: f32| {
        egui::Rect::from_min_size(egui::pos2(left, rect.top()), Vec2::new(width.max(0.0), rect.height()))
    };
    let right = rect.right() - 8.0;
    let size = column(right - 80.0, 80.0);
    // A narrow list keeps name, versions and size only.
    let narrow = rect.width() < 560.0;
    let (by, modified) = if narrow {
        (column(size.left(), 0.0), column(size.left(), 0.0))
    } else {
        let by = column(size.left() - 130.0, 124.0);
        (by, column(by.left() - 130.0, 124.0))
    };
    let versions = column(modified.left() - 70.0, 64.0);
    let icon = column(rect.left() + 8.0, 28.0);
    let name_left = icon.right() + 10.0;
    let (name, folder) = if with_folder {
        let space = versions.left() - name_left;
        (column(name_left, space * 0.55 - 6.0), Some(column(name_left + space * 0.55, space * 0.45 - 6.0)))
    } else {
        (column(name_left, versions.left() - name_left - 6.0), None)
    };
    Columns { icon, name, folder, versions, modified, by, size }
}

/// The column titles of the list view. Returns the column that was clicked.
fn list_header(ui: &mut egui::Ui, sort: Sort, descending: bool, with_folder: bool) -> Option<Sort> {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 24.0), Sense::hover());
    let cols = columns(rect, with_folder);
    let mut clicked = None;
    let mut title = |ui: &mut egui::Ui, area: egui::Rect, label: &str, key: Option<Sort>| {
        let id = ui.scope_id().with(("column", label));
        let response = ui.interact(area, id, if key.is_some() { Sense::click() } else { Sense::hover() });
        let color = if response.hovered() && key.is_some() {
            ui.visuals().strong_text_color()
        } else {
            ui.visuals().weak_text_color()
        };
        let painter = ui.painter().with_clip_rect(area);
        let drawn = painter.text(
            egui::pos2(area.left(), area.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(12.0),
            color,
        );
        if key == Some(sort) {
            // A small triangle: up for ascending, down for descending.
            let c = egui::pos2(drawn.right() + 8.0, area.center().y);
            let (tip, base) = if descending { (3.5, -3.5) } else { (-3.5, 3.5) };
            painter.add(egui::Shape::convex_polygon(
                vec![egui::pos2(c.x, c.y + tip), egui::pos2(c.x - 4.0, c.y + base), egui::pos2(c.x + 4.0, c.y + base)],
                color,
                Stroke::NONE,
            ));
        }
        if response.clicked() {
            clicked = key;
        }
    };
    title(ui, cols.name, "Name", Some(Sort::Name));
    if let Some(folder) = cols.folder {
        title(ui, folder, "Folder", None);
    }
    title(ui, cols.versions, "Versions", Some(Sort::Versions));
    title(ui, cols.modified, "Modified", Some(Sort::Modified));
    title(ui, cols.by, "By", None);
    title(ui, cols.size, "Size", Some(Sort::Size));
    let y = rect.bottom() - 0.5;
    ui.painter().hline(rect.x_range(), y, ui.visuals().widgets.noninteractive.bg_stroke);
    clicked
}

/// Draws one row of the list view and returns its response.
#[allow(clippy::too_many_arguments)]
fn row(
    ui: &mut egui::Ui,
    entry: &Entry,
    selected: bool,
    info: &FileInfo,
    change: Option<Change>,
    thumb: Option<&egui::TextureHandle>,
    with_folder: bool,
    lock: Option<bool>,
) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_HEIGHT), Sense::click_and_drag());
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let dropping = entry.is_dir && response.dnd_hover_payload::<DragItems>().is_some();
    let visuals = ui.visuals();
    let painter = ui.painter_at(rect);
    if selected {
        painter.rect_filled(rect, CornerRadius::same(4), visuals.selection.bg_fill.gamma_multiply(0.45));
    } else if response.hovered() {
        painter.rect_filled(rect, CornerRadius::same(4), visuals.widgets.hovered.weak_bg_fill);
    }
    if dropping {
        painter.rect_stroke(rect, CornerRadius::same(4), Stroke::new(2.0, visuals.selection.bg_fill), StrokeKind::Inside);
    }
    let cols = columns(rect, with_folder);

    // The icon: the preview, or the kind's colour.
    let (color, kind) = kind_color(entry);
    let icon = egui::Rect::from_center_size(cols.icon.center(), Vec2::new(26.0, 22.0));
    if let Some(texture) = thumb {
        let size = texture.size_vec2();
        let scale = (icon.width() / size.x).min(icon.height() / size.y);
        let picture = egui::Rect::from_center_size(icon.center(), size * scale);
        painter.image(
            texture.id(),
            picture,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else if entry.on_server_only {
        painter.rect_stroke(icon, CornerRadius::same(4), Stroke::new(1.5, color), StrokeKind::Inside);
    } else {
        painter.rect_filled(icon, CornerRadius::same(4), color);
        let short: String = if entry.is_dir { String::new() } else { kind.chars().take(4).collect::<String>().to_uppercase() };
        painter.text(icon.center(), Align2::CENTER_CENTER, short, FontId::proportional(8.0), Color32::WHITE);
    }
    if let Some(change) = change {
        let dot = match change {
            Change::New => Color32::from_rgb(110, 200, 110),
            Change::Modified => Color32::from_rgb(240, 170, 60),
        };
        painter.circle_filled(icon.left_top() + Vec2::new(2.0, 2.0), 4.0, dot);
    }

    let text = |area: egui::Rect, value: String, strong: bool| {
        let color = if strong { visuals.text_color() } else { visuals.weak_text_color() };
        painter.with_clip_rect(area).text(
            egui::pos2(area.left(), area.center().y),
            Align2::LEFT_CENTER,
            value,
            FontId::proportional(13.0),
            color,
        );
    };
    let name_area = if let Some(mine) = lock {
        paint_padlock(&painter, egui::pos2(cols.name.left() + 6.0, cols.name.center().y), lock_color(mine));
        egui::Rect::from_min_max(egui::pos2(cols.name.left() + 18.0, cols.name.top()), cols.name.max)
    } else {
        cols.name
    };
    text(name_area, entry.name.clone(), !entry.on_server_only);
    if let Some(folder) = cols.folder {
        let location = entry.path.rsplit_once('/').map(|(dir, _)| dir.to_string()).unwrap_or_else(|| "/".into());
        text(folder, location, false);
    }
    if !entry.is_dir {
        if info.versions > 0 {
            text(cols.versions, format!("v{}", info.versions), true);
            text(cols.modified, info.date.clone(), false);
            text(cols.by, info.author.clone(), false);
        }
        let size = if entry.on_server_only { format!("{} · server", human_size(entry.size)) } else { human_size(entry.size) };
        text(cols.size, size, false);
    }
    response
}

/// Green for my own check-out, red for someone else's.
fn lock_color(mine: bool) -> Color32 {
    if mine { Color32::from_rgb(110, 200, 110) } else { Color32::from_rgb(235, 100, 100) }
}

/// A small padlock centred on `center`.
fn paint_padlock(painter: &egui::Painter, center: egui::Pos2, color: Color32) {
    let shackle = egui::Rect::from_center_size(center + Vec2::new(0.0, -3.0), Vec2::new(7.0, 8.0));
    painter.rect_stroke(shackle, CornerRadius::same(3), Stroke::new(1.6, color), StrokeKind::Middle);
    let body = egui::Rect::from_center_size(center + Vec2::new(0.0, 2.5), Vec2::new(11.0, 8.0));
    painter.rect_filled(body, CornerRadius::same(2), color);
}
