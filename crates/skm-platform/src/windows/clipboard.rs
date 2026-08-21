//! Windows clipboard access.

use super::formats;
use crate::{ClipboardBackend, Error, Result};
use skm_core::clipboard::{
    html_to_plain, normalize_plain_text, ClipboardFormat, ClipboardOffer, ClipboardPayload,
    FileEntry, MAX_CLIPBOARD_FILES,
};
use skm_core::screen::ScreenId;
use std::path::{Path, PathBuf};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};

/// How many times to retry `OpenClipboard` before giving up.
///
/// The clipboard is a single system-wide resource; another application holding it open
/// for a few milliseconds is routine, not an error worth surfacing to the user.
const OPEN_ATTEMPTS: u32 = 12;
const OPEN_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(15);

/// Holds the clipboard open and guarantees it is released.
///
/// Leaking an open clipboard freezes copy and paste for every application on the
/// machine until this process exits, so release must survive early returns and panics.
struct ClipboardGuard;

impl ClipboardGuard {
    fn acquire() -> Result<Self> {
        for attempt in 0..OPEN_ATTEMPTS {
            // SAFETY: a null window handle associates the clipboard with the current task.
            let opened = unsafe { OpenClipboard(None) };
            if opened.is_ok() {
                return Ok(Self);
            }
            if attempt + 1 < OPEN_ATTEMPTS {
                std::thread::sleep(OPEN_RETRY_DELAY);
            }
        }
        Err(Error::ClipboardBusy)
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: paired with the successful OpenClipboard in `acquire`.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Registers a named clipboard format, caching the id.
fn registered_format(name: &str) -> u32 {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is a valid null-terminated UTF-16 string that outlives the call.
    unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
}

pub struct WindowsClipboard {
    screen: ScreenId,
    cf_html: u32,
    cf_rtf: u32,
    /// Chromium, Snipping Tool and Win+Shift+S put raw PNG under this named format.
    cf_png: u32,
    /// Explorer file copies list this before `CF_HDROP`.
    cf_shell_idlist: u32,
    cf_filename_w: u32,
}

impl WindowsClipboard {
    pub fn new(screen: ScreenId) -> Self {
        Self {
            screen,
            cf_html: registered_format("HTML Format"),
            cf_rtf: registered_format("Rich Text Format"),
            cf_png: registered_format("PNG"),
            cf_shell_idlist: registered_format("Shell IDList Array"),
            cf_filename_w: registered_format("FileNameW"),
        }
    }

    fn is_available(format: u32) -> bool {
        // SAFETY: takes a format id and returns a status; no preconditions.
        unsafe { IsClipboardFormatAvailable(format).is_ok() }
    }

    fn is_image_format(&self, fmt: u32) -> bool {
        fmt == self.cf_png || fmt == CF_DIB.0 as u32 || fmt == CF_DIBV5.0 as u32
    }

    fn is_file_format(&self, fmt: u32) -> bool {
        fmt == CF_HDROP.0 as u32 || fmt == self.cf_shell_idlist || fmt == self.cf_filename_w
    }

    /// First format on the clipboard that we understand. Windows lists the owner's
    /// preferred representation first, so a screenshot's PNG beats a leftover HDROP,
    /// and an Explorer file copy beats the thumbnail DIB.
    fn preferred_kind(&self) -> Option<ClipboardFormat> {
        // SAFETY: clipboard is already open.
        let mut fmt = unsafe { EnumClipboardFormats(0) };
        while fmt != 0 {
            if self.is_file_format(fmt) {
                return Some(ClipboardFormat::Files);
            }
            if self.is_image_format(fmt) {
                return Some(ClipboardFormat::Image);
            }
            fmt = unsafe { EnumClipboardFormats(fmt) };
        }
        None
    }

    fn has_image(&self) -> bool {
        Self::is_available(self.cf_png)
            || Self::is_available(CF_DIB.0 as u32)
            || Self::is_available(CF_DIBV5.0 as u32)
    }

    fn read_image_png(&self) -> Result<Vec<u8>> {
        if Self::is_available(self.cf_png) {
            if let Ok(bytes) = Self::read_bytes(self.cf_png) {
                if let Ok(png) = formats::png_bytes_to_png(&bytes) {
                    return Ok(png);
                }
            }
        }
        for fmt in [CF_DIB.0 as u32, CF_DIBV5.0 as u32] {
            if Self::is_available(fmt) {
                if let Ok(dib) = Self::read_bytes(fmt) {
                    match formats::dib_to_png(&dib) {
                        Ok(png) => return Ok(png),
                        Err(e) => tracing::debug!(error = %e, fmt, "clipboard DIB did not decode"),
                    }
                }
            }
        }
        Err(Error::FormatUnavailable("no usable image on the clipboard"))
    }

    /// Copies the bytes of a clipboard entry out of the global heap.
    ///
    /// Requires the clipboard to already be open; the returned `Vec` owns its data, so
    /// the caller may close the clipboard immediately afterwards.
    fn read_bytes(format: u32) -> Result<Vec<u8>> {
        // SAFETY: clipboard is open; a failure returns an error handle rather than UB.
        let handle = unsafe { GetClipboardData(format) }
            .map_err(|e| Error::Api(format!("GetClipboardData failed: {e}")))?;
        if handle.is_invalid() {
            return Err(Error::FormatUnavailable("clipboard entry was empty"));
        }

        let hglobal = HGLOBAL(handle.0);
        // SAFETY: the handle came from the clipboard, so it is a valid global block.
        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            return Err(Error::Api("could not lock clipboard memory".into()));
        }

        // SAFETY: locked block; GlobalSize reports its allocated length.
        let size = unsafe { GlobalSize(hglobal) };
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) }.to_vec();

