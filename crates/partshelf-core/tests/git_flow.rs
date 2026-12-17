//! End-to-end check of the Git layer against a local server copy with LFS.

use std::fs;
use std::path::Path;

use partshelf_core::git::{Change, GitEnv, Incoming, Repo};

fn env(home: &Path) -> GitEnv {
    GitEnv::default()
        .with("GIT_AUTHOR_NAME", "Test Person")
        .with("GIT_AUTHOR_EMAIL", "test@example.org")
        .with("GIT_COMMITTER_NAME", "Test Person")
        .with("GIT_COMMITTER_EMAIL", "test@example.org")
        // Keep the machine's own Git settings out of the test.
        .with("GIT_CONFIG_GLOBAL", home.join("gitconfig").to_str().unwrap())
        .with("GIT_CONFIG_NOSYSTEM", "1")
}

fn mesh(seed: u8) -> Vec<u8> {
    (0..200_000u32).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

#[test]
fn versions_travel_between_two_computers() {
    let tmp = tempfile::tempdir().unwrap();
    let env = env(tmp.path());
    let extensions = vec!["stl".to_string(), "3mf".to_string(), "step".to_string()];

    // A bare repository stands in for the server.
    let server = tmp.path().join("server.git");
    let status = std::process::Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(&server)
        .output()
        .unwrap();
    assert!(status.status.success());
    let url = format!("file://{}", server.display());

    // Computer A creates the project and saves two files.
    let a = Repo::init(&tmp.path().join("a"), &extensions, env.clone()).unwrap();
    fs::write(a.abs("bracket.STL"), mesh(1)).unwrap();
    fs::write(a.abs("bracket.json"), "{\"format\":\"solidcraft/1\"}\n").unwrap();
    assert_eq!(a.changes().unwrap().get("bracket.STL"), Some(&Change::New));
    assert!(a.save(None, "First version").unwrap());
    assert!(a.changes().unwrap().is_empty());
    assert!(!a.save(None, "Nothing changed").unwrap());
    a.new_folder("drawings").unwrap();
    a.set_remote(&url).unwrap();
    a.send().unwrap();
    assert_eq!(a.unsent(), Some(0));

    // Computer B gets the project: the mesh stays on the server.
    let b = Repo::clone_from(&url, &tmp.path().join("b"), env.clone()).unwrap();
    let entries = b.list_dir("").unwrap();
    let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["drawings", "bracket.json", "bracket.STL"]);
    let stl = entries.iter().find(|e| e.name == "bracket.STL").unwrap();
    assert!(stl.on_server_only, "the mesh must not be downloaded by the clone");
    assert_eq!(stl.size, 200_000);
    let json = entries.iter().find(|e| e.name == "bracket.json").unwrap();
    assert!(!json.on_server_only);
    assert!(b.changes().unwrap().is_empty());

    // Opening it downloads just that file.
    b.fetch_file("bracket.STL").unwrap();
    assert_eq!(fs::read(b.abs("bracket.STL")).unwrap(), mesh(1));
    assert!(b.changes().unwrap().is_empty());

    // A saves a second version; B receives it.
    fs::write(a.abs("bracket.STL"), mesh(2)).unwrap();
    assert_eq!(a.changes().unwrap().get("bracket.STL"), Some(&Change::Modified));
    assert!(a.save(Some(&["bracket.STL".to_string()]), "Thicker wall").unwrap());
    assert_eq!(a.unsent(), Some(1));
    a.send().unwrap();
    b.receive().unwrap();

    let versions = b.versions("bracket.STL").unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0].number, 2);
    assert_eq!(versions[0].comment, "Thicker wall");
    assert_eq!(versions[0].author, "Test Person");
    assert_eq!(versions[1].number, 1);
    assert_eq!(b.version_counts().unwrap().get("bracket.STL"), Some(&2));
    assert_eq!(b.version_counts().unwrap().get("bracket.json"), Some(&1));

    // An old version can be written out without touching the project.
    let old = tmp.path().join("old").join("bracket.STL");
    b.export_version(&versions[1], &old).unwrap();
    assert_eq!(fs::read(&old).unwrap(), mesh(1));
    b.export_version(&versions[0], &old).unwrap();
    assert_eq!(fs::read(&old).unwrap(), mesh(2));

    // Restoring version 1 makes it version 3.
    assert!(b.restore(&versions[1], "bracket.STL").unwrap());
    assert_eq!(fs::read(b.abs("bracket.STL")).unwrap(), mesh(1));
    let versions = b.versions("bracket.STL").unwrap();
    assert_eq!(versions.len(), 3);
    assert_eq!(versions[0].comment, "Restore version 1 of bracket.STL");
    b.send().unwrap();

    // Adding and deleting files.
    let outside = tmp.path().join("plate.3mf");
    fs::write(&outside, mesh(9)).unwrap();
    let added = b.import(&[outside], "drawings").unwrap();
    assert_eq!(added, ["drawings/plate.3mf"]);
    assert!(b.save(Some(&added), "Add plate").unwrap());
    b.delete("bracket.json").unwrap();
    assert!(!b.abs("bracket.json").exists());
    assert!(b.changes().unwrap().is_empty());
    b.send().unwrap();

    // A catches up and sees the same state.
    a.receive().unwrap();
    assert!(!a.abs("bracket.json").exists());
    let plate = a.list_dir("drawings").unwrap();
    assert_eq!(plate.len(), 1);
    assert!(plate[0].on_server_only);
    assert_eq!(plate[0].size, 200_000);
}

