//! Preview pictures for the file tiles.
//!
//! Two sources, tried in this order:
//! 1. A picture the file carries itself: a SolidCraft design (`.sc`) keeps one at
//!    `cache/thumbnail.png`, and many 3MF files (slicers) keep one under `Metadata/`.
//!    Reading it is quick and needs no other program.
//! 2. A picture drawn by `solidcraft-cli snapshot`, for STL, STEP, OBJ, glTF and the
//!    files of step 1 that carry none. That takes a few seconds, so the result is kept
//!    in the cache folder, keyed by the file's path, size and modification time.
//!
//! A file that gives no picture is remembered as such, so it is not tried again until
//! it changes.

use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};

use crate::config::Config;

/// Longest side of a picture as the tiles get it, in pixels.
pub const SIZE: u32 = 256;
/// A snapshot that takes longer than this is given up.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(90);
/// Embedded pictures larger than this are not read.
const MAX_EMBEDDED: u64 = 16 << 20;

/// Extensions `solidcraft-cli snapshot` can draw.
const DRAWN: &[&str] = &["sc", "stl", "3mf", "step", "stp", "obj", "glb", "gltf"];

/// A decoded picture, ready for a texture: RGBA, row by row.
#[derive(Debug, Clone)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// True when a preview can be made for a file with this name.
pub fn supported(name: &str) -> bool {
    let ext = extension(Path::new(name));
    DRAWN.contains(&ext.as_str())
}

/// What identifies one state of a file: its size and modification time.
pub fn stamp(file: &Path) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(file).ok()?;
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    Some((meta.len(), modified))
}

/// The preview of `file`, from the cache when it is there. `cli` is the
/// `solidcraft-cli` program; empty means look for it on the `PATH`.
/// `Ok(None)` means the file gives no picture.
pub fn preview(file: &Path, cli: &str) -> Result<Option<Picture>> {
    let (size, modified) = stamp(file).ok_or_else(|| anyhow!("{} cannot be read", file.display()))?;
    let dir = Config::cache_dir().join("thumbs");
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let key = {
        let mut hasher = DefaultHasher::new();
        file.hash(&mut hasher);
        size.hash(&mut hasher);
        modified.hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    };
    let cached = dir.join(format!("{key}.png"));
    let none = dir.join(format!("{key}.none"));
    if cached.exists() {
        return decode(&std::fs::read(&cached)?).map(Some);
    }
    if none.exists() {
        return Ok(None);
    }

    let png = match embedded(file) {
        Some(png) => Some(png),
        None => snapshot(file, cli, &dir.join(format!("{key}.tmp.png")))?,
    };
    let Some(png) = png else {
        let _ = std::fs::write(&none, b"");
        return Ok(None);
    };
    let picture = match decode(&png) {
        Ok(picture) => picture,
        Err(_) => {
            let _ = std::fs::write(&none, b"");
            return Ok(None);
        }
    };
    // Keep the small version: the tiles never need more.
    let small = encode(&picture)?;
    std::fs::write(&cached, small).with_context(|| format!("write {}", cached.display()))?;
    Ok(Some(picture))
}

/// The picture a design or 3MF file carries, if it has one.
fn embedded(file: &Path) -> Option<Vec<u8>> {
    let names: &[&str] = match extension(file).as_str() {
        "sc" => &["cache/thumbnail.png"],
        "3mf" => &[
            "Metadata/thumbnail.png",
            "Metadata/plate_1.png",
            "Metadata/top_1.png",
            "Thumbnails/thumbnail.png",
        ],
        _ => return None,
    };
    let mut archive = zip::ZipArchive::new(File::open(file).ok()?).ok()?;
    for name in names {
        let Ok(entry) = archive.by_name(name) else { continue };
        if entry.size() > MAX_EMBEDDED {
            continue;
        }
        let mut png = Vec::with_capacity(entry.size() as usize);
        if entry.take(MAX_EMBEDDED).read_to_end(&mut png).is_ok() && png.starts_with(b"\x89PNG") {
            return Some(png);
        }
    }
    None
}