        // SAFETY: balances the GlobalLock above.
        unsafe {
            let _ = GlobalUnlock(hglobal);
        }
        Ok(bytes)
    }

    /// Places bytes on the clipboard, transferring ownership of the allocation to the
    /// system. Requires the clipboard to be open and emptied.
    fn write_bytes(format: u32, data: &[u8]) -> Result<()> {
        // SAFETY: allocating a moveable block of the requested size.
        let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, data.len()) }
            .map_err(|e| Error::Api(format!("GlobalAlloc failed: {e}")))?;

        // SAFETY: freshly allocated block.
        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            return Err(Error::Api("could not lock new clipboard block".into()));
        }
        // SAFETY: the block is at least `data.len()` bytes and does not overlap `data`.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
            let _ = GlobalUnlock(hglobal);
        }

        // SAFETY: ownership of `hglobal` passes to the system on success, so it must not
        // be freed here.
        unsafe { SetClipboardData(format, Some(HANDLE(hglobal.0))) }
            .map_err(|e| Error::Api(format!("SetClipboardData failed: {e}")))?;
        Ok(())
    }

    fn read_utf16_string(format: u32) -> Result<String> {
        let bytes = Self::read_bytes(format)?;
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        Ok(String::from_utf16_lossy(&units))
    }

    fn write_utf16_string(format: u32, text: &str) -> Result<()> {
        let mut units: Vec<u16> = text.encode_utf16().collect();
        units.push(0);
        let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
        Self::write_bytes(format, &bytes)
    }

    /// Expands a selection into individual file entries, walking directories.
    ///
    /// Paths are recorded relative to each selected item's parent, so dropping a folder
    /// on the far side recreates its structure rather than flattening it.
    fn expand_selection(paths: &[PathBuf]) -> Vec<FileEntry> {
        let mut out = Vec::new();
        for root in paths {
            let base = root.parent().unwrap_or(Path::new(""));
            collect_entries(root, base, &mut out);
        }
        out
    }
}

