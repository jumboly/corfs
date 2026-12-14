//! How the UI should preview a file. Decided here, from the name and the first bytes,
//! so the UI never has to guess from content it then renders.

use serde::Serialize;

/// Bytes the text preview shows, and the bytes the text check looks at.
pub const TEXT_PREVIEW_BYTES: usize = 64 << 10;

/// The encoding a text preview starts with. The UI decodes (with `TextDecoder`) and
/// lets the user switch, also to EUC-JP, which is never chosen automatically
/// (docs/viewer-plan.md §3, 使い勝手 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum TextEncoding {
    #[serde(rename = "utf-8")]
    Utf8,
    #[serde(rename = "shift_jis")]
    ShiftJis,
}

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

fn text_extension(name: &str) -> bool {
    image_type(name).is_none()
        && extension(name).is_some_and(|e| TEXT_EXTENSIONS.contains(&e.as_str()))
}

/// Whether [`classify`] looks at the bytes of `name` at all. When it does not, the head
/// need not be read (for a remote archive that saves a request per selected file).
pub fn needs_head(name: &str) -> bool {
    text_extension(name)
}

/// How to preview `name` given its first bytes, and for text the encoding to start with.
pub fn classify(name: &str, head: &[u8]) -> (Preview, Option<TextEncoding>) {
    if image_type(name).is_some() {
        return (Preview::Image, None);
    }
    match text_extension(name).then(|| text_encoding(head)).flatten() {
        Some(enc) => (Preview::Text, Some(enc)),
        None => (Preview::Binary, None),
    }
}

/// Whether `head` (a prefix of a file, so it may end inside a character, which is not
/// held against it) looks like text, and in which encoding:
///
/// 1. No control byte other than whitespace (`09-0D`) and ESC (`1B`) anywhere, else
///    binary. Real text in any of the encodings has none of `00-08`, `0E-1A`, `1C-1F`,
///    while almost any binary header does (a DBF starts with its version byte `03`).
/// 2. Valid UTF-8 (a BOM is just a valid character) → UTF-8.
/// 3. Otherwise read as Shift_JIS (Windows-31J, what WHATWG `shift_jis` decodes):
///    single bytes `00-7F`, half-width katakana `A1-DF`, and pairs of a lead byte
///    `81-9F`/`E0-FC` with a trail byte `40-7E`/`80-FC`. Bytes that are none of these,
///    and pairs led by a byte of a row with no characters (`85`, `86`, `EB`, `EC`,
///    `EF`) or of the user-defined rows (`F0-F9`), count as replacement characters.
///    At most 1 in 20 characters may be one → Shift_JIS; more → binary.
///
/// The allowance in 3 is loose on purpose: EUC-JP text read as Shift_JIS shows a few
/// per cent of replacements, and it must stay text so that the user can switch it to
/// EUC-JP by hand. The control-byte rule is what keeps binary data out.
pub fn text_encoding(head: &[u8]) -> Option<TextEncoding> {
    let head = &head[..head.len().min(TEXT_PREVIEW_BYTES)];
    if head.iter().any(|&b| is_binary_control(b)) {
        return None;
    }
    let utf8 = match std::str::from_utf8(head) {
        Ok(_) => true,
        // `error_len() == None`: the input ended in the middle of a character.
        Err(e) => e.error_len().is_none(),
    };
    if utf8 {
        return Some(TextEncoding::Utf8);
    }
    let (chars, bad) = shift_jis_stats(head);
    (bad.saturating_mul(20) <= chars).then_some(TextEncoding::ShiftJis)
}

fn is_binary_control(b: u8) -> bool {
    matches!(b, 0x00..=0x08 | 0x0E..=0x1A | 0x1C..=0x1F)
}

