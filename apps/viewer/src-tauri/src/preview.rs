//! How the UI should preview a file. Decided here, from the name and the first bytes,
//! so the UI never has to guess from content it then renders.

use serde::Serialize;

/// Bytes the text preview shows, and the bytes the UTF-8 check looks at.
pub const TEXT_PREVIEW_BYTES: usize = 64 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Preview {
    /// Rendered with `<img>`; only formats the protocol serves with an image type.
    Image,
    Text,
    /// Hex dump.
    Binary,
}

/// Lower-cased extension, if any.
pub fn extension(name: &str) -> Option<String> {
    let base = name.rsplit('/').next().unwrap_or(name);
    let (stem, ext) = base.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty()).then(|| ext.to_ascii_lowercase())
}

/// Raster formats WebKit decodes without executing anything. SVG is deliberately
/// absent: it is a document that can carry script and external references.
pub const IMAGE_TYPES: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("bmp", "image/bmp"),
];

/// Extensions shown as text when their content is also UTF-8. Markup and code are
/// here on purpose: they are shown as source, never rendered or run.
const TEXT_EXTENSIONS: &[&str] = &[
    "txt",
    "text",
    "md",
    "markdown",
    "rst",
    "log",
    "csv",
    "tsv",
    "json",
    "geojson",
    "jsonl",
    "ndjson",
    "topojson",
    "xml",
    "gml",
    "kml",
    "svg",
    "html",
    "htm",
    "xhtml",
    "css",
    "js",
    "mjs",
    "cjs",
    "ts",
    "yaml",
    "yml",
    "toml",
    "ini",
    "cfg",
    "conf",
    "prj",
    "cpg",
    "qmd",
    "sld",
    "wkt",
    "sql",
    "sh",
    "py",
    "rs",
    "c",
    "h",
    "cpp",
    "java",
    "go",
    "rb",
    "pl",
    "lua",
    "r",
    "tex",
    "properties",
    "env",
    "gitignore",
];

pub fn image_type(name: &str) -> Option<&'static str> {
    let ext = extension(name)?;
    IMAGE_TYPES.iter().find(|(e, _)| *e == ext).map(|(_, t)| *t)
}

pub fn classify(name: &str, head: &[u8]) -> Preview {
    if image_type(name).is_some() {
        return Preview::Image;
    }
    let text_ext = extension(name).is_some_and(|e| TEXT_EXTENSIONS.contains(&e.as_str()));
    if text_ext && looks_like_utf8_text(head) {
        Preview::Text
    } else {
        Preview::Binary
    }
}

/// UTF-8 without NUL. `head` may end inside a multi-byte character (it is a prefix of
/// the file), which is not held against it.
fn looks_like_utf8_text(head: &[u8]) -> bool {
    let head = &head[..head.len().min(TEXT_PREVIEW_BYTES)];
    let valid = match std::str::from_utf8(head) {
        Ok(_) => head.len(),
        // `error_len() == None`: the input ended in the middle of a character.
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        Err(_) => return false,
    };
    !head[..valid].contains(&0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification() {
        assert_eq!(classify("a/b.PNG", b"\x89PNG"), Preview::Image);
        assert_eq!(classify("x.jpeg", b""), Preview::Image);
        assert_eq!(classify("x.txt", "日本語".as_bytes()), Preview::Text);
        assert_eq!(classify("x.txt", b""), Preview::Text);
        assert_eq!(classify("x.txt", b"a\0b"), Preview::Binary);
        assert_eq!(classify("x.txt", b"\xff\xfe"), Preview::Binary);
        assert_eq!(
            classify("x.bin", b"plain"),
            Preview::Binary,
            "text needs the extension too"
        );
        assert_eq!(classify("README", b"plain"), Preview::Binary);
        assert_eq!(
            classify(".txt", b"plain"),
            Preview::Binary,
            "a dotfile has no extension"
        );
        // Documents that could execute are text, never images.
        for n in ["a.svg", "a.html", "a.js", "a.css", "a.xhtml"] {
            assert_eq!(classify(n, b"<x/>"), Preview::Text, "{n}");
        }
    }

    #[test]
    fn a_prefix_cut_inside_a_character_is_still_text() {
        let s = "あ".repeat(TEXT_PREVIEW_BYTES); // 3 bytes each
        let head = &s.as_bytes()[..TEXT_PREVIEW_BYTES]; // ends mid-character
        assert!(std::str::from_utf8(head).is_err());
        assert_eq!(classify("j.txt", head), Preview::Text);
    }
}
