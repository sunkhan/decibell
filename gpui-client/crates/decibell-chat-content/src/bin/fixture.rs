//! Writes the content fixtures as the Electron capture pages replay them, and the pictures they
//! show:
//!
//! ```sh
//! cargo run -p decibell-chat-content --features fixtures --bin decibell-content-fixture -- \
//!     tools/electron-captures/pages/fixtures tools/electron-captures/.work/content-files
//! ```
//!
//! `<pages dir>/content-attachments.json`, `content-embeds.json`; `<files dir>/manifest.json` and
//! one file per picture (what `shoot.cjs`'s `decibell-attachment:` protocol and https stub serve).
//! The clip `content-media-playing` plays (`fixture::PLAYING_CLIP`) is written as a real MP4 of
//! its fixture frame, made by the system's `ffmpeg` (H.264, BT.709, its fixture length); without
//! `ffmpeg` it stays a picture and Electron's page cannot play it.

use decibell_chat_content::fixture::{ATTACHMENTS, EMBEDS, MemoryFetcher, PLAYING_CLIP, attachment_payloads, files, json};

fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let pages = args.next().unwrap_or_else(|| ".".into());
    let pictures = args.next().unwrap_or_else(|| "content-files".into());
    for (name, channel) in [("content-attachments", ATTACHMENTS), ("content-embeds", EMBEDS)] {
        let path = std::path::Path::new(&pages).join(format!("{name}.json"));
        std::fs::write(&path, serde_json::to_vec(&json(channel)).map_err(std::io::Error::other)?)?;
        println!("{}", path.display());
    }
    let dir = std::path::Path::new(&pictures);
    std::fs::create_dir_all(dir)?;
    let (manifest, list) = files();
    for (name, bytes) in &list {
        std::fs::write(dir.join(name), bytes)?;
    }
    std::fs::write(dir.join("manifest.json"), serde_json::to_vec_pretty(&manifest).map_err(std::io::Error::other)?)?;
    println!("{} ({} pictures)", dir.display(), list.len());
    playing_clip(dir)
}

/// `att-<id>-0` of the playing clip, from its picture to an MP4 of that picture.
fn playing_clip(dir: &std::path::Path) -> std::io::Result<()> {
    let fetcher = MemoryFetcher::default();
    let Some(clip) = attachment_payloads(&fetcher).into_iter().flat_map(|p| p.attachments).find(|a| a.filename == PLAYING_CLIP) else {
        return Ok(());
    };
    let original = dir.join(format!("att-{}-0", clip.id));
    let (picture, video) = (dir.join("playing-frame.png"), dir.join("playing-clip.mp4"));
    std::fs::copy(&original, &picture)?;
    let seconds = format!("{:.3}", clip.duration_ms as f64 / 1000.);
    let made = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-loop", "1", "-framerate", "25", "-i"])
        .arg(&picture)
        .args(["-t", &seconds, "-vf", "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p"])
        .args(["-c:v", "libx264", "-preset", "veryfast", "-tune", "stillimage", "-crf", "8", "-g", "25"])
        .args(["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-color_range", "tv"])
        .args(["-movflags", "+faststart", "-f", "mp4"])
        .arg(&video)
        .status();
    let _ = std::fs::remove_file(&picture);
    match made {
        Ok(status) if status.success() => {
            std::fs::rename(&video, &original)?;
            println!("{} (the playing clip, {seconds} s)", original.display());
        }
        Ok(status) => eprintln!("ffmpeg failed ({status}): {PLAYING_CLIP} stays a picture"),
        Err(error) => eprintln!("no ffmpeg ({error}): {PLAYING_CLIP} stays a picture"),
    }
    Ok(())
}