fn collect_entries(path: &Path, base: &Path, out: &mut Vec<FileEntry>) {
    if out.len() >= MAX_CLIPBOARD_FILES {
        return;
    }
    let Ok(meta) = std::fs::metadata(path) else {
        // A path that vanished between copy and paste is skipped rather than aborting
        // the whole transfer.
        return;
    };

    let relative = path
        .strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");

    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs());

    if meta.is_dir() {
        out.push(FileEntry {
            path: relative,
            size: 0,
            is_dir: true,
            modified,
        });
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            collect_entries(&entry.path(), base, out);
        }
    } else {
        out.push(FileEntry {
            path: relative,
            size: meta.len(),
            is_dir: false,
            modified,
        });
    }
}

impl ClipboardBackend for WindowsClipboard {
    fn current_offer(&mut self, seq: u64, include_files: bool) -> Result<Option<ClipboardOffer>> {
        let _guard = ClipboardGuard::acquire()?;
        let mut offer = ClipboardOffer::new(seq, self.screen.clone());

        let prefers_files = self.preferred_kind() == Some(ClipboardFormat::Files);
        if include_files && prefers_files && Self::is_available(CF_HDROP.0 as u32) {
            if let Ok(bytes) = Self::read_bytes(CF_HDROP.0 as u32) {
                if let Ok(paths) = formats::parse_hdrop(&bytes) {
                    let files = Self::expand_selection(&paths);
                    if !files.is_empty() {
                        if files.len() >= MAX_CLIPBOARD_FILES {
                            tracing::warn!(
                                listed = files.len(),
                                "clipboard file list was truncated; copy fewer items at once"
                            );
                        }
                        offer.total_bytes = files.iter().map(|f| f.size).sum();
                        offer.files = files;
                        offer.formats.push(ClipboardFormat::Files);
                    }
                }
            }
        }
        // Screenshots often carry a temp file *and* a PNG. If files are not being
        // shared, or the clipboard prefers the bitmap, send it as an image.
        if self.has_image() && !(include_files && prefers_files) {
            offer.formats.push(ClipboardFormat::Image);
        }
        if Self::is_available(self.cf_html) {
            offer.formats.push(ClipboardFormat::Html);
        }
        if Self::is_available(self.cf_rtf) {
            offer.formats.push(ClipboardFormat::Rtf);
        }
        if Self::is_available(CF_UNICODETEXT.0 as u32) {
            offer.formats.push(ClipboardFormat::Text);
        }

        if offer.is_empty() {
            return Ok(None);
        }
        offer.formats.sort_unstable();
        Ok(Some(offer))
    }

    fn read(&mut self, format: ClipboardFormat) -> Result<ClipboardPayload> {
        let _guard = ClipboardGuard::acquire()?;
        match format {
            ClipboardFormat::Text => Ok(ClipboardPayload::Text(normalize_plain_text(
                &Self::read_utf16_string(CF_UNICODETEXT.0 as u32)?,
            ))),
            ClipboardFormat::Html => {
                // CF_HTML is UTF-8 despite the rest of the clipboard being UTF-16.
                let bytes = Self::read_bytes(self.cf_html)?;
                let text = String::from_utf8_lossy(&bytes);
                let fragment = formats::parse_cf_html(&text)
                    .ok_or(Error::FormatUnavailable("no HTML fragment found"))?;
                Ok(ClipboardPayload::Html(fragment))
            }
            ClipboardFormat::Rtf => {
                let bytes = Self::read_bytes(self.cf_rtf)?;
                Ok(ClipboardPayload::Rtf(
                    String::from_utf8_lossy(&bytes).trim_end_matches('\0').to_string(),
                ))
            }
            ClipboardFormat::Image => Ok(ClipboardPayload::Image(self.read_image_png()?)),
            ClipboardFormat::Files => Err(Error::Unsupported(
                "file payloads stream separately rather than being read inline",
            )),
        }
    }

    fn read_file_paths(&mut self) -> Result<Vec<PathBuf>> {
        let _guard = ClipboardGuard::acquire()?;
        if !Self::is_available(CF_HDROP.0 as u32) {
            return Ok(Vec::new());
        }
        let bytes = Self::read_bytes(CF_HDROP.0 as u32)?;
        formats::parse_hdrop(&bytes)
    }

