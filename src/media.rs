//! Attachments: classification by file type and access to the media files
//! inside the export zip.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

/// Largest attachment we will read into memory (for inline images).
const MAX_INLINE_BYTES: u64 = 64 * 1024 * 1024;

// ------------------------------------------------------------ kinds ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Sticker,
    Video,
    Audio,
    Pdf,
    Contact,
    Other,
}

impl MediaKind {
    pub fn icon(self) -> &'static str {
        match self {
            MediaKind::Image | MediaKind::Sticker => "🖼",
            MediaKind::Video => "🎬",
            MediaKind::Audio => "🎤",
            MediaKind::Pdf => "📄",
            MediaKind::Contact => "👤",
            MediaKind::Other => "📎",
        }
    }
}

fn extension(file: &str) -> String {
    Path::new(file)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

/// Image formats that can be displayed inline (mapped to gpui's formats in `main`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Jpeg,
    Png,
    Webp,
    Gif,
    Bmp,
    Tiff,
}

pub fn image_format(file: &str) -> Option<ImageKind> {
    match extension(file).as_str() {
        "jpg" | "jpeg" => Some(ImageKind::Jpeg),
        "png" => Some(ImageKind::Png),
        "webp" => Some(ImageKind::Webp),
        "gif" => Some(ImageKind::Gif),
        "bmp" => Some(ImageKind::Bmp),
        "tif" | "tiff" => Some(ImageKind::Tiff),
        _ => None,
    }
}

pub fn kind_of(file: &str) -> MediaKind {
    let upper = file.to_ascii_uppercase();
    let ext = extension(file);
    match ext.as_str() {
        "webp" if upper.contains("STICKER") || upper.contains("STK-") => MediaKind::Sticker,
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "tif" | "tiff" | "heic" | "heif" => {
            MediaKind::Image
        }
        "mp4" | "mov" | "m4v" | "3gp" | "avi" | "mkv" | "webm" => MediaKind::Video,
        "opus" | "ogg" | "oga" | "m4a" | "mp3" | "aac" | "amr" | "wav" | "caf" | "flac" => {
            MediaKind::Audio
        }
        "pdf" => MediaKind::Pdf,
        "vcf" => MediaKind::Contact,
        _ => MediaKind::Other,
    }
}