/// Draws the file with `solidcraft-cli snapshot`. `Ok(None)` when no
/// picture came out of it; an error when the program cannot be run at all.
fn snapshot(file: &Path, cli: &str, out: &Path) -> Result<Option<Vec<u8>>> {
    if !DRAWN.contains(&extension(file).as_str()) {
        return Ok(None);
    }
    let program = if cli.trim().is_empty() { PathBuf::from("solidcraft-cli") } else { PathBuf::from(cli.trim()) };
    let _ = std::fs::remove_file(out);
    let side = SIZE.to_string();
    let mut child = Command::new(&program)
        .arg("snapshot")
        .arg("--in")
        .arg(file)
        .arg("--out")
        .arg(out)
        .args(["--width", &side, "--height", &side, "--view", "iso", "--no-grid", "--no-axes", "--transparent"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| {
            anyhow!(
                "SolidCraft's command-line program ({}) could not be started: {error}. \
                 Set it in Settings to get previews of meshes and STEP files.",
                program.display()
            )
        })?;
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > SNAPSHOT_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!("the preview of {} took too long", file.display());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if !status.success() {
        let _ = std::fs::remove_file(out);
        return Ok(None);
    }
    let png = std::fs::read(out).ok();
    let _ = std::fs::remove_file(out);
    Ok(png)
}

/// PNG bytes to RGBA, scaled down to [`SIZE`].
fn decode(png: &[u8]) -> Result<Picture> {
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png).context("read a preview picture")?;
    let image = if image.width() > SIZE || image.height() > SIZE { image.thumbnail(SIZE, SIZE) } else { image };
    let rgba = image.to_rgba8();
    Ok(Picture { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw() })
}

fn encode(picture: &Picture) -> Result<Vec<u8>> {
    let image = image::RgbaImage::from_raw(picture.width, picture.height, picture.rgba.clone())
        .ok_or_else(|| anyhow!("a preview picture has the wrong size"))?;
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .context("write a preview picture")?;
    Ok(png)
}

fn extension(file: &Path) -> String {
    file.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([200, 30, 30, 255]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn zip_with(path: &Path, name: &str, bytes: &[u8]) {
        let mut writer = zip::ZipWriter::new(File::create(path).unwrap());
        writer.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        writer.write_all(bytes).unwrap();
        writer.finish().unwrap();
    }

    #[test]
    fn embedded_pictures_are_found_and_cached() {
        let tmp = tempfile::tempdir().unwrap();
        // SAFETY: this test is the only one in the crate that sets the variable.
        unsafe { std::env::set_var("PARTSHELF_HOME", tmp.path()) };

        let design = tmp.path().join("part.sc");
        zip_with(&design, "cache/thumbnail.png", &png(512, 300));
        let picture = preview(&design, "/nonexistent/solidcraft-cli").unwrap().unwrap();
        assert_eq!((picture.width, picture.height), (256, 150));
        assert_eq!(picture.rgba.len(), 256 * 150 * 4);
        // The second time it comes from the cache.
        let again = preview(&design, "/nonexistent/solidcraft-cli").unwrap().unwrap();
        assert_eq!(again.rgba, picture.rgba);

        let print = tmp.path().join("plate.3MF");
        zip_with(&print, "Metadata/plate_1.png", &png(64, 64));
        assert_eq!(preview(&print, "").unwrap().unwrap().width, 64);

        // A mesh needs the program; without it the error says so.
        let mesh = tmp.path().join("bracket.stl");
        std::fs::write(&mesh, b"solid x\nendsolid x\n").unwrap();
        let error = preview(&mesh, "/nonexistent/solidcraft-cli").unwrap_err();
        assert!(error.to_string().contains("could not be started"));

        assert!(supported("A.STEP"));
        assert!(!supported("notes.txt"));
    }
}
