//! Loading a WhatsApp export from disk: either the `.zip` WhatsApp produces
//! ("WhatsApp Chat - Name.zip", containing `_chat.txt` + media) or a bare
//! `.txt` file.

use std::{
    fs::File,
    io::Read,
    path::Path,
};

use crate::{
    media::MediaStore,
    parser::{ChatMessage, parse_chat_with},
};

/// Refuse to load chat text larger than this (guards against zip bombs).
const MAX_CHAT_BYTES: u64 = 256 * 1024 * 1024;

pub struct Export {
    /// Chat name taken from "WhatsApp Chat - <title>.zip" (iPhone) or
    /// "WhatsApp Chat with <title>.zip" (Android), if present.
    pub title: Option<String>,
    pub messages: Vec<ChatMessage>,
    /// Attachment files (empty for plain `.txt` exports).
    pub media: MediaStore,
}

pub fn load(path: &Path) -> Result<Export, String> {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let title = ["WhatsApp Chat - ", "WhatsApp Chat with "]
        .iter()
        .find_map(|prefix| stem.strip_prefix(prefix))
        .map(str::to_string);

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    let (bytes, media) = match ext.as_deref() {
        Some("zip") => read_chat_from_zip(path)?,
        Some("txt") => (
            read_limited(
                File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?,
            )?,
            MediaStore::default(),
        ),
        _ => {
            return Err(format!(
                "{} is not a .zip or .txt WhatsApp export",
                path.file_name().and_then(|n| n.to_str()).unwrap_or("This file")
            ));
        }
    };

    let messages = parse_chat_with(&String::from_utf8_lossy(&bytes), &|f| media.size(f).is_some());
    if messages.is_empty() {
        return Err("No WhatsApp messages found in that file".to_string());
    }

    Ok(Export { title, messages, media })
}

fn read_limited(reader: impl Read) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    reader
        .take(MAX_CHAT_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Cannot read chat: {e}"))?;
    if buf.len() as u64 > MAX_CHAT_BYTES {
        return Err("Chat text is unreasonably large".to_string());
    }
    Ok(buf)
}

fn read_chat_from_zip(path: &Path) -> Result<(Vec<u8>, MediaStore), String> {
    let file = File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("Not a valid zip: {e}"))?;

    // Prefer `_chat.txt` (at any depth); otherwise the first top-level .txt.
    let mut chosen: Option<usize> = None;
    for i in 0..zip.len() {
        let Ok(entry) = zip.by_index_raw(i) else { continue };
        if !entry.is_file() {
            continue;
        }
        let Ok(name) = entry.name() else { continue };
        let name = name.to_ascii_lowercase();
        if name == "_chat.txt" || name.ends_with("/_chat.txt") {
            chosen = Some(i);
            break;
        }
        if chosen.is_none() && name.ends_with(".txt") && !name.contains('/') {
            chosen = Some(i);
        }
    }

    let i = chosen.ok_or("No chat text file (_chat.txt) found in that zip")?;
    let media = MediaStore::from_zip(path, &mut zip);
    let entry = zip
        .by_index(i)
        .map_err(|e| format!("Cannot read chat from zip: {e}"))?;
    Ok((read_limited(entry)?, media))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_other_extensions() {
        assert!(load(Path::new("photo.jpg")).is_err());
    }

    /// Saving copies the bytes and never overwrites an earlier save.
    #[test]
    fn saves_attachments_without_overwriting() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let Some(zip) = rd.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|e| e == "zip"))
        else {
            return;
        };
        let ex = load(&zip).unwrap();
        let file = ex
            .messages
            .iter()
            .find_map(|m| match &m.content {
                crate::parser::Content::Attachment { file, .. } => Some(file.clone()),
                _ => None,
            })
            .expect("example has an attachment");

        let out = std::env::temp_dir().join(format!("wev-save-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let first = ex.media.save_into(&file, &out).unwrap();
        let second = ex.media.save_into(&file, &out).unwrap();
        assert_ne!(first, second);
        assert!(second.file_name().unwrap().to_string_lossy().contains(" (1)"));
        assert_eq!(std::fs::read(&first).unwrap(), ex.media.read(&file).unwrap());
        assert_eq!(std::fs::read(&second).unwrap().len() as u64, ex.media.size(&file).unwrap());
        std::fs::remove_dir_all(&out).unwrap();
    }

    /// Runs against the example export when present in the project root.
    #[test]
    fn example_zip() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for p in rd.flatten().map(|e| e.path()) {
            if p.extension().and_then(|e| e.to_str()) != Some("zip") {
                continue;
            }
            let ex = load(&p).expect("zip loads");
            assert!(!ex.messages.is_empty());
            eprintln!("{:?}: {} messages", ex.title, ex.messages.len());
            // Every attachment referenced by the chat must exist in the zip.
            for m in &ex.messages {
                if let crate::parser::Content::Attachment { file, .. } = &m.content {
                    let size = ex.media.size(file).unwrap_or_else(|| panic!("missing {file}"));
                    assert!(ex.media.read(file).unwrap().len() as u64 == size);
                    let p = ex.media.extract(file).unwrap();
                    assert!(p.exists());
                }
            }
        }
    }
}
