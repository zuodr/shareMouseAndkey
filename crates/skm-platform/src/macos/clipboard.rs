//! macOS clipboard access through `NSPasteboard`.
//!
//! # Change detection
//!
//! AppKit provides no clipboard notification. `changeCount` is the only signal, so the
//! portable contract is a counter the caller polls - which is why the trait exposes one
//! rather than a callback.

use crate::{ClipboardBackend, Error, Result};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::ClassType;
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardTypeHTML,
    NSPasteboardTypePNG, NSPasteboardTypeRTF, NSPasteboardTypeString, NSPasteboardTypeTIFF,
    NSPasteboardWriting,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString, NSURL};
use skm_core::clipboard::{
    html_to_plain, normalize_plain_text, ClipboardFormat, ClipboardOffer, ClipboardPayload,
    FileEntry, MAX_CLIPBOARD_FILES,
};
use skm_core::screen::ScreenId;
use std::path::{Path, PathBuf};

pub struct MacClipboard {
    screen: ScreenId,
    pasteboard: Retained<NSPasteboard>,
}

// SAFETY: NSPasteboard is thread-safe for the read and write operations used here; the
// trait requires Send so the backend can live in the async session task.
unsafe impl Send for MacClipboard {}

impl MacClipboard {
    pub fn new(screen: ScreenId) -> Result<Self> {
        let pasteboard = NSPasteboard::generalPasteboard();
        Ok(Self { screen, pasteboard })
    }

    fn has_type(&self, ty: &NSString) -> bool {
        self.pasteboard
            .availableTypeFromArray(&NSArray::from_slice(&[ty]))
            .is_some()
    }

    fn read_string(&self, ty: &NSString) -> Option<String> {
        self.pasteboard.stringForType(ty).map(|s| s.to_string())
    }

    fn read_data(&self, ty: &NSString) -> Option<Vec<u8>> {
        // The returned NSData is copied here, so it cannot outlive the pasteboard entry.
        self.pasteboard.dataForType(ty).map(|d| d.to_vec())
    }

    /// Reads the clipboard image as PNG.
    ///
    /// Screenshots and most applications put TIFF on the pasteboard rather than PNG, so
    /// a TIFF is re-encoded through `NSBitmapImageRep` - AppKit already has the codec,
    /// which avoids pulling a TIFF decoder into the build.
    fn read_image_png(&self) -> Result<Vec<u8>> {
        // SAFETY: pasteboard type constants are valid for the process lifetime.
        unsafe {
            if let Some(png) = self.read_data(NSPasteboardTypePNG) {
                return Ok(png);
            }

            let tiff = self
                .read_data(NSPasteboardTypeTIFF)
                .ok_or(Error::FormatUnavailable("no image on the clipboard"))?;

            let data = NSData::with_bytes(&tiff);
            let rep = NSBitmapImageRep::imageRepWithData(&data)
                .ok_or_else(|| Error::Api("could not decode clipboard TIFF".into()))?;

            let properties = NSDictionary::new();
            let png = rep
                .representationUsingType_properties(NSBitmapImageFileType::PNG, &properties)
                .ok_or_else(|| Error::Api("could not re-encode the image as PNG".into()))?;
            Ok(png.to_vec())
        }
    }

    fn write_image(&self, png: &[u8]) -> Result<()> {
        // Declare types first: `setData:forType:` after `clearContents` otherwise
        // succeeds in this process but other apps never see an image to paste.
        // SAFETY: pasteboard type constants are valid for the process lifetime.
        unsafe {
            let data = NSData::with_bytes(png);
            let types = NSArray::from_slice(&[NSPasteboardTypePNG, NSPasteboardTypeTIFF]);
            // `write()` already called clearContents; addTypes registers the image
            // flavours so other apps can paste, instead of only this process seeing them.
            let _ = self.pasteboard.addTypes_owner(&types, None);

            if !self.pasteboard.setData_forType(Some(&data), NSPasteboardTypePNG) {
                return Err(Error::Api("pasteboard rejected the image".into()));
            }

            if let Some(rep) = NSBitmapImageRep::imageRepWithData(&data) {
                if let Some(tiff) = rep.TIFFRepresentation() {
                    let _ = self.pasteboard.setData_forType(Some(&tiff), NSPasteboardTypeTIFF);
                }
            }
        }
        Ok(())
    }

    fn read_urls(&self) -> Vec<PathBuf> {
        // SAFETY: reading file URLs the pasteboard advertises.
        unsafe {
            let classes = NSArray::from_slice(&[NSURL::class()]);
            let Some(objects) = self
                .pasteboard
                .readObjectsForClasses_options(&classes, None)
            else {
                return Vec::new();
            };

            let mut paths = Vec::new();
            for object in objects.iter() {
                let Ok(url) = object.downcast::<NSURL>() else {
                    continue;
                };
                if let Some(path) = url.path() {
                    paths.push(PathBuf::from(path.to_string()));
                }
            }
            paths
        }
    }