    fn write(&mut self, payload: &ClipboardPayload) -> Result<()> {
        let _guard = ClipboardGuard::acquire()?;
        // SAFETY: clipboard is open; emptying transfers ownership of prior contents.
        unsafe { EmptyClipboard() }.map_err(|e| Error::Api(format!("EmptyClipboard: {e}")))?;

        match payload {
            ClipboardPayload::Text(t) => {
                Self::write_utf16_string(CF_UNICODETEXT.0 as u32, &normalize_plain_text(t))
            }
            ClipboardPayload::Html(h) => {
                Self::write_bytes(self.cf_html, formats::build_cf_html(h).as_bytes())?;
                // Plain-text slot must be visible text, not the markup. Dumping HTML
                // here is what made pasted copy look like it was full of extra spaces.
                Self::write_utf16_string(CF_UNICODETEXT.0 as u32, &html_to_plain(h))
            }
            ClipboardPayload::Rtf(r) => Self::write_bytes(self.cf_rtf, r.as_bytes()),
            ClipboardPayload::Image(png) => {
                let png_ok = Self::write_bytes(self.cf_png, png);
                let dib_ok = formats::png_to_dib(png).and_then(|dib| Self::write_bytes(CF_DIB.0 as u32, &dib));
                png_ok.or(dib_ok)
            }
        }
    }

    fn write_files(&mut self, paths: &[PathBuf]) -> Result<()> {
        let _guard = ClipboardGuard::acquire()?;
        // SAFETY: clipboard is open.
        unsafe { EmptyClipboard() }.map_err(|e| Error::Api(format!("EmptyClipboard: {e}")))?;
        let blob = formats::build_hdrop(&paths.to_vec());
        Self::write_bytes(CF_HDROP.0 as u32, &blob)
    }

    fn change_count(&mut self) -> Result<u64> {
        // Does not require opening the clipboard, so it is cheap enough to poll and
        // cannot contend with other applications.
        // SAFETY: no preconditions.
        Ok(unsafe { GetClipboardSequenceNumber() } as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registering_a_format_twice_yields_the_same_id() {
        // Format ids are process-wide and stable, which is what makes caching them safe.
        let a = registered_format("HTML Format");
        let b = registered_format("HTML Format");
        assert_eq!(a, b);
        assert_ne!(a, 0);
    }

    #[test]
    fn distinct_names_get_distinct_ids() {
        assert_ne!(
            registered_format("HTML Format"),
            registered_format("Rich Text Format")
        );
    }

    #[test]
    fn change_count_is_readable_without_opening_the_clipboard() {
        let mut cb = WindowsClipboard::new(ScreenId::new("test"));
        // Two reads with no copy in between must agree.
        let first = cb.change_count().unwrap();
        let second = cb.change_count().unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn expanding_a_directory_preserves_relative_structure() {
        let dir = std::env::temp_dir().join("skm_clip_expand_test");
        let nested = dir.join("inner");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("leaf.txt"), b"hello").unwrap();

        let entries = WindowsClipboard::expand_selection(&[dir.clone()]);
        std::fs::remove_dir_all(&dir).ok();

        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"skm_clip_expand_test"));
        assert!(
            paths.contains(&"skm_clip_expand_test/inner/leaf.txt"),
            "nested file lost its path: {paths:?}"
        );

        let leaf = entries
            .iter()
            .find(|e| e.path.ends_with("leaf.txt"))
            .unwrap();
        assert_eq!(leaf.size, 5);
        assert!(!leaf.is_dir);
    }

    #[test]
    fn expanded_paths_are_safe_to_extract() {
        let dir = std::env::temp_dir().join("skm_clip_safety_test");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"x").unwrap();

        let entries = WindowsClipboard::expand_selection(&[dir.clone()]);
        std::fs::remove_dir_all(&dir).ok();

        // Everything produced locally must pass the same validation applied to entries
        // arriving over the network.
        for e in &entries {
            assert!(e.is_safe_relative_path(), "unsafe path produced: {}", e.path);
        }
    }
}