#[test]
fn background_check_takes_over_only_when_safe() {
    let tmp = tempfile::tempdir().unwrap();
    let env = env(tmp.path());
    let extensions = vec!["stl".to_string()];
    let server = tmp.path().join("server.git");
    let status = std::process::Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(&server)
        .output()
        .unwrap();
    assert!(status.status.success());
    let url = format!("file://{}", server.display());

    let a = Repo::init(&tmp.path().join("a"), &extensions, env.clone()).unwrap();
    a.set_remote(&url).unwrap();
    a.send().unwrap();
    let b = Repo::clone_from(&url, &tmp.path().join("b"), env.clone()).unwrap();
    assert_eq!(b.check_server().unwrap(), Incoming::default());

    // A clean folder takes the new version over; the mesh stays on the server.
    fs::write(a.abs("part.stl"), mesh(1)).unwrap();
    assert!(a.save(None, "Add part").unwrap());
    a.send().unwrap();
    let found = b.check_server().unwrap();
    assert_eq!(found.versions, 1);
    assert_eq!(found.files, ["part.stl"]);
    assert!(found.applied);
    let part = b.list_dir("").unwrap().into_iter().find(|e| e.name == "part.stl").unwrap();
    assert!(part.on_server_only);
    assert_eq!(b.check_server().unwrap(), Incoming::default());

    // Unsaved work in the folder: the new version is only reported.
    fs::write(a.abs("part.stl"), mesh(2)).unwrap();
    assert!(a.save(None, "Change part").unwrap());
    a.send().unwrap();
    fs::write(b.abs("notes.txt"), "draft").unwrap();
    let found = b.check_server().unwrap();
    assert_eq!(found.versions, 1);
    assert!(!found.applied);
    assert_eq!(b.versions("part.stl").unwrap().len(), 1);

    // With the folder clean again, the version is taken over.
    fs::remove_file(b.abs("notes.txt")).unwrap();
    assert!(b.check_server().unwrap().applied);

    // A version saved here that is not on the server yet goes out.
    fs::write(b.abs("notes.txt"), "draft").unwrap();
    assert!(b.save(None, "Add notes").unwrap());
    let found = b.check_server().unwrap();
    assert_eq!(found.sent, 1);
    a.receive().unwrap();
    assert!(a.abs("notes.txt").exists());
}

