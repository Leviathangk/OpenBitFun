use base64::{engine::general_purpose::STANDARD, Engine};

/// Inspect the header without decoding a pixel buffer, including in codec-free builds.
pub(crate) fn inline_image_dimensions(mime: &str, data: &str) -> Option<(u32, u32)> {
    if !mime.starts_with("image/") {
        return None;
    }
    fn dimensions(encoded: &[u8]) -> Option<(u32, u32)> {
        let bytes = STANDARD.decode(encoded).ok()?;
        let size = imagesize::blob_size(&bytes).ok()?;
        let width = u32::try_from(size.width).ok()?;
        let height = u32::try_from(size.height).ok()?;
        (width > 0 && height > 0).then_some((width, height))
    }
    // Most headers fit in the first 3 KiB. JPEG metadata can precede its dimensions.
    let encoded = data.as_bytes();
    if encoded.len() > 4096 {
        if let Some(size) = dimensions(&encoded[..4096]) {
            return Some(size);
        }
    }
    dimensions(encoded)
}