/// Files that could run code when "opened". These are only revealed in the
/// file manager, never launched.
fn is_executable_like(file: &str) -> bool {
    matches!(
        extension(file).as_str(),
        "app" | "command" | "sh" | "bash" | "zsh" | "tool" | "pkg" | "dmg" | "exe" | "msi"
            | "bat" | "cmd" | "com" | "scr" | "ps1" | "vbs" | "js" | "jse" | "jar" | "scpt"
            | "workflow" | "action" | "apk" | "deb" | "rpm" | "appimage" | "desktop" | "lnk"
            | "reg" | "py" | "pl" | "rb"
    )
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

// ------------------------------------------------------------ store ----

struct Entry {
    index: usize,
    size: u64,
    /// File name without any directory part.
    name: String,
}

struct Inner {
    zip_path: PathBuf,
    /// Lower-cased file name -> entry.
    entries: HashMap<String, Entry>,
}

/// Access to the media files of an export. Cheap to clone and `Send`, so it
/// can be moved to a worker thread. Empty for plain `.txt` exports.
#[derive(Clone, Default)]
pub struct MediaStore {
    inner: Option<Arc<Inner>>,
}

impl MediaStore {
    /// Indexes every file in the zip by its file name.
    pub fn from_zip(
        zip_path: &Path,
        zip: &mut zip::ZipArchive<File>,
    ) -> Self {
        let mut entries = HashMap::new();
        for index in 0..zip.len() {
            let Ok(entry) = zip.by_index_raw(index) else { continue };
            if !entry.is_file() {
                continue;
            }
            let Ok(full) = entry.name() else { continue };
            let Some(name) = base_name(&full) else { continue };
            entries.insert(
                name.to_lowercase(),
                Entry { index, size: entry.size(), name },
            );
        }
        MediaStore {
            inner: Some(Arc::new(Inner { zip_path: zip_path.to_path_buf(), entries })),
        }
    }

    /// Stable identifier of this export (hash of the zip path); 0 when empty.
    pub fn id(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |i| fnv1a(i.zip_path.to_string_lossy().as_bytes()))
    }

    fn entry(&self, file: &str) -> Option<(&Inner, &Entry)> {
        let inner = self.inner.as_deref()?;
        let entry = inner.entries.get(&file.to_lowercase())?;
        Some((inner, entry))
    }

    /// Size in bytes if the file is part of the export.
    pub fn size(&self, file: &str) -> Option<u64> {
        self.entry(file).map(|(_, e)| e.size)
    }

    /// Reads a (reasonably small) file into memory.
    pub fn read(&self, file: &str) -> Result<Vec<u8>, String> {
        let (inner, entry) = self.entry(file).ok_or("not in export")?;
        if entry.size > MAX_INLINE_BYTES {
            return Err("file too large to preview".into());
        }
        let mut zip = open(&inner.zip_path)?;
        let f = zip.by_index(entry.index).map_err(|e| e.to_string())?;
        let mut buf = Vec::with_capacity(entry.size as usize);
        f.take(MAX_INLINE_BYTES).read_to_end(&mut buf).map_err(|e| e.to_string())?;
        Ok(buf)
    }

    /// Writes the file to a temp directory and returns its path.
    pub fn extract(&self, file: &str) -> Result<PathBuf, String> {
        let (inner, entry) = self.entry(file).ok_or("not in export")?;

        let mut dir = temp_root().join(std::process::id().to_string());
        dir.push(format!("{:016x}", fnv1a(inner.zip_path.to_string_lossy().as_bytes())));
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

        let target = dir.join(&entry.name);
        if fs::metadata(&target).map(|m| m.len()).ok() != Some(entry.size) {
            let mut zip = open(&inner.zip_path)?;
            let mut src = zip.by_index(entry.index).map_err(|e| e.to_string())?;
            let mut dst = File::create(&target).map_err(|e| e.to_string())?;
            io::copy(&mut src, &mut dst).map_err(|e| e.to_string())?;
        }
        Ok(target)
    }

    /// Copies the file into `dir` under its own name (never overwriting: a
    /// taken name becomes "name (1).ext") and returns where it ended up.
    /// Streams from the zip, so large videos are fine.
    pub fn save_into(&self, file: &str, dir: &Path) -> Result<PathBuf, String> {
        let (inner, entry) = self.entry(file).ok_or("not in export")?;
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;

        let path = Path::new(&entry.name);
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("attachment");
        let ext = path.extension().and_then(|s| s.to_str());

        let mut zip = open(&inner.zip_path)?;
        let mut src = zip.by_index(entry.index).map_err(|e| e.to_string())?;

        for n in 0u32.. {
            let name = match (n, ext) {
                (0, _) => entry.name.clone(),
                (n, Some(ext)) => format!("{stem} ({n}).{ext}"),
                (n, None) => format!("{stem} ({n})"),
            };
            let target = dir.join(name);
            match fs::OpenOptions::new().write(true).create_new(true).open(&target) {
                Ok(mut dst) => {
                    if let Err(e) = io::copy(&mut src, &mut dst) {
                        drop(dst);
                        let _ = fs::remove_file(&target);
                        return Err(e.to_string());
                    }
                    return Ok(target);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        unreachable!()
    }

    /// Saves the file to the user's Downloads folder (home folder if the
    /// system has none).
    pub fn save_to_downloads(&self, file: &str) -> Result<PathBuf, String> {
        let dir = dirs::download_dir()
            .or_else(dirs::home_dir)
            .ok_or("no Downloads folder found")?;
        self.save_into(file, &dir)
    }
}

/// Everything the app writes to disk on its own (files extracted to open
/// them) lives below this folder, in one sub-folder per running instance.
fn temp_root() -> PathBuf {
    std::env::temp_dir().join("wev")
}

/// Deletes the files this run extracted. Call when the app quits.
pub fn cleanup_temp() {
    let _ = fs::remove_dir_all(temp_root().join(std::process::id().to_string()));
    // Remove the shared folder too when no other instance is using it.
    let _ = fs::remove_dir(temp_root());
}

/// Deletes leftovers of earlier runs that were killed before they could
/// clean up (anything untouched for a day). Call once at startup.
pub fn cleanup_stale_temp() {
    let Ok(entries) = fs::read_dir(temp_root()) else { return };
    let day = std::time::Duration::from_secs(24 * 60 * 60);
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > day);
        if old {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    let _ = fs::remove_dir(temp_root());
}

fn open(path: &Path) -> Result<zip::ZipArchive<File>, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    zip::ZipArchive::new(file).map_err(|e| e.to_string())
}

/// Last path component, rejecting anything that could escape a directory.
fn base_name(full: &str) -> Option<String> {
    let name = full.rsplit(['/', '\\']).next()?;
    (!name.is_empty() && name != "." && name != "..").then(|| name.to_string())
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3))
}