    /// Expands a selection into individual entries, walking directories so a copied
    /// folder arrives with its structure intact.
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
        // A path that disappeared between copy and paste is skipped rather than
        // aborting the whole selection.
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
        let mut children: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for child in children {
            collect_entries(&child, base, out);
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

impl ClipboardBackend for MacClipboard {
    fn current_offer(&mut self, seq: u64, include_files: bool) -> Result<Option<ClipboardOffer>> {
        let mut offer = ClipboardOffer::new(seq, self.screen.clone());

        let files = if include_files {
            self.read_urls()
        } else {
            Vec::new()
        };
        if !files.is_empty() {
            let entries = Self::expand_selection(&files);
            if !entries.is_empty() {
                if entries.len() >= MAX_CLIPBOARD_FILES {
                    tracing::warn!(
                        listed = entries.len(),
                        "clipboard file list was truncated; copy fewer items at once"
                    );
                }
                offer.total_bytes = entries.iter().map(|f| f.size).sum();
                offer.files = entries;
                offer.formats.push(ClipboardFormat::Files);
            }
        }

        // SAFETY: pasteboard type constants are valid for the process lifetime.
        unsafe {
            if self.has_type(NSPasteboardTypePNG) || self.has_type(NSPasteboardTypeTIFF) {
                offer.formats.push(ClipboardFormat::Image);
            }
            if self.has_type(NSPasteboardTypeHTML) {
                offer.formats.push(ClipboardFormat::Html);
            }
            if self.has_type(NSPasteboardTypeRTF) {
                offer.formats.push(ClipboardFormat::Rtf);
            }
            if self.has_type(NSPasteboardTypeString) {
                offer.formats.push(ClipboardFormat::Text);
            }
        }

        if offer.is_empty() {
            return Ok(None);
        }
        offer.formats.sort_unstable();
        Ok(Some(offer))
    }

    fn read(&mut self, format: ClipboardFormat) -> Result<ClipboardPayload> {
        // SAFETY: pasteboard type constants are valid for the process lifetime.
        unsafe {
            match format {
                ClipboardFormat::Text => self
                    .read_string(NSPasteboardTypeString)
                    .map(|s| ClipboardPayload::Text(normalize_plain_text(&s)))
                    .ok_or(Error::FormatUnavailable("text")),
                ClipboardFormat::Html => self
                    .read_string(NSPasteboardTypeHTML)
                    .map(ClipboardPayload::Html)
                    .ok_or(Error::FormatUnavailable("html")),
                ClipboardFormat::Rtf => self
                    .read_data(NSPasteboardTypeRTF)
                    .map(|d| ClipboardPayload::Rtf(String::from_utf8_lossy(&d).into_owned()))
                    .ok_or(Error::FormatUnavailable("rtf")),
                ClipboardFormat::Image => Ok(ClipboardPayload::Image(self.read_image_png()?)),
                ClipboardFormat::Files => Err(Error::Unsupported(
                    "file payloads stream separately rather than being read inline",
                )),
            }
        }
    }

    fn read_file_paths(&mut self) -> Result<Vec<PathBuf>> {
        Ok(self.read_urls())
    }

    fn write(&mut self, payload: &ClipboardPayload) -> Result<()> {
        // SAFETY: clearing takes ownership of prior contents; type constants are valid.
        unsafe {
            self.pasteboard.clearContents();

            match payload {
                ClipboardPayload::Text(t) => {
                    let s = NSString::from_str(&normalize_plain_text(t));
                    if !self.pasteboard.setString_forType(&s, NSPasteboardTypeString) {
                        return Err(Error::Api("pasteboard rejected the text".into()));
                    }
                    Ok(())
                }
                ClipboardPayload::Html(h) => {
                    let s = NSString::from_str(h);
                    self.pasteboard.setString_forType(&s, NSPasteboardTypeHTML);
                    // Visible text for apps that ask for the string type, not the markup.
                    let plain = NSString::from_str(&html_to_plain(h));
                    self.pasteboard
                        .setString_forType(&plain, NSPasteboardTypeString);
                    Ok(())
                }
                ClipboardPayload::Rtf(r) => {
                    let data = NSData::with_bytes(r.as_bytes());
                    if !self.pasteboard.setData_forType(Some(&data), NSPasteboardTypeRTF) {
                        return Err(Error::Api("pasteboard rejected the RTF".into()));
                    }
                    Ok(())
                }
                ClipboardPayload::Image(png) => self.write_image(png),
            }
        }
    }

    fn write_files(&mut self, paths: &[PathBuf]) -> Result<()> {
        // Clearing transfers ownership of the previous contents away from us.
        self.pasteboard.clearContents();

        let urls: Vec<Retained<NSURL>> = paths
            .iter()
            .map(|p| NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy())))
            .collect();

        if urls.is_empty() {
            return Ok(());
        }
        // `writeObjects` takes anything conforming to NSPasteboardWriting, so each
        // URL is re-typed as that protocol rather than as its concrete class.
        let writers: Vec<&ProtocolObject<dyn NSPasteboardWriting>> = urls
            .iter()
            .map(|u| ProtocolObject::from_ref(&**u))
            .collect();
        let array = NSArray::from_slice(&writers);

        if !self.pasteboard.writeObjects(&array) {
            return Err(Error::Api("pasteboard rejected the file list".into()));
        }
        Ok(())
    }

    fn change_count(&mut self) -> Result<u64> {
        Ok(self.pasteboard.changeCount() as u64)
    }
}
