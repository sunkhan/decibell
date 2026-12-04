//! A picture from the network that GPUI decodes when it is drawn (`gpui::Image` in `img()`):
//! avatars, server pictures, stream posters, the GIF picker's tiles. GPUI decodes with the `image`
//! crate's defaults (512 MiB a decode, no dimension cap; every frame of an animation at once, the
//! GIF decoder without limits), so the header is checked here first: a picture over
//! `decibell_attachments::picture_limits`' caps never becomes an image, and the view draws what
//! it draws for a picture that is missing (the letter, the placeholder, a failed tile). Audit 2,
//! B-16.

use std::sync::Arc;

/// `bytes` as an image GPUI may decode, or `None` (logged) when its header is over the caps.
pub fn image(format: gpui::ImageFormat, bytes: Vec<u8>) -> Option<Arc<gpui::Image>> {
    match decibell_attachments::picture_limits::check_for_gpui(&bytes) {
        Ok(_) => Some(Arc::new(gpui::Image::from_bytes(format, bytes))),
        Err(e) => {
            log::warn!("[pictures] a network picture refused: {e}");
            None
        }
    }
}
