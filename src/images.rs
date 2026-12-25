//! Checks images from the user and from MCP servers. An image stays in the conversation, so one that a model provider
//! refuses would make every later request fail.

use crate::llm::types::ContentPart;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine;
use std::path::{Path, PathBuf};

/// What the strictest provider takes: the size as base64, and the pixels on each side.
const MAX_BASE64: usize = 5_000_000;
const MAX_SIDE: u32 = 8000;

/// An image file, ready to send.
pub fn from_file(path: &Path) -> Result<ContentPart, String> {
    let size = path.metadata().map_err(|e| e.to_string())?.len();
    if size > MAX_BASE64 as u64 {
        return Err("it is too large".into());
    }
    from_bytes(&std::fs::read(path).map_err(|e| e.to_string())?)
}

pub fn from_bytes(bytes: &[u8]) -> Result<ContentPart, String> {
    from_base64(&STANDARD.encode(bytes))
}

pub fn from_base64(data: &str) -> Result<ContentPart, String> {
    let (media_type, data_base64) = check(data)?;
    Ok(ContentPart::Image {
        media_type: media_type.into(),
        data_base64,
    })
}

/// The image in the user's clipboard, if there is one.
pub fn from_clipboard() -> Result<ContentPart, String> {
    let output = |program: &str, args: &[&str]| {
        let run = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output();
        run.ok()
            .filter(|o| o.status.success() && !o.stdout.is_empty())
            .map(|o| o.stdout)
    };
    let none = || "there is no image in the clipboard".to_string();
    if cfg!(target_os = "macos") {
        let text = output(
            "/usr/bin/osascript",
            &["-e", "the clipboard as «class PNGf»"],
        );
        let text = String::from_utf8(text.ok_or_else(none)?).map_err(|_| none())?;
        from_bytes(&bytes_in_applescript(&text).ok_or_else(none)?)
    } else if cfg!(windows) {
        let script = "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; \
             $i = [Windows.Forms.Clipboard]::GetImage(); if ($i) { \
             $m = New-Object IO.MemoryStream; $i.Save($m, [Drawing.Imaging.ImageFormat]::Png); \
             [Convert]::ToBase64String($m.ToArray()) }";
        let args = ["-NoProfile", "-STA", "-Command", script];
        let text = output("powershell", &args).ok_or_else(none)?;
        let (media_type, data_base64) = check(&String::from_utf8_lossy(&text))?;
        Ok(ContentPart::Image {
            media_type: media_type.into(),
            data_base64,
        })
    } else {
        let bytes = output("wl-paste", &["--type", "image/png"]).or_else(|| {
            let args = ["-selection", "clipboard", "-t", "image/png", "-o"];
            output("xclip", &args)
        });
        let hint =
            || "there is no image in the clipboard, or neither wl-paste nor xclip is installed";
        from_bytes(&bytes.ok_or_else(|| hint().to_string())?)
    }
}

/// AppleScript prints data as `«data PNGf89504E47…»`.
fn bytes_in_applescript(text: &str) -> Option<Vec<u8>> {
    let hex = text.trim().strip_prefix("«data PNGf")?.strip_suffix('»')?;
    let digits: Option<Vec<u32>> = hex.chars().map(|c| c.to_digit(16)).collect();
    let digits = digits.filter(|d| d.len() % 2 == 0)?;
    Some(digits.chunks(2).map(|d| (d[0] * 16 + d[1]) as u8).collect())
}

/// The image file that a pasted text names. Terminals paste the path of a file dropped on them.
pub fn dropped_file(text: &str) -> Option<PathBuf> {
    let text = text.trim();
    if text.is_empty() || text.contains('\n') {
        return None;
    }
    let quoted = |q: char| text.strip_prefix(q)?.strip_suffix(q);
    let path = match quoted('\'').or_else(|| quoted('"')) {
        Some(inside) => inside.to_string(),
        None if text.starts_with("file://") => crate::paths::from_file_url(text)?.to_str()?.into(),
        // A shell would need these before spaces and the like.
        None if cfg!(unix) => {
            let mut out = String::new();
            let mut chars = text.chars();
            while let Some(c) = chars.next() {
                out.extend(if c == '\\' { chars.next() } else { Some(c) });
            }
            out
        }
        None => text.to_string(),
    };
    let path = PathBuf::from(path);
    let kind = path.extension()?.to_str()?.to_ascii_lowercase();
    let known = ["png", "jpg", "jpeg", "gif", "webp"].contains(&kind.as_str());
    (known && path.is_absolute() && path.is_file()).then_some(path)
}

