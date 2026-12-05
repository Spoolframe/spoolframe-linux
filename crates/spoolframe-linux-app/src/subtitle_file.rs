//! An external subtitle as the server sends it, written to a file of its
//! own: every engine opens a subtitle beside the media by its path.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use spoolframe_types::SubtitleFormat;

/// What the player says when an external subtitle cannot be shown; the
/// playback goes on without it.
pub const NOT_SHOWN: &str = "Couldn't show this subtitle";

/// Why `bytes` cannot be a subtitle: every external subtitle the server
/// sends is text.
pub fn check(bytes: &[u8]) -> Result<(), &'static str> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err("the subtitle is empty");
    }
    if std::str::from_utf8(bytes).is_err() {
        return Err("the subtitle is not UTF-8 text");
    }
    Ok(())
}

/// The file's extension: an engine's format detection takes it as a hint
/// (GStreamer's typefind does).
fn extension(format: SubtitleFormat) -> &'static str {
    match format {
        SubtitleFormat::Ass => "ass",
        SubtitleFormat::WebVtt => "vtt",
        _ => "srt",
    }
}

/// Writes the subtitle to a file of its own in `dir`, whole before it
/// has its name: GStreamer never opens one half written, nor one being
/// rewritten for the next subtitle.
pub fn write(dir: &Path, format: SubtitleFormat, bytes: &[u8]) -> std::io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        "spoolframe-subtitle-{}-{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        extension(format)
    );
    let path = dir.join(&name);
    let part = dir.join(format!(".{name}.part"));
    std::fs::write(&part, bytes)?;
    if let Err(e) = std::fs::rename(&part, &path) {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_srt_with_an_ass_tag_is_a_subtitle() {
        let srt = "1\n00:00:01,417 --> 00:00:04,917\n{\\an8}[Vision] <i>It's been…</i>\n";
        assert_eq!(check(srt.as_bytes()), Ok(()));
    }

    #[test]
    fn nothing_is_not_a_subtitle() {
        assert!(check(b" \n\r\n").is_err());
    }

    #[test]
    fn bytes_that_are_not_utf8_are_not_a_subtitle() {
        assert!(check(b"1\n00:00:01,000 --> 00:00:02,000\n\xff\xfe\n").is_err());
    }

    #[test]
    fn each_subtitle_gets_a_file_of_its_own() {
        let dir =
            spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-subtitle-files");
        let first = write(&dir, SubtitleFormat::Srt, b"one").unwrap();
        let second = write(&dir, SubtitleFormat::Srt, b"two").unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
    }

    #[test]
    fn a_written_subtitle_leaves_no_part_file_behind() {
        let dir = spoolframe_linux_core::testing::TestDir::new_blocking("spoolframe-subtitle-part");
        let path = write(&dir, SubtitleFormat::Ass, b"[Script Info]").unwrap();
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(names, vec![path]);
    }
}