#[test]
fn rename_move_delete_and_bring_back() {
    let tmp = tempfile::tempdir().unwrap();
    let env = env(tmp.path());
    let a = Repo::init(&tmp.path().join("a"), &["stl".to_string()], env).unwrap();

    // A whole folder is added, hidden files left out, empty folders kept.
    let outside = tmp.path().join("fixture");
    fs::create_dir_all(outside.join("sub/empty")).unwrap();
    fs::create_dir_all(outside.join(".cache")).unwrap();
    fs::write(outside.join("top.stl"), mesh(1)).unwrap();
    fs::write(outside.join("sub/inner.stl"), mesh(2)).unwrap();
    fs::write(outside.join(".cache/x"), "x").unwrap();
    let added = a.import(&[outside], "").unwrap();
    assert_eq!(added, ["fixture/sub/empty/.gitkeep", "fixture/sub/inner.stl", "fixture/top.stl"]);
    assert!(a.save(Some(&added), "Add fixture").unwrap());
    assert!(!a.abs("fixture/.cache").exists());

    // Rename keeps the history; unsaved changes stay unsaved.
    fs::write(a.abs("fixture/top.stl"), mesh(3)).unwrap();
    a.rename("fixture/top.stl", "fixture/base.stl").unwrap();
    assert!(!a.abs("fixture/top.stl").exists());
    assert_eq!(a.changes().unwrap().get("fixture/base.stl"), Some(&Change::Modified));
    let versions = a.versions("fixture/base.stl").unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0].comment, "Rename top.stl to base.stl");
    assert!(a.save(None, "Thicker").unwrap());

    // Moving a folder, and into itself is refused.
    assert!(a.rename("fixture", "fixture/sub/fixture").is_err());
    a.rename("fixture/sub", "sub").unwrap();
    assert!(a.abs("sub/inner.stl").exists());
    assert!(a.abs("sub/empty").is_dir());
    assert!(a.rename("sub/inner.stl", "fixture/base.stl").is_err());

    // Deleted files can be brought back in their last state.
    a.delete("fixture/base.stl").unwrap();
    a.delete("sub").unwrap();
    let deleted = a.deleted().unwrap();
    let paths: Vec<_> = deleted.iter().map(|d| d.path.as_str()).collect();
    assert_eq!(paths, ["sub/inner.stl", "fixture/base.stl"]);
    let base = deleted.iter().find(|d| d.path == "fixture/base.stl").unwrap();
    a.undelete(base).unwrap();
    assert_eq!(fs::read(a.abs("fixture/base.stl")).unwrap(), mesh(3));
    assert!(a.changes().unwrap().is_empty());
    assert_eq!(a.deleted().unwrap().len(), 1);
    assert!(a.undelete(base).is_err());
}

#[test]
fn history_info_copies_batches_and_new_versions() {
    let tmp = tempfile::tempdir().unwrap();
    let env = env(tmp.path());
    let a = Repo::init(&tmp.path().join("a"), &["stl".to_string()], env).unwrap();
    fs::write(a.abs("one.stl"), mesh(1)).unwrap();
    fs::write(a.abs("two.stl"), mesh(2)).unwrap();
    assert!(a.save(None, "Add parts").unwrap());
    fs::write(a.abs("one.stl"), mesh(3)).unwrap();
    assert!(a.save(None, "Change one").unwrap());
    a.rename("one.stl", "first.stl").unwrap();

    // The history follows the rename: three versions, the newest the rename.
    let info = a.file_info().unwrap();
    let first = &info["first.stl"];
    assert_eq!(first.versions, 3);
    assert_eq!(first.comment, "Rename one.stl to first.stl");
    assert_eq!(first.author, "Test Person");
    assert!(!first.created.is_empty());
    assert!(!info.contains_key("one.stl"));
    assert_eq!(info["two.stl"].versions, 1);

    // Several items move as one version.
    a.new_folder("bin").unwrap();
    let moves = vec![
        ("first.stl".to_string(), "bin/first.stl".to_string()),
        ("two.stl".to_string(), "bin/two.stl".to_string()),
    ];
    a.move_many(&moves).unwrap();
    assert_eq!(a.versions("bin/two.stl").unwrap()[0].comment, "Move 2 items to bin");
    // A clash stops all of them.
    fs::write(a.abs("x.stl"), mesh(4)).unwrap();
    fs::write(a.abs("y.stl"), mesh(5)).unwrap();
    let clash = vec![("x.stl".to_string(), "bin/z.stl".to_string()), ("y.stl".to_string(), "bin/z.stl".to_string())];
    assert!(a.move_many(&clash).is_err());
    assert!(a.abs("x.stl").exists() && a.abs("y.stl").exists());
    // Unsaved files are only removed from the folder.
    a.delete_many(&["x.stl".to_string(), "y.stl".to_string()]).unwrap();
    assert!(a.changes().unwrap().is_empty());

    // A copy is a new file with its own history.
    a.copy("bin/two.stl", "two copy.stl").unwrap();
    assert_eq!(fs::read(a.abs("two copy.stl")).unwrap(), mesh(2));
    assert_eq!(a.versions("two copy.stl").unwrap().len(), 1);
    a.copy("bin", "bin2").unwrap();
    assert!(a.abs("bin2/first.stl").exists());
    assert!(a.changes().unwrap().is_empty());

    // A file from elsewhere becomes the next version.
    let outside = tmp.path().join("export.stl");
    fs::write(&outside, mesh(9)).unwrap();
    assert!(a.replace_with("bin/two.stl", &outside, "").unwrap());
    assert_eq!(fs::read(a.abs("bin/two.stl")).unwrap(), mesh(9));
    assert_eq!(a.versions("bin/two.stl").unwrap()[0].comment, "New version of two.stl from export.stl");
    assert!(!a.replace_with("bin/two.stl", &outside, "").unwrap());

    a.delete_many(&["bin".to_string(), "bin2".to_string()]).unwrap();
    assert_eq!(a.deleted().unwrap().len(), 4);
}

