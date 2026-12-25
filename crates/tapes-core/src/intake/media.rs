//! Media type and `asset_kind` detection from magic bytes, media types, and
//! native message part kinds.

/// Inspect the leading bytes of an asset payload and return `(asset_kind, media_type)`.
pub fn detect_media_from_bytes(prefix: &[u8]) -> (&'static str, &'static str) {
    if prefix.len() >= 12 && &prefix[0..4] == b"RIFF" {
        if &prefix[8..12] == b"WAVE" {
            return ("audio", "audio/wav");
        }
        if &prefix[8..12] == b"WEBP" {
            return ("image", "image/webp");
        }
        if &prefix[8..12] == b"AVI " {
            return ("video", "video/x-msvideo");
        }
    }
    if prefix.starts_with(b"\x89PNG\r\n\x1a\n") {
        return ("image", "image/png");
    }
    if prefix.starts_with(b"\xff\xd8\xff") {
        return ("image", "image/jpeg");
    }
    if prefix.starts_with(b"GIF87a") || prefix.starts_with(b"GIF89a") {
        return ("image", "image/gif");
    }
    if prefix.starts_with(b"BM") && prefix.len() >= 14 {
        return ("image", "image/bmp");
    }
    if prefix.starts_with(b"OggS") {
        return ("audio", "audio/ogg");
    }
    if prefix.starts_with(b"fLaC") {
        return ("audio", "audio/flac");
    }
    if prefix.starts_with(b"ID3")
        || (prefix.len() >= 2
            && prefix[0] == 0xff
            && (prefix[1] & 0xe0) == 0xe0
            && (prefix[1] & 0x06) != 0)
    {
        return ("audio", "audio/mpeg");
    }
    if prefix.len() >= 12
        && &prefix[0..4] == b"FORM"
        && (&prefix[8..12] == b"AIFF" || &prefix[8..12] == b"AIFC")
    {
        return ("audio", "audio/aiff");
    }
    if prefix.len() >= 12 && &prefix[4..8] == b"ftyp" {
        let brand = &prefix[8..12];
        if brand == b"M4A " || brand == b"M4B " {
            return ("audio", "audio/mp4");
        }
        if matches!(brand, b"heic" | b"heix" | b"mif1" | b"msf1") {
            return ("image", "image/heic");
        }
        if matches!(brand, b"avif" | b"avis") {
            return ("image", "image/avif");
        }
        return ("video", "video/mp4");
    }
    if prefix.starts_with(b"\x1a\x45\xdf\xa3") {
        return ("video", "video/webm");
    }
    if prefix.starts_with(b"%PDF-") {
        return ("document", "application/pdf");
    }
    if !prefix.is_empty() && !prefix.contains(&0) {
        if let Some(text) = valid_utf8_prefix(prefix) {
            let trimmed = text.trim_start_matches('\u{feff}').trim_start();
            if trimmed.starts_with("<svg")
                || (trimmed.starts_with("<?xml") && trimmed.contains("<svg"))
            {
                return ("image", "image/svg+xml");
            }
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                return ("document", "application/json");
            }
            if looks_like_plain_text(text) {
                return ("text", "text/plain");
            }
        }
    }
    ("binary", "application/octet-stream")
}

/// Map a MIME media type string to an `asset_kind`.
pub fn asset_kind_from_media_type(media_type: &str) -> &'static str {
    let lower = media_type.trim().to_ascii_lowercase();
    if lower.starts_with("audio/") {
        "audio"
    } else if lower.starts_with("image/") {
        "image"
    } else if lower.starts_with("video/") {
        "video"
    } else if lower.starts_with("text/") {
        "text"
    } else if lower == "application/pdf" || lower == "application/json" {
        "document"
    } else {
        "binary"
    }
}

/// Map a native message part kind to an `asset_kind`.
pub fn asset_kind_from_part_kind(native_kind: &str) -> Option<&'static str> {
    match native_kind {
        "audio_asset_pointer" | "audio" | "real_time_user_audio_video_asset_pointer" => {
            Some("audio")
        }
        "image_asset_pointer" | "image" | "input_image" | "output_image" | "native_image" => {
            Some("image")
        }
        "video_container_asset_pointer" | "video" => Some("video"),
        "file" | "input_file" | "output_file" | "file_reference" => Some("document"),
        _ => None,
    }
}

/// Extract a canonical OpenAI `file_...` or `file-...` identifier from an asset URI.
pub fn extract_native_file_id(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if let Some(rest) = trimmed.strip_prefix("sediment://") {
        let id = rest.split(['/', '?', '#']).next().unwrap_or("");
        return (!id.is_empty()).then(|| id.to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("file-service://") {
        let id = rest.split(['/', '?', '#']).next().unwrap_or("");
        return (!id.is_empty()).then(|| id.to_owned());
    }
    if (trimmed.starts_with("file_") || trimmed.starts_with("file-"))
        && !trimmed.contains(char::is_whitespace)
    {
        return Some(trimmed.to_owned());
    }
    None
}

fn valid_utf8_prefix(bytes: &[u8]) -> Option<&str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Some(s),
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            if valid_up_to > 0 && bytes.len() - valid_up_to < 4 {
                std::str::from_utf8(&bytes[..valid_up_to]).ok()
            } else {
                None
            }
        }
    }
}

fn looks_like_plain_text(text: &str) -> bool {
    let mut total = 0usize;
    let mut control = 0usize;
    for ch in text.chars() {
        total += 1;
        if ch.is_control() && !matches!(ch, '\n' | '\r' | '\t') {
            control += 1;
        }
    }
    total > 0 && control * 20 <= total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_wav_png_webp_pdf_and_plain_text() {
        let mut wav = b"RIFF\x24\x00\x00\x00WAVEfmt ".to_vec();
        wav.extend_from_slice(&[0u8; 32]);
        assert_eq!(detect_media_from_bytes(&wav), ("audio", "audio/wav"));

        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        assert_eq!(detect_media_from_bytes(png), ("image", "image/png"));

        let webp = b"RIFF\x1a\x00\x00\x00WEBPVP8 ";
        assert_eq!(detect_media_from_bytes(webp), ("image", "image/webp"));

        assert_eq!(
            detect_media_from_bytes(b"%PDF-1.7\n"),
            ("document", "application/pdf")
        );
        assert_eq!(
            detect_media_from_bytes(b"Plain UTF-8 note text\n"),
            ("text", "text/plain")
        );
        assert_eq!(
            detect_media_from_bytes(&[0x00, 0x01, 0xfe, 0xff]),
            ("binary", "application/octet-stream")
        );
    }

    #[test]
    fn detects_isobmff_heic_avif_audio_and_mp4() {
        for brand in [b"heic", b"heix", b"mif1", b"msf1"] {
            let mut buf = b"\x00\x00\x00\x18ftyp".to_vec();
            buf.extend_from_slice(brand);
            assert_eq!(detect_media_from_bytes(&buf), ("image", "image/heic"));
        }
        for brand in [b"avif", b"avis"] {
            let mut buf = b"\x00\x00\x00\x18ftyp".to_vec();
            buf.extend_from_slice(brand);
            assert_eq!(detect_media_from_bytes(&buf), ("image", "image/avif"));
        }
        assert_eq!(
            detect_media_from_bytes(b"\x00\x00\x00\x18ftypM4A "),
            ("audio", "audio/mp4")
        );
        assert_eq!(
            detect_media_from_bytes(b"\x00\x00\x00\x18ftypisom"),
            ("video", "video/mp4")
        );
    }
}
