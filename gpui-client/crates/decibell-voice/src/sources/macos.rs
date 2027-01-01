//! macOS screen & window source picker via ScreenCaptureKit (`decibell_core::media::capture_sck`).

use super::{Bitmap, ListedSource, SourceKind};

pub fn list(
    thumbnails: SourceKind,
    wants_icon: &dyn Fn(&str) -> bool,
) -> Result<Vec<ListedSource>, String> {
    let screen_thumbs = matches!(thumbnails, SourceKind::Screen);
    let window_thumbs = matches!(thumbnails, SourceKind::Window);
    let raw = decibell_core::media::capture_sck::list_sources(
        screen_thumbs,
        window_thumbs,
        wants_icon,
    )?;
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let kind = if item.is_screen {
            SourceKind::Screen
        } else {
            SourceKind::Window
        };
        let thumbnail = if kind == thumbnails {
            item.thumbnail.map(|b| Bitmap {
                width: b.width,
                height: b.height,
                bgra: b.bgra,
            })
        } else {
            None
        };
        let icon = item.icon.map(|b| Bitmap {
            width: b.width,
            height: b.height,
            bgra: b.bgra,
        });
        out.push(ListedSource {
            id: item.id,
            name: item.name,
            kind,
            thumbnail,
            icon,
        });
    }
    Ok(out)
}