#[test]
fn check_outs_are_read_from_git_lfs() {
    use partshelf_core::git::parse_locks;
    let list = r#"[{"id":"7","path":"parts/housing.stl","owner":{"name":"daniel"},"locked_at":"2026-12-17T14:35:12Z"}]"#;
    let locks = parse_locks(list).unwrap();
    assert_eq!(locks.len(), 1);
    assert_eq!(locks[0].path, "parts/housing.stl");
    assert_eq!(locks[0].owner, "daniel");
    assert_eq!(locks[0].since, "2026-12-17 14:35");
    let one = r#"{"id":"8","path":"lid.sc","owner":{"name":"anna"},"locked_at":"2026-12-18T09:00:00Z"}"#;
    assert_eq!(parse_locks(one).unwrap()[0].owner, "anna");
    assert!(parse_locks("").unwrap().is_empty());
    assert!(parse_locks("[]").unwrap().is_empty());
    assert!(parse_locks("not json").is_err());

    // A project only on this computer has none, and cannot check out.
    let tmp = tempfile::tempdir().unwrap();
    let a = Repo::init(&tmp.path().join("a"), &["stl".to_string()], env(tmp.path())).unwrap();
    assert!(a.locks().unwrap().is_empty());
    assert!(a.lock("x.stl").is_err());
}

#[test]
fn downloaded_copies_can_be_freed_again() {
    let tmp = tempfile::tempdir().unwrap();
    let env = env(tmp.path());
    let server = tmp.path().join("server.git");
    assert!(std::process::Command::new("git").args(["init", "--bare", "-b", "main"]).arg(&server).output().unwrap().status.success());
    let url = format!("file://{}", server.display());

    let a = Repo::init(&tmp.path().join("a"), &["stl".to_string()], env.clone()).unwrap();
    a.set_remote(&url).unwrap();
    fs::write(a.abs("part.stl"), mesh(1)).unwrap();
    fs::write(a.abs("notes.txt"), "kept in full").unwrap();
    assert!(a.save(None, "First").unwrap());
    fs::write(a.abs("part.stl"), mesh(2)).unwrap();
    assert!(a.save(None, "Second").unwrap());
    a.send().unwrap();

    // Old versions' copies go; the current one stays.
    assert!(a.lfs_storage() > 0);
    let freed = a.prune().unwrap();
    assert!(freed > 0, "nothing pruned");
    assert_eq!(fs::read(a.abs("part.stl")).unwrap(), mesh(2));

    // The current one can go too, and comes back when it is opened.
    let freed = a.free_up("part.stl").unwrap();
    assert!(freed > 0);
    assert_eq!(a.lfs_storage(), 0);
    let entry = a.list_dir("").unwrap().into_iter().find(|e| e.name == "part.stl").unwrap();
    assert!(entry.on_server_only);
    assert!(a.changes().unwrap().is_empty());
    a.fetch_file("part.stl").unwrap();
    assert_eq!(fs::read(a.abs("part.stl")).unwrap(), mesh(2));

    // Not for files kept in full, nor for unsaved changes.
    assert!(a.free_up("notes.txt").is_err());
    fs::write(a.abs("part.stl"), mesh(3)).unwrap();
    assert!(a.free_up("part.stl").is_err());
}
