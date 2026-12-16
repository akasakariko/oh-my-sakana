//! Screenshot pastes. Terminals such as Warp send an empty bracketed paste
//! when the macOS clipboard holds an image and has no text representation.

use std::io::Write;
use std::path::Path;

use anyhow::Result;
use sakanacode_core::{attachments, protocol::Attachment};

#[cfg(target_os = "macos")]
pub(super) fn read_png() -> Option<Vec<u8>> {
    objc2::rc::autoreleasepool(|_| png_from(&objc2_app_kit::NSPasteboard::generalPasteboard()))
}

#[cfg(target_os = "macos")]
fn png_from(board: &objc2_app_kit::NSPasteboard) -> Option<Vec<u8>> {
    let data = board.dataForType(objc2_foundation::ns_string!("public.png"))?;
    let png = data.to_vec();
    png.starts_with(b"\x89PNG\r\n\x1a\n").then_some(png)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn read_png() -> Option<Vec<u8>> {
    None
}

/// The core imports attachments by path. Stage the draft in private files
/// only at submission, dropping them as soon as the session has its copies.
pub(super) fn keep_images<'a>(
    cwd: &Path,
    session_id: &str,
    images: impl Iterator<Item = &'a [u8]>,
) -> Result<Vec<Attachment>> {
    let mut sources = Vec::new();
    let mut staged = Vec::new();
    for (index, png) in images.enumerate() {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(png)?;
        let mut image = attachments::inspect(file.path())?;
        image.name = format!("screenshot-{}.png", index + 1);
        staged.push(image);
        sources.push(file.into_temp_path());
    }
    attachments::keep(cwd, session_id, staged)
}
