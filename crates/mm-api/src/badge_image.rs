//! Tier badge image policy.
//!
//! An image is accepted by its magic bytes only. The client's file name and
//! Content-Type are never trusted, and SVG is never accepted (it can carry
//! script). Its header must also declare a size of at most 512x512 pixels:
//! every chat viewer decodes the badge, so a small file must not be able to
//! declare a huge bitmap. Stored images are named by the SHA-256 of their
//! content, so an object name can be parsed strictly and never carries a path.

use sha2::{Digest, Sha256};

/// Largest accepted badge image: 256 KiB.
pub const MAX_BADGE_IMAGE_BYTES: usize = 262_144;
/// Largest accepted badge width and height, in pixels.
pub const MAX_BADGE_IMAGE_SIDE: u32 = 512;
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
    /// Wider or taller than [`MAX_BADGE_IMAGE_SIDE`].
    DimensionsTooLarge,
}

impl BadgeImageError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Empty => "The badge image is empty.",
            Self::TooLarge => "The badge image is larger than 256 KiB.",
            Self::Unsupported => "The badge image must be a PNG, JPEG, WebP or GIF file.",
            Self::DimensionsTooLarge => "Badge images can be at most 512\u{d7}512 pixels.",
        }
    }
}

/// Classify an upload by its leading bytes. Size is checked first, then the
/// magic bytes, then the pixel size the header declares. A header that does not
/// say how big the image is (or says 0) is refused as unsupported.
pub fn classify_badge_image(bytes: &[u8]) -> Result<BadgeImageKind, BadgeImageError> {
    if bytes.is_empty() {
        return Err(BadgeImageError::Empty);
    }
    if bytes.len() > MAX_BADGE_IMAGE_BYTES {
        return Err(BadgeImageError::TooLarge);
    }
    let kind = if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        BadgeImageKind::Png
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        BadgeImageKind::Jpeg
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        BadgeImageKind::Gif
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        BadgeImageKind::Webp
    } else {
        return Err(BadgeImageError::Unsupported);
    };
    let (w, h) = declared_size(bytes, kind)
        .filter(|&(w, h)| w > 0 && h > 0)
        .ok_or(BadgeImageError::Unsupported)?;
    if w > MAX_BADGE_IMAGE_SIDE || h > MAX_BADGE_IMAGE_SIDE {
        return Err(BadgeImageError::DimensionsTooLarge);
    }
    Ok(kind)
}

/// The `(width, height)` an image's header declares, read without decoding it.
/// `None` when the header is cut short or malformed.
fn declared_size(b: &[u8], kind: BadgeImageKind) -> Option<(u32, u32)> {
    match kind {
        // IHDR must be the first chunk: length 13, then big-endian width and height.
        BadgeImageKind::Png => {
            if b.get(8..16)? != b"\0\0\0\x0DIHDR" {
                return None;
            }
            Some((be32(b, 16)?, be32(b, 20)?))
        }
        BadgeImageKind::Gif => gif_size(b),
        BadgeImageKind::Webp => webp_size(b),
        BadgeImageKind::Jpeg => jpeg_size(b),
    }
}

/// The logical screen size, once every frame has been found to lie inside it: some
/// decoders grow the canvas to fit a frame, or size their buffer by the frame.
/// Walks every block to the trailer; each step moves forward, so the walk is linear.
fn gif_size(b: &[u8]) -> Option<(u32, u32)> {
    let (w, h) = (le16(b, 6)?, le16(b, 8)?);
    // The logical screen descriptor (7 bytes after the 6-byte header), then the global
    // colour table if its flag is set.
    let mut i = 13 + colour_table_len(*b.get(10)?);
    loop {
        match *b.get(i)? {
            // Extension: a label byte, then data sub-blocks. Only the canonical layout is
            // accepted. Decoders differ in how they read a block that strays from it (some
            // size a block by its expected layout rather than its length byte, some read on
            // past an empty sub-block), so a non-canonical block could lead a decoder to a
            // frame this walk never sees. Hence only graphic control, comment and application
            // extensions are read; plain text (which no badge needs) and every other label are
            // refused, and so is any extension whose first sub-block is empty.
            0x21 => {
                let label = *b.get(i + 1)?;
                if *b.get(i + 2)? == 0 {
                    return None;
                }
                i = match label {
                    // Graphic control: exactly one 4-byte block, then the terminator.
                    0xF9 => {
                        if *b.get(i + 2)? != 4 || *b.get(i + 7)? != 0 {
                            return None;
                        }
                        i + 8
                    }
                    // Application extensions: the first block is the 11-byte identifier.
                    0xFF if *b.get(i + 2)? != 0x0B => return None,
                    // Looping application extensions: exactly the loop-count sub-block
                    // `03 01 lo hi`, then the terminator.
                    0xFF if b
                        .get(i + 2..i + 14)
                        .is_some_and(|id| id == b"\x0BNETSCAPE2.0" || id == b"\x0BANIMEXTS1.0") =>
                    {
                        if !matches!(b.get(i + 14..i + 19)?, [3, 1, _, _, 0]) {
                            return None;
                        }
                        i + 19
                    }
                    // Comments and other application ids (XMP's magic trailer walks as 1- and
                    // 2-byte sub-blocks): the plain sub-block walk.
                    0xFE | 0xFF => skip_sub_blocks(b, i + 2)?,
                    // Plain text and unknown labels.
                    _ => return None,
                }
            }
            // Image descriptor: left, top, width, height, flags.
            0x2C => {
                let (left, top) = (le16(b, i + 1)?, le16(b, i + 3)?);
                let (fw, fh) = (le16(b, i + 5)?, le16(b, i + 7)?);
                if fw == 0 || fh == 0 || left + fw > w || top + fh > h {
                    return None;
                }
                i += 10 + colour_table_len(*b.get(i + 9)?);
                // The LZW minimum code size, then the image data sub-blocks.
                b.get(i)?;
                i = skip_sub_blocks(b, i + 1)?;
            }
            0x3B => return Some((w, h)),
            _ => return None,
        }
    }
}