/// `(characters, replacements)` when `bytes` is read as Shift_JIS.
fn shift_jis_stats(bytes: &[u8]) -> (usize, usize) {
    let (mut chars, mut bad, mut i) = (0usize, 0usize, 0usize);
    while let Some(&b) = bytes.get(i) {
        chars += 1;
        match b {
            0x00..=0x7F | 0xA1..=0xDF => i += 1,
            0x81..=0x9F | 0xE0..=0xFC => match bytes.get(i + 1) {
                // A lead byte at the very end: the prefix cut a character.
                None => {
                    chars -= 1;
                    i += 1;
                }
                Some(0x40..=0x7E | 0x80..=0xFC) => {
                    if matches!(b, 0x85 | 0x86 | 0xEB | 0xEC | 0xEF | 0xF0..=0xF9) {
                        bad += 1;
                    }
                    i += 2;
                }
                // An invalid trail. As in the WHATWG decoder, an ASCII trail byte is
                // read again on its own.
                Some(&t) => {
                    bad += 1;
                    i += if t < 0x80 { 1 } else { 2 };
                }
            },
            // 80, A0, FD-FF.
            _ => {
                bad += 1;
                i += 1;
            }
        }
    }
    (chars, bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(name: &str, head: &[u8]) -> Preview {
        classify(name, head).0
    }

    const UTF8: Option<TextEncoding> = Some(TextEncoding::Utf8);
    const SJIS: Option<TextEncoding> = Some(TextEncoding::ShiftJis);

    #[test]
    fn classification() {
        assert_eq!(kind("a/b.PNG", b"\x89PNG"), Preview::Image);
        assert_eq!(kind("x.jpeg", b""), Preview::Image);
        assert_eq!(
            classify("x.txt", "日本語".as_bytes()),
            (Preview::Text, UTF8)
        );
        assert_eq!(kind("x.txt", b""), Preview::Text);
        assert_eq!(kind("x.txt", b"a\0b"), Preview::Binary);
        assert_eq!(kind("x.txt", b"\xff\xfe"), Preview::Binary);
        assert_eq!(
            kind("x.bin", b"plain"),
            Preview::Binary,
            "text needs the extension too"
        );
        assert_eq!(kind("README", b"plain"), Preview::Binary);
        assert_eq!(
            kind(".txt", b"plain"),
            Preview::Binary,
            "a dotfile has no extension"
        );
        // Documents that could execute are text, never images.
        for n in ["a.svg", "a.html", "a.js", "a.css", "a.xhtml"] {
            assert_eq!(kind(n, b"<x/>"), Preview::Text, "{n}");
        }
    }

    // "東京都の地図データ（ダミー）\r\n緯度 35.68, ｶﾀｶﾅ\r\n" encoded by hand from the
    // JIS X 0208 tables (bytes checked against Python's `cp932` and `euc_jp` codecs),
    // so that the test needs no encoding library. Includes half-width katakana.
    const SJIS_TEXT: &[u8] = b"\x93\x8c\x8b\x9e\x93\x73\x82\xcc\x92\x6e\x90\x7d\x83\x66\x81\x5b\
        \x83\x5e\x81\x69\x83\x5f\x83\x7e\x81\x5b\x81\x6a\r\n\x88\xdc\x93\x78 35.68, \
        \xb6\xc0\xb6\xc5\r\n";
    const EUC_TEXT: &[u8] = b"\xc5\xec\xb5\xfe\xc5\xd4\xa4\xce\xc3\xcf\xbf\xde\xa5\xc7\xa1\xbc\
        \xa5\xbf\xa1\xca\xa5\xc0\xa5\xdf\xa1\xbc\xa1\xcb\r\n\xb0\xde\xc5\xd9 35.68, \
        \x8e\xb6\x8e\xc0\x8e\xb6\x8e\xc5\r\n";

    #[test]
    fn a_prefix_cut_inside_a_character_is_still_text() {
        let s = "あ".repeat(TEXT_PREVIEW_BYTES); // 3 bytes each
        let head = &s.as_bytes()[..TEXT_PREVIEW_BYTES]; // ends mid-character
        assert!(std::str::from_utf8(head).is_err());
        assert_eq!(classify("j.txt", head), (Preview::Text, UTF8));
        // Shift_JIS cut after a lead byte.
        let mut sj = SJIS_TEXT.repeat(100);
        sj.push(0x93);
        assert_eq!(text_encoding(&sj), SJIS);
        assert_eq!(shift_jis_stats(&sj).1, 0);
    }

    #[test]
    fn shift_jis_text_is_text() {
        assert_eq!(SJIS_TEXT.len(), 48);
        assert_eq!(shift_jis_stats(SJIS_TEXT), (32, 0));
        assert_eq!(classify("a.csv", SJIS_TEXT), (Preview::Text, SJIS));
        // Half-width katakana alone (single bytes A1-DF).
        assert_eq!(text_encoding(b"\xb6\xc0\xb6\xc5 \xc3\xde\xb0\xc0"), SJIS);
        let long = SJIS_TEXT.repeat(2000);
        assert_eq!(
            text_encoding(&long),
            SJIS,
            "only the first 64 KiB is looked at"
        );
    }

    #[test]
    fn euc_jp_is_text_but_starts_as_shift_jis() {
        let (chars, bad) = shift_jis_stats(EUC_TEXT);
        assert!(bad > 0 && bad * 20 <= chars, "{bad}/{chars}");
        assert_eq!(text_encoding(EUC_TEXT), SJIS);
    }

    #[test]
    fn binary_stays_binary() {
        // A dBASE III header: version 03, date, record count, header and record length,
        // then a field descriptor and Japanese record data.
        let mut dbf = vec![
            0x03, 0x7c, 0x0c, 0x0c, 0x10, 0x27, 0, 0, 0x61, 0x00, 0x1f, 0x00,
        ];
        dbf.extend_from_slice(&[0; 20]);
        dbf.extend_from_slice(b"NAME\0\0\0\0\0\0\0C\0\0\0\0\x50\0");
        dbf.extend_from_slice(&[0x0D, 0x20]);
        dbf.extend_from_slice(SJIS_TEXT);
        assert_eq!(text_encoding(&dbf), None);
        assert_eq!(kind("a.csv", &dbf), Preview::Binary);
        // Shift_JIS text with one stray control byte.
        let mut sj = SJIS_TEXT.to_vec();
        sj.insert(4, 0x01);
        assert_eq!(text_encoding(&sj), None);
        // Pseudo-random bytes.
        let mut x = 0x1234_5678u32;
        let noise: Vec<u8> = (0..4096)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        assert_eq!(text_encoding(&noise), None);
        // High bytes and no controls, but mostly invalid as Shift_JIS.
        let high: Vec<u8> = (0..1000).map(|i| [0xFD, 0xA0, 0x80, 0xFF][i % 4]).collect();
        assert_eq!(text_encoding(&high), None);
        // Valid Shift_JIS structure, but mostly the user-defined rows.
        let pua: Vec<u8> = (0..1000).flat_map(|_| [0xF0, 0x40, b'a']).collect();
        assert_eq!(text_encoding(&pua), None);
        // UTF-16LE text has NULs.
        assert_eq!(text_encoding(b"\xff\xfea\0b\0"), None);
    }

    #[test]
    fn whitespace_esc_and_bom_are_fine() {
        assert_eq!(text_encoding(b"a\tb\r\nc\x0bd\x0c\x1b[31mred"), UTF8);
        assert_eq!(text_encoding(b"\xef\xbb\xbfBOM"), UTF8);
        assert_eq!(text_encoding(b""), UTF8);
    }
}
