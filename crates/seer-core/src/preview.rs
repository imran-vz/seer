//! How a file is shown when it is previewed, and its text when it is read
//! as text.
//!
//! The extension decides first. A file with no extension, or one nobody
//! listed ("LICENSE", "Makefile", ".zshrc"), is sniffed: if its first
//! bytes read as text it is shown as text, otherwise as a document.

use crate::fs::Kind;
use std::io::Read as _;
use std::path::Path;

/// What a preview draws for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Folder,
    Image,
    Pdf,
    Video,
    Audio,
    /// Text that can also be shown rendered.
    Markdown,
    /// Plain text or code.
    Text,
    /// Anything else: its icon and what is known about it.
    Document,
}

/// How `path` is previewed. Reads the start of the file only when the
/// extension doesn't say, so call it off the main thread.
pub fn look(path: &Path, is_dir: bool) -> Look {
    if is_dir {
        return Look::Folder;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match Kind::from_extension(&ext) {
        Kind::Video => return Look::Video,
        Kind::Audio => return Look::Audio,
        Kind::Image => return Look::Image,
        Kind::Subtitle if ext != "sup" && ext != "idx" => return Look::Text,
        _ => {}
    }
    match ext.as_str() {
        "pdf" | "ai" => Look::Pdf,
        "md" | "markdown" | "mdown" | "mkd" | "mdx" => Look::Markdown,
        "ico" | "icns" | "psd" | "exr" | "hdr" | "tga" | "jp2" => Look::Image,
        _ if CODE.contains(&ext.as_str()) => Look::Text,
        _ if sniff_text(path) => Look::Text,
        _ => Look::Document,
    }
}

/// Extensions of source and config files, read as text without sniffing.
#[rustfmt::skip]
const CODE: &[&str] = &[
    "txt", "text", "log", "nfo", "csv", "tsv", "rs", "py", "pyi", "js", "mjs", "cjs", "jsx", "ts",
    "tsx", "json", "jsonc", "json5", "toml", "yaml", "yml", "ini", "cfg", "conf", "env", "c", "h",
    "cc", "cpp", "cxx", "hpp", "hh", "m", "mm", "swift", "go", "java", "kt", "kts", "scala", "rb",
    "php", "pl", "lua", "zig", "sh", "bash", "zsh", "fish", "ps1", "bat", "cmd", "html", "htm",
    "xml", "plist", "css", "scss", "sass", "less", "sql", "graphql", "proto", "vue", "svelte",
    "astro", "dart", "ex", "exs", "erl", "hs", "ml", "clj", "r", "jl", "nim", "tf", "hcl", "nix",
    "cmake", "mk", "diff", "patch", "tex", "rst", "adoc", "org", "lock", "gradle", "properties",
    "editorconfig", "gitignore", "dockerignore",
];

/// True when the first bytes of `path` decode as text.
fn sniff_text(path: &Path) -> bool {
    let mut head = Vec::with_capacity(SNIFF);
    let read = std::fs::File::open(path)
        .and_then(|file| file.take(SNIFF as u64).read_to_end(&mut head))
        .is_ok();
    read && !head.is_empty() && decode(&head, true).is_some()
}

/// Bytes read to decide whether an unlisted file is text.
const SNIFF: usize = 4096;

/// A text file as it will be shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    pub body: String,
    /// Only the first `limit` bytes were read.
    pub truncated: bool,
}

/// Reads up to `limit` bytes of `path` as text. `None` when it is binary.
/// UTF-8 (with or without a byte-order mark) and UTF-16 with a mark are
/// read as such; anything else without NUL bytes is taken as Latin-1,
/// which is what old subtitle and NFO files usually are.
pub fn read_text(path: &Path, limit: usize) -> std::io::Result<Option<Text>> {
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut bytes = Vec::with_capacity(limit.min(size as usize));
    file.take(limit as u64).read_to_end(&mut bytes)?;
    let truncated = size > bytes.len() as u64;
    Ok(decode(&bytes, truncated).map(|body| Text { body, truncated }))
}

