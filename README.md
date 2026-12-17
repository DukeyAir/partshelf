# Partshelf

A project and file browser for CAD data, made for
[SolidCraft](https://github.com/tangency-labs/solidcraft). Projects are ordinary Git repositories on a Forgejo (or Gitea) server;
STEP, STL, 3MF and other large files are stored as whole versions through
Git LFS.

![Screenshot](docs/screenshot.png)

Status: prototype.

## What it does

- **Projects**: lists the projects on this computer and those on the server,
  creates new ones, and fetches existing ones with **Get**.
- **Folders and tiles**: each file shows its kind, size, version count (`v4`)
  and whether it is new (green dot) or changed (orange dot).
- **Versions**: **Save version** records the selected file with an optional
  comment and sends it to the server. **Save all changes** does the same for
  everything that changed.
- **History**: the right-hand panel lists every version of a file. **Open**
  writes a read-only copy of an old version and opens it; **Restore** makes an
  old version the current one again, as a new version on top.
- **Large files stay on the server**: fetching a project downloads only small
  pointers. A file's content is downloaded when you open it, or with
  **Download**.
- **Add files and folders**: with the buttons or by dropping them on the window.
- **Tiles or list**: tiles with previews, or a list with columns (versions,
  modified, by, size). Sort by name, date, size or versions.
- **Versions at a click**: click a file's version number, on its tile or in
  the list, to see its versions; open an older one read-only or restore it.
- **Search** the whole project by name.
- **Select several** items with Ctrl+click and Shift+click.
- **Right-click** a tile or row for its commands, free space for the folder's.
- **Rename, move, copy and paste, delete**: moving also by dragging items onto
  a folder or onto the path at the top. Deleted files can be brought back
  under **Deleted files**.
- **Upload new version**: a file from elsewhere becomes the next version.
- **Properties** of the selected file on the right: type, location, size,
  versions, who changed and created it when.
- **Background sync**: the open project is compared with the server every
  minute.
- **Check out and check in**: a checked-out file (padlock: green for yours,
  red for someone else's) can be saved, moved or deleted only by the person
  who checked it out.
- **Clean up**: removes downloaded copies of old versions from this computer.
  **Free up space** on a file deletes its downloaded copy; it stays on the
  server and comes back when you open it.
- Works without a server too; projects then live on this computer only.

## Requirements

- [Git](https://git-scm.com) and [Git LFS](https://git-lfs.com) on the `PATH`
- [Rust](https://rustup.rs) 1.85 or newer to build

## Build and run

```sh
cargo run --release
```

On Linux the file dialogs use the desktop portal (`xdg-desktop-portal`).

## Setup

Open **Settings** and fill in:

| Field | Meaning |
|---|---|
| Server address | For example `https://git.example.org` |
| Owner | User or organisation that owns the projects. Empty: you |
| API token | A Forgejo access token with the `repository` and `user` scopes, both read and write (creating a repository needs `user` write). Kept in the system's keyring (Secret Service, Keychain or Credential Manager) when there is one. Alternatively set the `PARTSHELF_TOKEN` environment variable |
| Transfer | HTTPS with the token (default) or SSH with your own key |
| Projects folder | Where the local copies live |
| CAD program | Opens `.sc`, `.scprt`, `.scasm`, `.step`, `.stp`. Empty: the system's default program |
| SolidCraft CLI | `solidcraft-cli`, which draws the previews of STL, STEP, OBJ and glTF files. Empty: `solidcraft-cli` on the `PATH` |
| In SolidCraft | Every save of a changed file in SolidCraft is a new version, commented "Saved in SolidCraft" (on by default) |
| Author name / e-mail | Written into versions. Empty: Git's own settings |

The settings are stored in `config.toml` in the user's configuration folder
(`~/.config/partshelf` on Linux), readable by the owner only. Set
`PARTSHELF_HOME` to use another folder. The token is in that file only when
no keyring is found; `PARTSHELF_NO_KEYRING` turns the keyring off.

### Which repositories are projects

A repository is listed as a project when it carries the topic `partshelf`.
Projects created here get the topic automatically. To list an existing
repository, add the topic on its page on the server.

### Which files go through LFS

New projects get a `.gitattributes` file that sends these extensions through
LFS, in any letter case: `stl`, `3mf`, `step`, `stp`, `iges`, `igs`, `obj`,
`glb`, `pdf`, `zip`. Change `lfs_extensions` in `config.toml` for new projects,
or edit `.gitattributes` in an existing one. Everything else, such as native
`.sc` designs, is stored as normal Git content.

## How it maps to Git

| In the window | In Git |
|---|---|
| Project | Repository with the topic `partshelf` |
| Save version | `git add` + `git commit` + `git push` |
| Version badge | Number of commits that changed the file, renames followed |
| On server | The file is an LFS pointer (`git lfs install --local --skip-smudge`) |
| Download / open | `git lfs pull --include <file>` |
| Open old version | `git cat-file` + `git lfs smudge` into the cache folder |
| Restore | Old content written back and committed as a new version |
| Rename / Move | `git mv` + `git commit` of the move only; the history follows the file |
| Add folder | The folder copied in, hidden files left out, empty folders kept with `.gitkeep` |
| Copy / Paste | A new file with its own history; a file that is only on the server is copied as a pointer |
| Upload new version | The chosen file copied over the project file and committed |
| Search | The project folder walked by name |
| Deleted files | `git log --diff-filter=D`; bringing one back writes its content from the version before the delete and commits it |
| Sync | `git fetch` + fast-forward + `git push` |
| Preview | `cache/thumbnail.png` of a `.sc`, `Metadata/*.png` of a 3MF, otherwise `solidcraft-cli snapshot`; only for downloaded files |
| Check out / Check in | `git lfs lock` / `git lfs unlock`; the padlocks come from `git lfs locks` |
| Clean up | `git lfs prune` (with `--verify-remote` on an HTTP server) and the read-only copies of old versions removed |
| Free up space | The LFS pointer written back over the file, its local object deleted, once the version is on the server |
| Background check | Every 60 s: `git fetch`; new versions are fast-forwarded when the folder has no unsaved changes, otherwise only shown; unsent versions are pushed |

Because the projects are plain repositories, any other Git client keeps working
on them.

## Layout

| Path | Content |
|---|---|
| `crates/partshelf-core` | Everything without a window: settings, the Git and LFS layer (runs the `git` program), the Forgejo client, previews |
| `crates/partshelf-egui` | The browser as an egui widget, `Browser::show(ui)` |
| `src/main.rs` | The standalone program: the widget in a window |
| `crates/partshelf-core/tests` | End-to-end tests of the Git layer against a local LFS remote, and of the settings |

Partshelf uses the same egui version as SolidCraft (0.37), so the widget can be
drawn in one of SolidCraft's panels as well.

## In SolidCraft

A [SolidCraft fork](https://github.com/DukeyAir/solidcraft/tree/partshelf)
shows the browser as a panel next to the design, and as **Projects** on the
start page. Designs opened there open in SolidCraft, and every save of a
changed file in SolidCraft becomes a new version (Settings, "In SolidCraft").

![Partshelf as a panel in SolidCraft](docs/solidcraft-panel.png)

![Partshelf on SolidCraft's start page](docs/solidcraft-start.png)

## Using the browser in another egui program

```rust
let mut browser = partshelf_egui::Browser::new(ctx);
browser.set_open_in_host(true); // designs and meshes are handed to the host
// every frame, inside a panel:
browser.show(ui);
// after the host saved a file: a new version, if it changed
browser.host_saved(ctx, &path, "My CAD");
for file in browser.take_opened() {
    // open `file` in the host
}
```

To try it in a side column: `cargo run --example side_panel`. Narrower than
640 points, the browser shows one column: the project as a menu at the top,
the details under the files.

## Tests

```sh
cargo test --workspace
```

## Not in the prototype yet

- Merging when two computers changed the same project at once (the sync
  stops and says so)
- Removing old versions from the server. Every version stays there; an
  administrator can delete LFS objects on the repository's LFS settings page
  in Forgejo.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option, the same as SolidCraft.
Unless you explicitly state otherwise, any contribution you submit for
inclusion shall be dual licensed as above, without any additional terms.
