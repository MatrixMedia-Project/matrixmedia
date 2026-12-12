//! Tier badge image policy.
//!
//! An image is accepted by its magic bytes only. The client's file name and
//! Content-Type are never trusted, and SVG is never accepted (it can carry
//! script). Stored images are named by the SHA-256 of their content, so an
//! object name can be parsed strictly and never carries a path.

use sha2::{Digest, Sha256};

/// Largest accepted badge image: 256 KiB.
pub const MAX_BADGE_IMAGE_BYTES: usize = 262_144;
/// Object-store key prefix for badge images.
pub const BADGE_KEY_PREFIX: &str = "badges/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeImageKind {
    Png,
    Jpeg,
    Webp,
    Gif,
}

impl BadgeImageKind {
    pub fn ext(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Gif => "gif",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Gif => "image/gif",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeImageError {
    Empty,
    TooLarge,
    Unsupported,
}

impl BadgeImageError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Empty => "The badge image is empty.",
            Self::TooLarge => "The badge image is larger than 256 KiB.",
            Self::Unsupported => "The badge image must be a PNG, JPEG, WebP or GIF file.",
        }
    }
}

/// Classify an upload by its leading bytes. Size is checked first.
pub fn classify_badge_image(bytes: &[u8]) -> Result<BadgeImageKind, BadgeImageError> {
    if bytes.is_empty() {
        return Err(BadgeImageError::Empty);
    }
    if bytes.len() > MAX_BADGE_IMAGE_BYTES {
        return Err(BadgeImageError::TooLarge);
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Ok(BadgeImageKind::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Ok(BadgeImageKind::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Ok(BadgeImageKind::Gif)
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        Ok(BadgeImageKind::Webp)
    } else {
        Err(BadgeImageError::Unsupported)
    }
}

/// `{lowercase sha256 hex}.{ext}`
pub fn badge_object_name(bytes: &[u8], kind: BadgeImageKind) -> String {
    format!("{}.{}", hex::encode(Sha256::digest(bytes)), kind.ext())
}

/// Strict inverse of [`badge_object_name`]: 64 lowercase hex digits, a dot,
/// then one of the four extensions. Anything else is `None`.
pub fn parse_badge_object_name(name: &str) -> Option<BadgeImageKind> {
    let (stem, ext) = name.split_once('.')?;
    if stem.len() != 64 || !stem.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    match ext {
        "png" => Some(BadgeImageKind::Png),
        "jpg" => Some(BadgeImageKind::Jpeg),
        "webp" => Some(BadgeImageKind::Webp),
        "gif" => Some(BadgeImageKind::Gif),
        _ => None,
    }
}

/// The public base URL, only when it is `https://`; trailing `/` trimmed.
pub fn https_public_base(public_url: Option<&str>) -> Option<&str> {
    public_url
        .filter(|u| u.starts_with("https://"))
        .map(|u| u.trim_end_matches('/'))
}

pub fn badge_public_url(base: &str, name: &str) -> String {
    format!("{base}/_mm/client/v1/media/badges/{name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(len: usize) -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        v.resize(len.max(8), 0);
        v
    }

    #[test]
    fn recognises_png_jpeg_gif_webp() {
        assert_eq!(classify_badge_image(&png(16)), Ok(BadgeImageKind::Png));
        assert_eq!(
            classify_badge_image(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]),
            Ok(BadgeImageKind::Jpeg)
        );
        assert_eq!(
            classify_badge_image(b"GIF87a\x01\x00"),
            Ok(BadgeImageKind::Gif)
        );
        assert_eq!(
            classify_badge_image(b"GIF89a\x01\x00"),
            Ok(BadgeImageKind::Gif)
        );
        assert_eq!(
            classify_badge_image(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            Ok(BadgeImageKind::Webp)
        );
    }
    #[test]
    fn refuses_svg_xml_html_and_truncated_magic() {
        let cases: [&[u8]; 10] = [
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
            b"<?xml version=\"1.0\"?><svg/>",
            b"\xEF\xBB\xBF<svg/>",
            b"<!DOCTYPE html><html></html>",
            b"RIFF\x24\x00\x00\x00WAVEfmt ",
            b"RIFF",
            b"GIF88a\x01\x00",
            &[0x89, b'P', b'N', b'G'],
            &[0xFF, 0xD8],
            b"BM\x00\x00",
        ];
        for c in cases {
            assert_eq!(
                classify_badge_image(c),
                Err(BadgeImageError::Unsupported),
                "{c:?}"
            );
        }
    }
    #[test]
    fn size_is_checked_first_and_capped_at_256_kib() {
        assert_eq!(MAX_BADGE_IMAGE_BYTES, 256 * 1024);
        assert_eq!(classify_badge_image(&[]), Err(BadgeImageError::Empty));
        assert_eq!(classify_badge_image(&png(262_144)), Ok(BadgeImageKind::Png));
        assert_eq!(
            classify_badge_image(&png(262_145)),
            Err(BadgeImageError::TooLarge)
        );
        assert_eq!(
            classify_badge_image(&vec![b'<'; 262_145]),
            Err(BadgeImageError::TooLarge)
        );
    }
    #[test]
    fn object_name_is_sha256_hex_plus_extension() {
        assert_eq!(
            badge_object_name(b"abc", BadgeImageKind::Png),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad.png"
        );
        assert_eq!(
            badge_object_name(b"abc", BadgeImageKind::Jpeg)
                .rsplit('.')
                .next(),
            Some("jpg")
        );
    }
    #[test]
    fn object_names_parse_strictly() {
        let hex = "a".repeat(64);
        for (ext, kind) in [
            ("png", BadgeImageKind::Png),
            ("jpg", BadgeImageKind::Jpeg),
            ("webp", BadgeImageKind::Webp),
            ("gif", BadgeImageKind::Gif),
        ] {
            assert_eq!(parse_badge_object_name(&format!("{hex}.{ext}")), Some(kind));
        }
        for bad in [
            format!("{}.png", "A".repeat(64)),
            format!("{}.png", "a".repeat(63)),
            format!("{}.png", "a".repeat(65)),
            format!("{hex}.svg"),
            format!("{hex}.jpeg"),
            format!("{hex}.png.png"),
            format!("../{hex}.png"),
            "../secret.png".into(),
            hex.clone(),
            String::new(),
        ] {
            assert_eq!(parse_badge_object_name(&bad), None, "{bad:?}");
        }
    }
    #[test]
    fn public_base_must_be_https() {
        assert_eq!(
            https_public_base(Some("https://mm.example/")),
            Some("https://mm.example")
        );
        assert_eq!(https_public_base(Some("http://mm.example")), None);
        assert_eq!(https_public_base(Some("")), None);
        assert_eq!(https_public_base(None), None);
        assert_eq!(
            badge_public_url("https://mm.example", "ab.png"),
            "https://mm.example/_mm/client/v1/media/badges/ab.png"
        );
    }
}