/// Bytes in the colour table a GIF flags byte announces: 3 x 2^(N+1) when bit 7 is set.
fn colour_table_len(flags: u8) -> usize {
    if flags & 0x80 == 0 {
        0
    } else {
        3 << ((flags & 0x07) + 1)
    }
}

/// The offset just past the zero-length block that ends the sub-blocks starting at `i`.
fn skip_sub_blocks(b: &[u8], mut i: usize) -> Option<usize> {
    loop {
        let len = usize::from(*b.get(i)?);
        i += 1 + len;
        if len == 0 {
            return Some(i);
        }
    }
}

/// The first chunk after `RIFF....WEBP` says which bitstream follows.
fn webp_size(b: &[u8]) -> Option<(u32, u32)> {
    match b.get(12..16)? {
        // Lossy: a 3-byte frame tag, the start code, then 14-bit width and height.
        b"VP8 " => {
            if b.get(23..26)? != [0x9D, 0x01, 0x2A] {
                return None;
            }
            Some((le16(b, 26)? & 0x3FFF, le16(b, 28)? & 0x3FFF))
        }
        // Lossless: the signature byte, then width - 1 and height - 1 in 14 bits each.
        b"VP8L" => {
            if *b.get(20)? != 0x2F {
                return None;
            }
            let bits = u32::from_le_bytes(b.get(21..25)?.try_into().ok()?);
            Some(((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1))
        }
        // Extended: flags, then the canvas width - 1 and height - 1 in 24 bits each.
        b"VP8X" => Some((le24(b, 24)? + 1, le24(b, 27)? + 1)),
        _ => None,
    }
}

/// Walks the segments after SOI to the first start-of-frame header.
fn jpeg_size(b: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    loop {
        if *b.get(i)? != 0xFF {
            return None;
        }
        // Any number of 0xFF fill bytes may precede a marker.
        while *b.get(i + 1)? == 0xFF {
            i += 1;
        }
        let marker = *b.get(i + 1)?;
        i += 2;
        match marker {
            // Standalone markers have no length.
            0x01 | 0xD0..=0xD7 => {}
            // Start of frame (not DHT, JPG or DAC): length, precision, height, width.
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                return Some((be16(b, i + 5)?, be16(b, i + 3)?));
            }
            // Image data, the end of the image, or no marker at all before a frame header.
            0x00 | 0xD8 | 0xD9 | 0xDA => return None,
            _ => {
                let len = be16(b, i)? as usize;
                if len < 2 {
                    return None;
                }
                i += len;
            }
        }
    }
}

fn be16(b: &[u8], at: usize) -> Option<u32> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?).into())
}

fn le16(b: &[u8], at: usize) -> Option<u32> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?).into())
}

fn le24(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at + 3)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], 0]))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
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

/// The path of a stored badge image under `server.public_url`, up to its object name.
pub const BADGE_URL_PATH: &str = "/_mm/client/v1/media/badges/";

pub fn badge_public_url(base: &str, name: &str) -> String {
    format!("{base}{BADGE_URL_PATH}{name}")
}

