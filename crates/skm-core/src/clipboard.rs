//! Clipboard content model, shared by every platform backend.
//!
//! # Lazy transfer
//!
//! Copying does not move any payload. The origin machine broadcasts a
//! [`ClipboardOffer`] describing *what* it holds; the receiving machine pulls the bytes
//! only when the user actually pastes. Copying a 5 GB folder must not stall the link
//! for a paste that may never happen.

use crate::screen::ScreenId;
use serde::{Deserialize, Serialize};

/// Soft cap on how many files a clipboard offer lists.
///
/// The offer is a single frame ([`crate::proto::MAX_FRAME_BYTES`]). Listing a whole
/// disk would exceed that and drop the connection; files themselves still stream
/// without a size limit.
pub const MAX_CLIPBOARD_FILES: usize = 4_096;

/// Payload kinds that can cross between machines.
///
/// Ordered by descending fidelity: when a target can accept several of the offered
/// formats, the richest one wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ClipboardFormat {
    /// File or directory references. Highest fidelity; the only format that streams
    /// instead of travelling inline in one frame.
    Files,
    /// PNG-encoded bitmap. PNG is the interchange format because both Windows DIB and
    /// macOS TIFF convert to it losslessly.
    Image,
    Html,
    Rtf,
    /// UTF-8 plain text. Every platform supports it, so it is the universal fallback.
    Text,
}

impl ClipboardFormat {
    /// Formats small enough to ship inline with the offer's follow-up request, as
    /// opposed to [`Self::Files`] which always streams.
    pub const fn is_inline(self) -> bool {
        !matches!(self, Self::Files)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Image => "image",
            Self::Html => "html",
            Self::Rtf => "rtf",
            Self::Text => "text",
        }
    }
}

/// One file or directory in a clipboard file selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Path relative to the selection root, using `/` separators regardless of the
    /// origin platform. Keeping it relative preserves directory structure without
    /// leaking absolute paths that would be meaningless on the target.
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
    /// Unix epoch seconds, when the origin could determine it.
    pub modified: Option<u64>,
}

impl FileEntry {
    /// Rejects entries whose path would escape the extraction root.
    ///
    /// Paths arrive over the network, so `../` traversal and absolute paths are treated
    /// as hostile input even when both ends are trusted machines.
    pub fn is_safe_relative_path(&self) -> bool {
        if self.path.is_empty() {
            return false;
        }
        // Windows drive letters and UNC prefixes, plus POSIX absolute paths.
        if self.path.starts_with('/') || self.path.starts_with('\\') {
            return false;
        }
        if self.path.len() >= 2 && self.path.as_bytes()[1] == b':' {
            return false;
        }
        !self
            .path
            .split(['/', '\\'])
            .any(|part| part == ".." || part == "." || part.is_empty())
    }
}

/// An announcement that a machine's clipboard changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardOffer {
    /// Monotonic generation counter from the origin.
    ///
    /// Guards against the race where two machines copy in quick succession and the
    /// announcements arrive out of order: a lower sequence never overwrites a higher one.
    pub seq: u64,
    pub origin: ScreenId,
    /// Available formats, richest first.
    pub formats: Vec<ClipboardFormat>,
    /// Populated only when `formats` contains [`ClipboardFormat::Files`].
    pub files: Vec<FileEntry>,
    /// Total payload size across all files, for progress reporting before transfer.
    pub total_bytes: u64,
}

impl ClipboardOffer {
    pub fn new(seq: u64, origin: ScreenId) -> Self {
        Self {
            seq,
            origin,
            formats: Vec::new(),
            files: Vec::new(),
            total_bytes: 0,
        }
    }

    pub fn has(&self, format: ClipboardFormat) -> bool {
        self.formats.contains(&format)
    }

    pub fn is_empty(&self) -> bool {
        self.formats.is_empty()
    }

    /// Picks the richest offered format that `accepted` also supports.
    pub fn best_match(&self, accepted: &[ClipboardFormat]) -> Option<ClipboardFormat> {
        self.formats
            .iter()
            .copied()
            .filter(|f| accepted.contains(f))
            .min()
    }

    /// Picks the format to actually transfer.
    ///
    /// Files and images still win when present. For text-like clips, plain text is
    /// preferred over HTML/RTF: browsers and Office publish markup full of `&nbsp;`
    /// and layout whitespace that would otherwise appear as extra spaces on paste.
    pub fn preferred_for_sync(&self, accepted: &[ClipboardFormat]) -> Option<ClipboardFormat> {
        const PRIORITY: &[ClipboardFormat] = &[
            ClipboardFormat::Files,
            ClipboardFormat::Image,
            ClipboardFormat::Text,
            ClipboardFormat::Html,
            ClipboardFormat::Rtf,
        ];
        PRIORITY
            .iter()
            .copied()
            .find(|f| self.formats.contains(f) && accepted.contains(f))
    }

    /// Drops file entries whose paths are unsafe, returning how many were removed.
    /// Called on the receiving side before anything touches the filesystem.
    pub fn sanitise_files(&mut self) -> usize {
        let before = self.files.len();
        self.files.retain(FileEntry::is_safe_relative_path);
        let removed = before - self.files.len();
        if removed > 0 {
            self.total_bytes = self.files.iter().map(|f| f.size).sum();
        }
        removed
    }
}

/// Inline clipboard payload for the non-file formats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardPayload {
    Text(String),
    Html(String),
    Rtf(String),
    /// PNG bytes.
    Image(Vec<u8>),
}

/// Turns an HTML fragment into readable plain text for the unicode-text fallback.
///
/// The HTML itself stays on the HTML clipboard slot; this is only what Notepad and
/// other plain-text targets receive, so dumping the markup (with its indentation
/// spaces) must not happen.
pub fn html_to_plain(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    normalize_plain_text(&decode_basic_entities(&out))
}