// ------------------------------------------------------------ opening ----

/// Whether "open" launches the file or only reveals it in the file manager.
pub fn reveals_only(file: &str) -> bool {
    is_executable_like(file)
}

/// Extracts the attachment (on a worker thread) and opens it in the default
/// app, or reveals it in the file manager for executable-like files.
pub fn open_attachment(store: MediaStore, file: String) {
    std::thread::spawn(move || {
        let path = match store.extract(&file) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("wev: cannot extract {file}: {e}");
                return;
            }
        };
        let result = if is_executable_like(&file) { reveal(&path) } else { launch(&path) };
        if let Err(e) = result {
            eprintln!("wev: cannot open {}: {e}", path.display());
        }
    });
}

#[cfg(target_os = "macos")]
fn launch(path: &Path) -> io::Result<()> {
    Command::new("open").arg(path).status().map(|_| ())
}
#[cfg(target_os = "macos")]
fn reveal(path: &Path) -> io::Result<()> {
    Command::new("open").arg("-R").arg(path).status().map(|_| ())
}

#[cfg(target_os = "windows")]
fn launch(path: &Path) -> io::Result<()> {
    Command::new("cmd").args(["/C", "start", ""]).arg(path).status().map(|_| ())
}
#[cfg(target_os = "windows")]
fn reveal(path: &Path) -> io::Result<()> {
    Command::new("explorer").arg(format!("/select,{}", path.display())).status().map(|_| ())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn launch(path: &Path) -> io::Result<()> {
    Command::new("xdg-open").arg(path).status().map(|_| ())
}
#[cfg(all(unix, not(target_os = "macos")))]
fn reveal(path: &Path) -> io::Result<()> {
    Command::new("xdg-open").arg(path.parent().unwrap_or(path)).status().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        assert_eq!(kind_of("00000026-PHOTO-2026-04-12-22-49-31.jpg"), MediaKind::Image);
        assert_eq!(kind_of("00000020-AUDIO-2026-04-12-14-43-07.opus"), MediaKind::Audio);
        assert_eq!(kind_of("00000003-Hamza Muric Diplomski.pdf"), MediaKind::Pdf);
        assert_eq!(kind_of("00000001-VIDEO-2026.mp4"), MediaKind::Video);
        assert_eq!(kind_of("00000002-STICKER-2026.webp"), MediaKind::Sticker);
        assert_eq!(kind_of("00000004-contact.vcf"), MediaKind::Contact);
        assert_eq!(kind_of("00000005-notes.docx"), MediaKind::Other);
        assert!(image_format("a.HEIC").is_none());
        assert!(image_format("a.JPG").is_some());
    }

    #[test]
    fn names_and_sizes() {
        assert_eq!(base_name("a/b/c.jpg").as_deref(), Some("c.jpg"));
        assert_eq!(base_name("../x").as_deref(), Some("x"));
        assert_eq!(base_name("dir/"), None);
        assert_eq!(base_name(".."), None);
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(334777), "326.9 KB");
        assert!(is_executable_like("x.COMMAND"));
        assert!(!is_executable_like("x.pdf"));
    }
}