/// `server.public_url` parsed with `url::Url`, trailing `/` trimmed first. The one parser
/// for it: the upload builds badge URLs from it, and tier `badge_url` writes read this
/// server's host and base path from it. `None` when unset or unparsable.
pub fn parse_public_url(public_url: Option<&str>) -> Option<url::Url> {
    url::Url::parse(public_url?.trim_end_matches('/')).ok()
}

/// Whether a tier may carry `badge_url` as far as this server's own host is concerned. The
/// apps load a badge from any path or port on that host (Synapse's media included), so
/// there only an uploaded badge image passes: the path `{base path}{BADGE_URL_PATH}{name}`
/// with a valid object name, and no query or fragment. The host is compared ignoring ASCII
/// case; the port and the scheme are ignored. Any other host passes, and so does every URL
/// when `public_url` is unparsable or has no host.
pub fn badge_url_allowed_on_this_host(badge_url: &url::Url, public_url: Option<&str>) -> bool {
    let Some(public) = parse_public_url(public_url) else {
        return true;
    };
    let Some(own) = public.host_str().filter(|h| !h.is_empty()) else {
        return true;
    };
    if !badge_url
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case(own))
    {
        return true;
    }
    let prefix = format!("{}{BADGE_URL_PATH}", public.path().trim_end_matches('/'));
    badge_url.query().is_none()
        && badge_url.fragment().is_none()
        && badge_url
            .path()
            .strip_prefix(prefix.as_str())
            .is_some_and(|name| parse_badge_object_name(name).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds an image of one format that declares `(width, height)`.
    type MakeImage = fn(u32, u32) -> Vec<u8>;

    /// A PNG whose IHDR declares `w`x`h`, padded with zeros to `len` bytes.
    fn png_sized(w: u32, h: u32, len: usize) -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        v.extend_from_slice(&[0, 0, 0, 13]);
        v.extend_from_slice(b"IHDR");
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v.resize(len.max(v.len()), 0);
        v
    }

    fn png(len: usize) -> Vec<u8> {
        png_sized(64, 64, len)
    }

    /// A GIF image descriptor at `(left, top)` of `w`x`h`, with no local colour table,
    /// then an LZW code size and one data sub-block.
    fn gif_frame(left: u16, top: u16, w: u16, h: u16) -> Vec<u8> {
        let mut v = vec![0x2C];
        for n in [left, top, w, h] {
            v.extend_from_slice(&n.to_le_bytes());
        }
        v.extend_from_slice(&[0x00, 0x02, 0x02, 0x44, 0x01, 0x00]);
        v
    }

    /// A GIF89a with a `w`x`h` screen and a 2-colour global table, then each frame behind
    /// a graphic control extension, then the trailer.
    fn gif_frames(w: u16, h: u16, frames: &[Vec<u8>]) -> Vec<u8> {
        let mut v = b"GIF89a".to_vec();
        v.extend_from_slice(&w.to_le_bytes());
        v.extend_from_slice(&h.to_le_bytes());
        v.extend_from_slice(&[0x80, 0, 0, 0, 0, 0, 255, 255, 255]);
        for f in frames {
            v.extend_from_slice(&[0x21, 0xF9, 0x04, 0, 0, 0, 0, 0x00]);
            v.extend_from_slice(f);
        }
        v.push(0x3B);
        v
    }

    /// One frame filling the whole screen.
    fn gif(w: u32, h: u32) -> Vec<u8> {
        let (w, h) = (w as u16, h as u16);
        gif_frames(w, h, &[gif_frame(0, 0, w, h)])
    }

    /// A GIF89a with a 1x1 screen and no colour table, then `blocks`, then the trailer.
    fn gif_1x1(blocks: &[u8]) -> Vec<u8> {
        let mut v = b"GIF89a\x01\x00\x01\x00\x00\x00\x00".to_vec();
        v.extend_from_slice(blocks);
        v.push(0x3B);
        v
    }

    /// `gif_1x1` with `ext`, then a comment `21 FE 30`: its one 48-byte sub-block holds 31
    /// filler bytes, a `00`, a 15-byte 65535x65535 frame and a `3B`, and the comment's own
    /// `00` terminator follows. A plain sub-block walk finds no frame. A reader that takes
    /// one more length byte from `ext` than that walk reads the comment's `21` as a 33-byte
    /// sub-block (`FE 30` and the filler), takes the `00` after it as the end of `ext`, and
    /// so finds the frame.
    fn frame_hidden_after(ext: &[u8]) -> Vec<u8> {
        let mut blocks = ext.to_vec();
        blocks.extend_from_slice(&[0x21, 0xFE, 0x30]);
        blocks.extend_from_slice(&[0x41; 31]);
        blocks.push(0x00);
        blocks.extend_from_slice(&gif_frame(0, 0, 65_535, 65_535));
        blocks.extend_from_slice(&[0x3B, 0x00]);
        gif_1x1(&blocks)
    }

    /// A JFIF APP0 segment, then a baseline frame header.
    fn jpeg(w: u32, h: u32) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        v.extend_from_slice(b"JFIF\0\x01\x01\x00\x00\x01\x00\x01\x00\x00");
        v.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        v.extend_from_slice(&(h as u16).to_be_bytes());
        v.extend_from_slice(&(w as u16).to_be_bytes());
        v.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        v
    }

    /// RIFF/WEBP around one chunk.
    fn webp(chunk: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = b"RIFF".to_vec();
        v.extend_from_slice(&((12 + payload.len()) as u32).to_le_bytes());
        v.extend_from_slice(b"WEBP");
        v.extend_from_slice(chunk);
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(payload);
        v
    }

    fn webp_lossy(w: u32, h: u32) -> Vec<u8> {
        let mut p = vec![0x10, 0x02, 0x00, 0x9D, 0x01, 0x2A];
        p.extend_from_slice(&(w as u16).to_le_bytes());
        p.extend_from_slice(&(h as u16).to_le_bytes());
        webp(b"VP8 ", &p)
    }

    fn webp_lossless(w: u32, h: u32) -> Vec<u8> {
        let mut p = vec![0x2F];
        p.extend_from_slice(&((w - 1) | ((h - 1) << 14)).to_le_bytes());
        webp(b"VP8L", &p)
    }

    fn webp_extended(w: u32, h: u32) -> Vec<u8> {
        let mut p = vec![0, 0, 0, 0];
        p.extend_from_slice(&(w - 1).to_le_bytes()[..3]);
        p.extend_from_slice(&(h - 1).to_le_bytes()[..3]);
        webp(b"VP8X", &p)
    }

    #[test]
    fn recognises_png_jpeg_gif_webp() {
        assert_eq!(classify_badge_image(&png(16)), Ok(BadgeImageKind::Png));
        assert_eq!(
            classify_badge_image(&jpeg(16, 16)),
            Ok(BadgeImageKind::Jpeg)
        );
        let mut gif87 = b"GIF87a\x01\x00\x01\x00\x00\x00\x00".to_vec();
        gif87.extend_from_slice(&gif_frame(0, 0, 1, 1));
        gif87.push(0x3B);
        assert_eq!(classify_badge_image(&gif87), Ok(BadgeImageKind::Gif));
        assert_eq!(classify_badge_image(&gif(1, 1)), Ok(BadgeImageKind::Gif));
        assert_eq!(
            classify_badge_image(&webp_lossy(16, 16)),
            Ok(BadgeImageKind::Webp)
        );
    }
    #[test]
    fn dimensions_are_capped_at_512_per_side() {
        use BadgeImageError::DimensionsTooLarge;
        assert_eq!(MAX_BADGE_IMAGE_SIDE, 512);
        assert_eq!(
            DimensionsTooLarge.message(),
            "Badge images can be at most 512\u{d7}512 pixels."
        );
        let formats: [(&str, MakeImage, BadgeImageKind); 6] = [
            ("png", |w, h| png_sized(w, h, 64), BadgeImageKind::Png),
            ("gif", gif, BadgeImageKind::Gif),
            ("jpeg", jpeg, BadgeImageKind::Jpeg),
            ("webp lossy", webp_lossy, BadgeImageKind::Webp),
            ("webp lossless", webp_lossless, BadgeImageKind::Webp),
            ("webp extended", webp_extended, BadgeImageKind::Webp),
        ];
        for (what, make, kind) in formats {
            for (w, h) in [(1, 1), (512, 512)] {
                assert_eq!(
                    classify_badge_image(&make(w, h)),
                    Ok(kind),
                    "{what} {w}x{h}"
                );
            }
            for (w, h) in [(513, 512), (512, 513), (16_000, 16_000)] {
                assert_eq!(
                    classify_badge_image(&make(w, h)),
                    Err(DimensionsTooLarge),
                    "{what} {w}x{h}"
                );
            }
        }
        // PNG and GIF headers can declare far more than 16k.
        assert_eq!(
            classify_badge_image(&png_sized(20_000, 20_000, 64)),
            Err(DimensionsTooLarge)
        );
        assert_eq!(
            classify_badge_image(&gif(65_535, 65_535)),
            Err(DimensionsTooLarge)
        );
        // Fill bytes before a JPEG marker are skipped.
        let mut padded = jpeg(16, 16);
        padded.insert(20, 0xFF);
        assert_eq!(classify_badge_image(&padded), Ok(BadgeImageKind::Jpeg));
    }
    #[test]
    fn unreadable_headers_are_refused() {
        let mut not_ihdr = png(64);
        not_ihdr[12..16].copy_from_slice(b"IDAT");
        let cases: [(&str, Vec<u8>); 13] = [
            ("png cut inside IHDR", png(64)[..20].to_vec()),
            ("png not starting with IHDR", not_ihdr),
            ("png 0 wide", png_sized(0, 64, 64)),
            ("gif cut before the height", b"GIF89a\x01\x00".to_vec()),
            ("gif 0 high", gif(1, 0)),
            (
                "jpeg cut inside APP0",
                vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10],
            ),
            (
                "jpeg scan before any frame header",
                vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x00],
            ),
            (
                "jpeg cut inside the frame header",
                jpeg(16, 16)[..25].to_vec(),
            ),
            (
                "jpeg segment without its 0xFF",
                vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0, 0, 0x00, 0xC0],
            ),
            ("webp cut inside VP8", webp_lossy(16, 16)[..27].to_vec()),
            (
                "webp VP8 without its start code",
                webp(b"VP8 ", &[0x10, 0x02, 0x00, 0, 0, 0, 16, 0, 16, 0]),
            ),
            (
                "webp VP8L with a bad signature",
                webp(b"VP8L", &[0x2E, 0, 0, 0, 0]),
            ),
            ("webp unknown chunk", webp(b"VP8Z", &[0; 10])),
        ];
        for (what, bytes) in cases {
            assert_eq!(
                classify_badge_image(&bytes),
                Err(BadgeImageError::Unsupported),
                "{what}"
            );
        }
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
    fn every_gif_frame_must_lie_inside_the_screen() {
        // A 1x1 screen passes the 512 cap; its frame must not be what a decoder sizes by.
        assert_eq!(
            classify_badge_image(&gif_frames(1, 1, &[gif_frame(0, 0, 65_535, 65_535)])),
            Err(BadgeImageError::Unsupported)
        );
        for (what, frame) in [
            ("pushed off the right edge", gif_frame(40, 0, 32, 32)),
            ("pushed off the bottom edge", gif_frame(0, 40, 32, 32)),
            ("one pixel past the right edge", gif_frame(33, 0, 32, 32)),
            ("one pixel past the bottom edge", gif_frame(0, 33, 32, 32)),
            ("0 wide", gif_frame(0, 0, 0, 32)),
            ("0 high", gif_frame(0, 0, 32, 0)),
        ] {
            let bytes = gif_frames(64, 64, &[gif_frame(0, 0, 64, 64), frame]);
            assert_eq!(
                classify_badge_image(&bytes),
                Err(BadgeImageError::Unsupported),
                "{what}"
            );
        }

        // Frames inside the screen (one touching the far corner), a frame with a local
        // colour table, and a comment extension of two sub-blocks.
        let mut local_table = gif_frame(8, 8, 16, 16);
        local_table[9] = 0x81;
        local_table.splice(10..10, [0x7F; 12]);
        let mut many = gif_frames(
            64,
            64,
            &[
                gif_frame(0, 0, 64, 64),
                gif_frame(10, 10, 20, 20),
                gif_frame(32, 32, 32, 32),
                local_table,
            ],
        );
        let trailer = many.len() - 1;
        many.splice(trailer..trailer, *b"\x21\xFE\x02hi\x01!\x00");
        assert_eq!(classify_badge_image(&many), Ok(BadgeImageKind::Gif));

        // Every cut of it, and a stray byte where a block should start, are unreadable.
        for cut in 6..many.len() {
            assert_eq!(
                classify_badge_image(&many[..cut]),
                Err(BadgeImageError::Unsupported),
                "cut at {cut}"
            );
        }
        let mut stray = many.clone();
        *stray.last_mut().unwrap() = 0x00;
        assert_eq!(
            classify_badge_image(&stray),
            Err(BadgeImageError::Unsupported)
        );
    }
    #[test]
    fn dht_jpg_and_dac_segments_are_not_read_as_the_frame_header() {
        /// A DHT segment whose first four code counts are `first`, with as many symbols
        /// as the counts add up to. Read as a frame header, those counts would be the
        /// height and width.
        fn dht(first: [u8; 4]) -> Vec<u8> {
            let mut counts = [0u8; 16];
            counts[..4].copy_from_slice(&first);
            let symbols: usize = counts.iter().map(|&c| usize::from(c)).sum();
            let mut v = vec![0xFF, 0xC4];
            v.extend_from_slice(&((3 + 16 + symbols) as u16).to_be_bytes());
            v.push(0x00);
            v.extend_from_slice(&counts);
            v.resize(v.len() + symbols, 0);
            v
        }
        /// `jpeg(w, h)` with `segment` just before its frame header.
        fn jpeg_after(segment: &[u8], w: u32, h: u32) -> Vec<u8> {
            let mut v = jpeg(w, h);
            v.splice(20..20, segment.iter().copied());
            v
        }

        // Would read as 4096x4096; the real frame is 1000x1000.
        assert_eq!(
            classify_badge_image(&jpeg_after(&dht([0x10, 0, 0x10, 0]), 1000, 1000)),
            Err(BadgeImageError::DimensionsTooLarge)
        );
        // Would read as 16x16: taking the table for the frame header would accept this.
        assert_eq!(
            classify_badge_image(&jpeg_after(&dht([0, 16, 0, 16]), 1000, 1000)),
            Err(BadgeImageError::DimensionsTooLarge)
        );
        assert_eq!(
            classify_badge_image(&jpeg_after(&dht([0, 16, 0, 16]), 16, 16)),
            Ok(BadgeImageKind::Jpeg)
        );

        /// A `marker` segment whose payload, read as a frame header, says `w`x`h`.
        fn posing_as_frame(marker: u8, w: u16, h: u16) -> Vec<u8> {
            let mut v = vec![0xFF, marker, 0x00, 0x08, 0x08];
            v.extend_from_slice(&h.to_be_bytes());
            v.extend_from_slice(&w.to_be_bytes());
            v.push(0x00);
            v
        }
        // JPG (reserved) and DAC (arithmetic coding conditioning) sit in the frame-header
        // range too. Read as 16x16, either would let the real 1000x1000 frame through.
        for marker in [0xC8, 0xCC] {
            assert_eq!(
                classify_badge_image(&jpeg_after(&posing_as_frame(marker, 16, 16), 1000, 1000)),
                Err(BadgeImageError::DimensionsTooLarge),
                "{marker:#X}"
            );
            assert_eq!(
                classify_badge_image(&jpeg_after(&posing_as_frame(marker, 16, 16), 16, 16)),
                Ok(BadgeImageKind::Jpeg),
                "{marker:#X}"
            );
        }
    }
    #[test]
    fn gif_extensions_must_be_canonical() {
        let big = gif_frame(0, 0, 65_535, 65_535);

        // A graphic control block of length 1. A decoder that reads the block as 4 bytes
        // whatever its length says finds a 65535x65535 frame; a sub-block walk sees one
        // frameless 1x1 screen.
        let poc: [u8; 37] = [
            0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x21,
            0xF9, 0x01, 0x00, 0x11, 0x00, 0x00, 0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF,
            0xFF, 0xFF, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3B,
        ];
        assert_eq!(
            classify_badge_image(&poc),
            Err(BadgeImageError::Unsupported)
        );

        // A graphic control block of length 0. A decoder that reads it as 4 bytes anyway
        // (`21 FE 11 00`) and takes the next `00` as its end finds the frame; a sub-block
        // walk sees an empty extension, then a comment.
        let mut gce_0 = vec![
            0x21,
            0xF9,
            0x00,
            0x21,
            0xFE,
            (2 + big.len()) as u8,
            0x00,
            0x00,
        ];
        gce_0.extend_from_slice(&big);
        gce_0.push(0x00);
        assert_eq!(
            classify_badge_image(&gif_1x1(&gce_0)),
            Err(BadgeImageError::Unsupported)
        );

        // Looping extensions with a 1- or 2-byte data sub-block. A decoder that reads the
        // loop-count sub-block as at least 3 bytes swallows the sub-block walk's next
        // length byte, then finds the frame.
        for id in [b"NETSCAPE2.0", b"ANIMEXTS1.0"] {
            for n in [1u8, 2] {
                let pad = usize::from(3 - n);
                let mut ext = vec![0x21, 0xFF, 0x0B];
                ext.extend_from_slice(id);
                ext.push(n);
                ext.resize(ext.len() + usize::from(n), 0xAA);
                ext.push((pad + big.len()) as u8);
                ext.resize(ext.len() + pad, 0x00);
                ext.extend_from_slice(&big);
                ext.push(0x00);
                assert_eq!(
                    classify_badge_image(&gif_1x1(&ext)),
                    Err(BadgeImageError::Unsupported),
                    "{} with a {n}-byte sub-block",
                    String::from_utf8_lossy(id)
                );
            }
        }

        // What encoders write is still accepted: a loop extension (03 01 count 00) before
        // a frame, and an XMP packet whose magic trailer walks as 2-, 1- and 254-byte
        // sub-blocks (other application ids keep the plain sub-block walk).
        let mut looping = gif(16, 16);
        let mut ext = vec![0x21, 0xFF, 0x0B];
        ext.extend_from_slice(b"NETSCAPE2.0");
        ext.extend_from_slice(&[0x03, 0x01, 0x00, 0x00, 0x00]);
        looping.splice(19..19, ext);
        assert_eq!(classify_badge_image(&looping), Ok(BadgeImageKind::Gif));

        let mut xmp = gif(16, 16);
        let mut ext = vec![0x21, 0xFF, 0x0B];
        ext.extend_from_slice(b"XMP DataXMP");
        ext.extend_from_slice(&[0x02, b'<', b'x']);
        ext.push(0x01);
        ext.extend((0..=255u8).rev());
        ext.push(0x00);
        xmp.splice(19..19, ext);
        assert_eq!(classify_badge_image(&xmp), Ok(BadgeImageKind::Gif));

        // A GIF with no frames shows nothing; its screen is still capped.
        assert_eq!(classify_badge_image(&gif_1x1(&[])), Ok(BadgeImageKind::Gif));
    }
    #[test]
    fn an_empty_looping_sub_block_cannot_hide_a_frame() {
        // A looping extension whose first data sub-block is empty, then a comment. A
        // decoder that skips the empty block and reads the next byte as another sub-block
        // length, not as the terminator, takes the comment's `0x21` for a 33-byte block and
        // finds the 65535x65535 frame inside the comment; a sub-block walk sees one
        // frameless 1x1 screen.
        let mut poc = vec![
            0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
        ];
        poc.extend_from_slice(b"\x21\xFF\x0BNETSCAPE2.0\x00");
        poc.extend_from_slice(&[0x21, 0xFE, 0x30]);
        poc.extend_from_slice(&[0x41; 31]);
        poc.extend_from_slice(&[
            0x00, 0x2C, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x02, 0x02, 0x44,
            0x01, 0x00, 0x3B,
        ]);
        poc.extend_from_slice(&[0x00, 0x3B]);
        assert_eq!(poc.len(), 81);
        assert_eq!(poc, frame_hidden_after(b"\x21\xFF\x0BNETSCAPE2.0\x00"));

        for id in [b"NETSCAPE2.0", b"ANIMEXTS1.0"] {
            poc[16..27].copy_from_slice(id);
            assert_eq!(
                classify_badge_image(&poc),
                Err(BadgeImageError::Unsupported),
                "{}",
                String::from_utf8_lossy(id)
            );
            // With the canonical loop-count sub-block there, every reader sees the comment
            // as a comment: a frameless 1x1 screen, accepted.
            let mut canonical = poc.clone();
            canonical.splice(27..28, [0x03, 0x01, 0x00, 0x00, 0x00]);
            assert_eq!(
                classify_badge_image(&canonical),
                Ok(BadgeImageKind::Gif),
                "{}",
                String::from_utf8_lossy(id)
            );
        }
    }
    #[test]
    fn gif_looping_extensions_must_be_exactly_the_loop_count() {
        /// `21 FF 0B <id>`, then `tail`, then a 1x1 frame.
        fn looping(id: &[u8; 11], tail: &[u8]) -> Vec<u8> {
            let mut blocks = vec![0x21, 0xFF, 0x0B];
            blocks.extend_from_slice(id);
            blocks.extend_from_slice(tail);
            blocks.extend_from_slice(&gif_frame(0, 0, 1, 1));
            gif_1x1(&blocks)
        }
        for id in [b"NETSCAPE2.0", b"ANIMEXTS1.0"] {
            let name = String::from_utf8_lossy(id);
            for count in [[0x00, 0x00], [0x05, 0x00], [0xFF, 0xFF]] {
                let tail = [0x03, 0x01, count[0], count[1], 0x00];
                assert_eq!(
                    classify_badge_image(&looping(id, &tail)),
                    Ok(BadgeImageKind::Gif),
                    "{name} {tail:02X?}"
                );
            }
            // Each is a well-formed sub-block sequence that a plain walk would accept.
            let refused: [(&str, &[u8]); 5] = [
                ("no data sub-block", &[0x00]),
                ("sub-block id 2", &[0x03, 0x02, 0x00, 0x00, 0x00]),
                (
                    "a 5-byte sub-block",
                    &[0x05, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00],
                ),
                (
                    "an 8-byte sub-block",
                    &[0x08, 0x01, 0, 0, 0, 0, 0, 0, 0, 0x00],
                ),
                (
                    "a second sub-block",
                    &[0x03, 0x01, 0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x00],
                ),
            ];
            for (what, tail) in refused {
                assert_eq!(
                    classify_badge_image(&looping(id, tail)),
                    Err(BadgeImageError::Unsupported),
                    "{name} with {what}"
                );
            }
        }
    }
    #[test]
    fn gif_extensions_with_an_empty_first_sub_block_are_refused() {
        // Comment, application and an unknown label.
        for label in [0xFE, 0xFF, 0xAB] {
            let empty = [0x21, label, 0x00];
            let mut before_frame = empty.to_vec();
            before_frame.extend_from_slice(&gif_frame(0, 0, 1, 1));
            assert_eq!(
                classify_badge_image(&gif_1x1(&before_frame)),
                Err(BadgeImageError::Unsupported),
                "{label:#04X} before a frame"
            );
            assert_eq!(
                classify_badge_image(&frame_hidden_after(&empty)),
                Err(BadgeImageError::Unsupported),
                "{label:#04X} before a hidden frame"
            );

            // With a non-empty first sub-block only the comment is accepted: an application
            // extension starts with an 11-byte identifier block, and unknown labels are refused.
            let mut non_empty = vec![0x21, label, 0x02, b'h', b'i', 0x00];
            non_empty.extend_from_slice(&gif_frame(0, 0, 1, 1));
            let expected = if label == 0xFE {
                Ok(BadgeImageKind::Gif)
            } else {
                Err(BadgeImageError::Unsupported)
            };
            assert_eq!(
                classify_badge_image(&gif_1x1(&non_empty)),
                expected,
                "{label:#04X} with a 2-byte first sub-block"
            );
        }
    }
    #[test]
    fn gif_extension_labels_other_than_f9_fe_ff_are_refused() {
        // Every other label, each with a well-formed sub-block (`02 h i`, then the
        // terminator) before a frame: a plain sub-block walk would accept every one.
        for label in (0..=0xFFu8).filter(|l| !matches!(l, 0xF9 | 0xFE | 0xFF)) {
            let mut blocks = vec![0x21, label, 0x02, b'h', b'i', 0x00];
            blocks.extend_from_slice(&gif_frame(0, 0, 1, 1));
            assert_eq!(
                classify_badge_image(&gif_1x1(&blocks)),
                Err(BadgeImageError::Unsupported),
                "{label:#04X}"
            );
        }
        // The three labels that are read, each as encoders write it.
        let read: [&[u8]; 3] = [
            &[0x21, 0xF9, 0x04, 0, 0, 0, 0, 0x00],
            &[0x21, 0xFE, 0x02, b'h', b'i', 0x00],
            b"\x21\xFF\x0BNETSCAPE2.0\x03\x01\x00\x00\x00",
        ];
        for ext in read {
            let mut blocks = ext.to_vec();
            blocks.extend_from_slice(&gif_frame(0, 0, 1, 1));
            assert_eq!(
                classify_badge_image(&gif_1x1(&blocks)),
                Ok(BadgeImageKind::Gif),
                "{ext:02X?}"
            );
        }
    }
    #[test]
    fn gif_application_extensions_must_start_with_an_11_byte_identifier() {
        // `21 FF`, a first block of another size, then the terminator, before a frame.
        for size in [0x01u8, 0x02, 0x0A, 0x0C, 0xFF] {
            let mut blocks = vec![0x21, 0xFF, size];
            blocks.resize(blocks.len() + usize::from(size), b'A');
            blocks.push(0x00);
            blocks.extend_from_slice(&gif_frame(0, 0, 1, 1));
            assert_eq!(
                classify_badge_image(&gif_1x1(&blocks)),
                Err(BadgeImageError::Unsupported),
                "first block of {size} bytes"
            );
        }
        // An 11-byte identifier no decoder knows, then data sub-blocks: the plain walk.
        let mut other_app = b"\x21\xFF\x0BEXAMPLEAPP1\x02hi\x00".to_vec();
        other_app.extend_from_slice(&gif_frame(0, 0, 1, 1));
        assert_eq!(
            classify_badge_image(&gif_1x1(&other_app)),
            Ok(BadgeImageKind::Gif)
        );
    }
    #[test]
    fn gif_plain_text_extensions_are_refused() {
        // A well-formed plain text extension (a 12-byte header block, one text sub-block,
        // the terminator) before a frame.
        let mut blocks = vec![0x21, 0x01, 0x0C, 0, 0, 0, 0, 1, 0, 1, 0, 1, 1, 0, 1];
        blocks.extend_from_slice(&[0x02, b'h', b'i', 0x00]);
        blocks.extend_from_slice(&gif_frame(0, 0, 1, 1));
        assert_eq!(
            classify_badge_image(&gif_1x1(&blocks)),
            Err(BadgeImageError::Unsupported)
        );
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