/// Normalises clipboard text so paste targets do not show leftover Unicode spaces.
///
/// Browsers and Office frequently put U+00A0 (nbsp) between CJK characters and at
/// line wraps. Those show up as extra "space marks" in editors that display
/// whitespace. Zero-width characters are dropped entirely.
pub fn normalize_plain_text(s: &str) -> String {
    s.chars()
        .filter(|&c| !matches!(c, '\u{FEFF}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}'))
        .map(|c| match c {
            '\u{00A0}' | '\u{202F}' | '\u{2007}' | '\u{3000}' => ' ',
            c => c,
        })
        .collect()
}

fn decode_basic_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&#160;", " ")
        .replace("&#xA0;", " ")
        .replace("&#xa0;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
}

impl ClipboardPayload {
    pub const fn format(&self) -> ClipboardFormat {
        match self {
            Self::Text(_) => ClipboardFormat::Text,
            Self::Html(_) => ClipboardFormat::Html,
            Self::Rtf(_) => ClipboardFormat::Rtf,
            Self::Image(_) => ClipboardFormat::Image,
        }
    }

    pub fn byte_len(&self) -> usize {
        match self {
            Self::Text(s) | Self::Html(s) | Self::Rtf(s) => s.len(),
            Self::Image(b) => b.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> FileEntry {
        FileEntry {
            path: path.to_string(),
            size: 1,
            is_dir: false,
            modified: None,
        }
    }

    #[test]
    fn traversal_and_absolute_paths_are_rejected() {
        assert!(entry("docs/report.pdf").is_safe_relative_path());
        assert!(entry("a/b/c.txt").is_safe_relative_path());

        assert!(!entry("../secrets").is_safe_relative_path());
        assert!(!entry("docs/../../etc/passwd").is_safe_relative_path());
        assert!(!entry("/etc/passwd").is_safe_relative_path());
        assert!(!entry("C:\\Windows\\System32").is_safe_relative_path());
        assert!(!entry("\\\\server\\share").is_safe_relative_path());
        assert!(!entry("").is_safe_relative_path());
    }

    #[test]
    fn sanitising_drops_bad_entries_and_recomputes_size() {
        let mut offer = ClipboardOffer::new(1, ScreenId::new("mac"));
        offer.files = vec![
            FileEntry {
                path: "ok.txt".into(),
                size: 100,
                is_dir: false,
                modified: None,
            },
            FileEntry {
                path: "../evil".into(),
                size: 900,
                is_dir: false,
                modified: None,
            },
        ];
        offer.total_bytes = 1000;

        assert_eq!(offer.sanitise_files(), 1);
        assert_eq!(offer.files.len(), 1);
        assert_eq!(offer.total_bytes, 100, "size must exclude dropped entries");
    }

    #[test]
    fn best_match_prefers_the_richest_common_format() {
        let mut offer = ClipboardOffer::new(1, ScreenId::new("win"));
        offer.formats = vec![
            ClipboardFormat::Text,
            ClipboardFormat::Html,
            ClipboardFormat::Image,
        ];

        // Html outranks Text, so a target accepting both takes Html.
        assert_eq!(
            offer.best_match(&[ClipboardFormat::Text, ClipboardFormat::Html]),
            Some(ClipboardFormat::Html)
        );
        // Only text in common.
        assert_eq!(
            offer.best_match(&[ClipboardFormat::Text]),
            Some(ClipboardFormat::Text)
        );
        // Nothing in common.
        assert_eq!(offer.best_match(&[ClipboardFormat::Rtf]), None);
    }

    #[test]
    fn preferred_for_sync_takes_plain_text_over_html() {
        let mut offer = ClipboardOffer::new(1, ScreenId::new("win"));
        offer.formats = vec![ClipboardFormat::Text, ClipboardFormat::Html];
        let accepted = [
            ClipboardFormat::Files,
            ClipboardFormat::Image,
            ClipboardFormat::Html,
            ClipboardFormat::Rtf,
            ClipboardFormat::Text,
        ];
        assert_eq!(
            offer.preferred_for_sync(&accepted),
            Some(ClipboardFormat::Text)
        );
    }

    #[test]
    fn preferred_for_sync_still_takes_files_and_images_first() {
        let mut offer = ClipboardOffer::new(1, ScreenId::new("win"));
        offer.formats = vec![
            ClipboardFormat::Text,
            ClipboardFormat::Html,
            ClipboardFormat::Image,
        ];
        let accepted = [
            ClipboardFormat::Files,
            ClipboardFormat::Image,
            ClipboardFormat::Text,
        ];
        assert_eq!(
            offer.preferred_for_sync(&accepted),
            Some(ClipboardFormat::Image)
        );
    }

    #[test]
    fn html_to_plain_strips_markup_and_nbsp() {
        let html = "<p>你&nbsp;好</p>\n  <span>world</span>";
        let plain = html_to_plain(html);
        assert!(!plain.contains('<'));
        assert!(!plain.contains("&nbsp;"));
        assert!(plain.contains("你 好"));
        assert!(plain.contains("world"));
    }

    #[test]
    fn normalize_plain_text_turns_nbsp_into_a_regular_space() {
        let s = normalize_plain_text("hello\u{00A0}world\u{200B}!");
        assert_eq!(s, "hello world!");
    }

    #[test]
    fn only_files_stream_out_of_band() {
        assert!(!ClipboardFormat::Files.is_inline());
        assert!(ClipboardFormat::Text.is_inline());
        assert!(ClipboardFormat::Image.is_inline());
    }
}