/// The media type and the base64 text to send, or why it cannot be sent.
pub fn check(data: &str) -> Result<(&'static str, String), String> {
    if data.len() > MAX_BASE64 * 2 {
        return Err("it is too large".into());
    }
    let data: String = data.split_ascii_whitespace().collect();
    let bytes = STANDARD_NO_PAD
        .decode(data.trim_end_matches('='))
        .map_err(|_| "it is not valid base64")?;
    let (kind, (width, height)) = inspect(&bytes).ok_or("it is damaged or of an unknown type")?;
    if width == 0 || height == 0 {
        return Err("it is empty".into());
    }
    if width > MAX_SIDE || height > MAX_SIDE {
        return Err(format!("{width}x{height} pixels are too many"));
    }
    let clean = STANDARD.encode(&bytes);
    if clean.len() > MAX_BASE64 {
        return Err("it is too large".into());
    }
    Ok((kind, clean))
}

/// The type and size of a complete image. What the server calls it may be wrong.
fn inspect(b: &[u8]) -> Option<(&'static str, (u32, u32))> {
    let be16 = |at: usize| {
        Some(u32::from(u16::from_be_bytes(
            b.get(at..at + 2)?.try_into().ok()?,
        )))
    };
    let le16 = |at: usize| {
        Some(u32::from(u16::from_le_bytes(
            b.get(at..at + 2)?.try_into().ok()?,
        )))
    };
    let be32 = |at: usize| Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?));
    let le32 = |at: usize| Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?));

    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        let whole = b.get(12..16)? == b"IHDR" && b.ends_with(b"IEND\xaeB`\x82");
        return whole.then_some(("image/png", (be32(16)?, be32(20)?)));
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return b
            .ends_with(b";")
            .then_some(("image/gif", (le16(6)?, le16(8)?)));
    }
    if b.starts_with(b"RIFF") && b.get(8..12)? == b"WEBP" {
        if b.len() < (le32(4)? as usize).checked_add(8)? {
            return None;
        }
        let size = match b.get(12..16)? {
            b"VP8 " => (le16(26)? & 0x3fff, le16(28)? & 0x3fff),
            b"VP8L" => {
                let bits = le32(21)?;
                ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
            }
            b"VP8X" => ((le32(24)? & 0xff_ffff) + 1, (le32(26)? >> 8) + 1),
            _ => return None,
        };
        return Some(("image/webp", size));
    }
    if b.starts_with(b"\xff\xd8") {
        // Some cameras write more after the end.
        b.windows(2).rposition(|w| w == b"\xff\xd9")?;
        let mut at = 2;
        loop {
            if *b.get(at)? != 0xff {
                return None;
            }
            match *b.get(at + 1)? {
                0xff => at += 1,
                0xc4 | 0xc8 | 0xcc => at += 2 + be16(at + 2)? as usize,
                0xc0..=0xcf => return Some(("image/jpeg", (be16(at + 7)?, be16(at + 5)?))),
                0xd9 | 0xda => return None,
                _ => at += 2 + be16(at + 2)? as usize,
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applescript_data_is_read() {
        assert_eq!(
            bytes_in_applescript("«data PNGf89504E47»\n"),
            Some(b"\x89PNG".to_vec())
        );
        for text in ["", "hello", "«data PNGf895»", "«data PNGfééé»"] {
            assert_eq!(bytes_in_applescript(text), None, "{text}");
        }
    }

    #[test]
    fn only_whole_images_of_a_known_type_and_size_pass() {
        let png = |width: u32, height: u32| {
            let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
            b.extend(width.to_be_bytes());
            b.extend(height.to_be_bytes());
            b.extend(b"\x08\x06\0\0\0....\0\0\0\0IEND\xaeB`\x82");
            b
        };
        let mut jpeg = b"\xff\xd8\xff\xe0\0\x04ab\xff\xc0\0\x0b\x08".to_vec();
        jpeg.extend(b"\0\x20\0\x10\x01\x01\x11\0\xff\xda\0\x02..\xff\xd9");
        let gif = b"GIF89a\x02\0\x03\0;".to_vec();
        let mut webp = b"RIFF\x16\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0".to_vec();
        webp.extend(b"\x0f\0\0\x1f\0\0");

        for (bytes, kind, size) in [
            (png(3, 4), "image/png", (3, 4)),
            (jpeg.clone(), "image/jpeg", (16, 32)),
            (gif, "image/gif", (2, 3)),
            (webp.clone(), "image/webp", (16, 32)),
        ] {
            assert_eq!(inspect(&bytes), Some((kind, size)));
            assert_eq!(check(&STANDARD.encode(&bytes)).unwrap().0, kind);
            // Cut off.
            assert!(check(&STANDARD.encode(&bytes[..bytes.len() - 2])).is_err());
        }
        // Line breaks and missing padding are repaired.
        let data = STANDARD.encode(png(3, 4));
        let loose = format!("{}\n{}", &data[..20], data[20..].trim_end_matches('='));
        assert_eq!(check(&loose).unwrap().1, data);

        for bad in [
            "",
            "not base64!",
            "aGVsbG8=",
            &STANDARD.encode(png(9000, 4)),
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
        assert!(check(&"A".repeat(MAX_BASE64 * 2 + 1)).is_err());
    }
}