/// Decodes text, or `None` for binary data. `cut` says the bytes may end
/// part-way through a character.
fn decode(bytes: &[u8], cut: bool) -> Option<String> {
    if let Some(rest) = bytes.strip_prefix(b"\xEF\xBB\xBF") {
        return Some(String::from_utf8_lossy(rest).into_owned());
    }
    for (mark, little) in [(b"\xFF\xFE", true), (b"\xFE\xFF", false)] {
        if let Some(rest) = bytes.strip_prefix(mark) {
            let units = rest.as_chunks::<2>().0.iter().map(|pair| match little {
                true => u16::from_le_bytes(*pair),
                false => u16::from_be_bytes(*pair),
            });
            return Some(
                char::decode_utf16(units)
                    .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect(),
            );
        }
    }
    if bytes.contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text.to_owned()),
        // A character cut off by the read limit is not a reason to doubt
        // the rest.
        Err(e) if cut && e.error_len().is_none() => {
            Some(String::from_utf8_lossy(&bytes[..e.valid_up_to()]).into_owned())
        }
        Err(_) => {
            // Control characters other than whitespace mean binary.
            let control = bytes
                .iter()
                .filter(|b| **b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t' | 0x0C))
                .count();
            (control * 100 < bytes.len()).then(|| bytes.iter().map(|b| *b as char).collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn extensions_decide_first() {
        let dir = tempfile::tempdir().unwrap();
        let look_of = |name: &str| look(&dir.path().join(name), false);
        assert_eq!(look_of("film.MKV"), Look::Video);
        assert_eq!(look_of("song.flac"), Look::Audio);
        assert_eq!(look_of("photo.heic"), Look::Image);
        assert_eq!(look_of("scan.pdf"), Look::Pdf);
        assert_eq!(look_of("README.md"), Look::Markdown);
        assert_eq!(look_of("main.rs"), Look::Text);
        assert_eq!(look_of("film.srt"), Look::Text);
        // Image-based subtitles are not text.
        assert_eq!(look_of("film.sup"), Look::Document);
        assert_eq!(look(dir.path(), true), Look::Folder);
    }

    #[test]
    fn files_without_a_known_extension_are_sniffed() {
        let dir = tempfile::tempdir().unwrap();
        let license = write(dir.path(), "LICENSE", b"MIT License\n\nCopyright...");
        let blob = write(dir.path(), "blob", &[0x7F, b'E', b'L', b'F', 0, 0, 1, 2]);
        let empty = write(dir.path(), "empty", b"");
        assert_eq!(look(&license, false), Look::Text);
        assert_eq!(look(&blob, false), Look::Document);
        assert_eq!(look(&empty, false), Look::Document);
    }

    #[test]
    fn text_is_decoded_whatever_its_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let read = |name: &str, bytes: &[u8]| {
            read_text(&write(dir.path(), name, bytes), 1 << 20)
                .unwrap()
                .map(|t| t.body)
        };
        assert_eq!(read("a.txt", "héllo".as_bytes()).unwrap(), "héllo");
        assert_eq!(read("bom.txt", b"\xEF\xBB\xBFhi").unwrap(), "hi");
        assert_eq!(read("utf16.txt", b"\xFF\xFEh\0i\0").unwrap(), "hi");
        // Latin-1, as in an old subtitle file.
        assert_eq!(read("old.srt", b"caf\xE9").unwrap(), "café");
        assert_eq!(read("bin.dat", b"\x00\x01\x02"), None);
    }

    #[test]
    fn a_long_file_is_cut_at_the_limit_without_breaking_a_character() {
        let dir = tempfile::tempdir().unwrap();
        // "é" is two bytes; a limit of 4 cuts the second one in half.
        let path = write(dir.path(), "long.txt", "aéé".as_bytes());
        let text = read_text(&path, 4).unwrap().unwrap();
        assert_eq!(text.body, "aé");
        assert!(text.truncated);
        let whole = read_text(&path, 100).unwrap().unwrap();
        assert!(!whole.truncated);
    }
}
