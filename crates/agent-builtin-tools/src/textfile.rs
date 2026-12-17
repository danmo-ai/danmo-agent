use std::io::{self, Write};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Gb18030,
}

impl TextEncoding {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            TextEncoding::Utf8 => "utf-8",
            TextEncoding::Utf8Bom => "utf-8-bom",
            TextEncoding::Utf16Le => "utf-16le",
            TextEncoding::Utf16Be => "utf-16be",
            TextEncoding::Gb18030 => "gb18030",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextFileMeta {
    pub encoding: TextEncoding,
    pub line_ending: String,
}

impl Default for TextFileMeta {
    fn default() -> Self {
        Self {
            encoding: TextEncoding::Utf8,
            line_ending: "\n".into(),
        }
    }
}

const BOM_UTF8: &[u8] = &[0xEF, 0xBB, 0xBF];
const BOM_UTF16_LE: &[u8] = &[0xFF, 0xFE];
const BOM_UTF16_BE: &[u8] = &[0xFE, 0xFF];

pub(crate) fn decode_text_file(data: &[u8]) -> Result<(String, TextFileMeta), String> {
    let mut meta = TextFileMeta::default();
    if data.len() >= 2 {
        if data.starts_with(BOM_UTF16_LE) {
            return decode_utf16(&data[2..], true, meta);
        }
        if data.starts_with(BOM_UTF16_BE) {
            return decode_utf16(&data[2..], false, meta);
        }
    }
    let mut slice = data;
    if slice.starts_with(BOM_UTF8) {
        meta.encoding = TextEncoding::Utf8Bom;
        slice = &slice[BOM_UTF8.len()..];
    }
    if let Ok(text) = std::str::from_utf8(slice) {
        return Ok((normalize_line_endings(text, &mut meta), meta));
    }
    let (decoded, _, had_errors) = encoding_rs::GB18030.decode(slice);
    if had_errors {
        return Err(
            "not a text file: invalid UTF-8 and GB18030 decode failed (binary or unknown encoding)"
                .into(),
        );
    }
    if slice.contains(&0) {
        return Err("not a text file: NUL bytes present (binary)".into());
    }
    meta.encoding = TextEncoding::Gb18030;
    Ok((normalize_line_endings(&decoded, &mut meta), meta))
}

fn decode_utf16(
    data: &[u8],
    little_endian: bool,
    mut meta: TextFileMeta,
) -> Result<(String, TextFileMeta), String> {
    if data.len() % 2 != 0 {
        return Err("not a text file: odd-length UTF-16 data".into());
    }
    let units: Vec<u16> = data
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    meta.encoding = if little_endian {
        TextEncoding::Utf16Le
    } else {
        TextEncoding::Utf16Be
    };
    let decoded: String = char::decode_utf16(units)
        .map(|item| item.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    Ok((normalize_line_endings(&decoded, &mut meta), meta))
}

fn normalize_line_endings(text: &str, meta: &mut TextFileMeta) -> String {
    let crlf = text.matches("\r\n").count();
    let cr = text.matches('\r').count() - crlf;
    let lf = text.matches('\n').count() - crlf;
    if crlf >= lf && crlf >= cr && crlf > 0 {
        meta.line_ending = "\r\n".into();
    } else if cr > lf && cr > crlf {
        meta.line_ending = "\r".into();
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

pub(crate) fn encode_text_file(text: &str, meta: &TextFileMeta) -> Vec<u8> {
    let text = if meta.line_ending != "\n" && !meta.line_ending.is_empty() {
        text.replace('\n', &meta.line_ending)
    } else {
        text.to_string()
    };
    match meta.encoding {
        TextEncoding::Utf8 => text.into_bytes(),
        TextEncoding::Utf8Bom => {
            let mut out = BOM_UTF8.to_vec();
            out.extend_from_slice(text.as_bytes());
            out
        }
        TextEncoding::Utf16Le => encode_utf16(&text, true),
        TextEncoding::Utf16Be => encode_utf16(&text, false),
        TextEncoding::Gb18030 => {
            let (encoded, _, had_errors) = encoding_rs::GB18030.encode(&text);
            if had_errors {
                text.into_bytes()
            } else {
                encoded.into_owned()
            }
        }
    }
}

fn encode_utf16(text: &str, little_endian: bool) -> Vec<u8> {
    let mut out = if little_endian {
        BOM_UTF16_LE.to_vec()
    } else {
        BOM_UTF16_BE.to_vec()
    };
    for unit in text.encode_utf16() {
        if little_endian {
            out.extend_from_slice(&unit.to_le_bytes());
        } else {
            out.extend_from_slice(&unit.to_be_bytes());
        }
    }
    out
}

pub(crate) fn write_encoding_meta(detected: &TextFileMeta) -> TextFileMeta {
    let line_ending = if detected.line_ending.is_empty() {
        "\n".into()
    } else {
        detected.line_ending.clone()
    };
    TextFileMeta {
        encoding: TextEncoding::Utf8,
        line_ending,
    }
}

pub(crate) fn encoding_note(meta: &TextFileMeta) -> String {
    if meta.encoding == TextEncoding::Utf8 && meta.line_ending == "\n" {
        return String::new();
    }
    format!(
        " (encoding: {}, line ending: {})",
        meta.encoding.as_str(),
        meta.line_ending
    )
}

pub(crate) fn conversion_note(before: &TextFileMeta, after: &TextFileMeta) -> String {
    if before.encoding == after.encoding {
        return encoding_note(after);
    }
    let line_ending = if after.line_ending.is_empty() {
        "\n"
    } else {
        after.line_ending.as_str()
    };
    format!(
        " (converted {} \u{2192} utf-8, line ending: {:?})",
        before.encoding.as_str(),
        line_ending
    )
}

pub(crate) fn write_file_preserving(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = std::fs::metadata(path)
            .ok()
            .filter(|meta| !meta.is_dir())
            .map(|meta| meta.permissions().mode() & 0o777)
            .unwrap_or(0o644);
        options.mode(mode);
    }
    let mut file = options.open(path)?;
    file.write_all(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gbk_bytes(text: &str) -> Vec<u8> {
        let (encoded, _, had_errors) = encoding_rs::GB18030.encode(text);
        assert!(!had_errors);
        encoded.into_owned()
    }

    #[test]
    fn decode_and_encode_text_files_match_go() {
        let (text, meta) = decode_text_file(b"hello\nworld\n").unwrap();
        assert_eq!(text, "hello\nworld\n");
        assert_eq!(meta.encoding, TextEncoding::Utf8);
        assert_eq!(meta.line_ending, "\n");

        let original = gbk_bytes("中文内容\r\n第二行\r\n");
        let (text, meta) = decode_text_file(&original).unwrap();
        assert_eq!(text, "中文内容\n第二行\n");
        assert_eq!(meta.encoding, TextEncoding::Gb18030);
        assert_eq!(meta.line_ending, "\r\n");
        assert_eq!(encode_text_file(&text, &meta), original);

        let (text, meta) = decode_text_file(b"a\r\nb\r\n").unwrap();
        assert_eq!(text, "a\nb\n");
        assert_eq!(meta.encoding, TextEncoding::Utf8);
        assert_eq!(meta.line_ending, "\r\n");

        let mut bom = BOM_UTF8.to_vec();
        bom.extend_from_slice(b"a\n");
        let (text, meta) = decode_text_file(&bom).unwrap();
        assert_eq!(text, "a\n");
        assert_eq!(meta.encoding, TextEncoding::Utf8Bom);

        assert!(decode_text_file(&[0x00, 0x01, 0x02, 0xFF, 0xFE]).is_err());

        let mut utf16 = BOM_UTF16_LE.to_vec();
        for unit in "你好\n世界\n".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        let (text, meta) = decode_text_file(&utf16).unwrap();
        assert_eq!(meta.encoding, TextEncoding::Utf16Le);
        assert_eq!(encode_text_file(&text, &meta), utf16);

        let orig = gbk_bytes("第一行\r\n第二行\r\n");
        let (text, meta) = decode_text_file(&orig).unwrap();
        assert_eq!(encode_text_file(&text, &meta), orig);
    }

    #[cfg(unix)]
    #[test]
    fn write_preserves_executable_bits() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script.sh");
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_file_preserving(&path, b"#!/bin/sh\necho hi\n").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn encoding_notes_match_go() {
        assert_eq!(
            encoding_note(&TextFileMeta {
                encoding: TextEncoding::Utf8,
                line_ending: "\n".into()
            }),
            ""
        );
        let note = encoding_note(&TextFileMeta {
            encoding: TextEncoding::Gb18030,
            line_ending: "\r\n".into(),
        });
        assert!(note.contains("gb18030"));
        let before = TextFileMeta {
            encoding: TextEncoding::Gb18030,
            line_ending: "\r\n".into(),
        };
        let after = write_encoding_meta(&before);
        assert!(conversion_note(&before, &after).contains("converted gb18030 \u{2192} utf-8"));
    }
}
