//! Clipboard and file-transfer behaviour shared by both roles.
//!
//! Clipboard sharing is symmetric - a server and a client run identical logic - so it
//! lives here rather than being written twice.

use crate::clipboard_sync::{ClipboardSync, PollOutcome};
use crate::transfer::{self, FileSink, FileSource};
use anyhow::Context;
use skm_core::clipboard::{ClipboardFormat, ClipboardOffer, ClipboardPayload};
use skm_core::proto::{TransferId, MAX_INLINE_PAYLOAD_BYTES};
use skm_core::Message;
use skm_platform::ClipboardBackend;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Formats this build can apply to a local clipboard.
const ACCEPTED_FORMATS: &[ClipboardFormat] = &[
    ClipboardFormat::Files,
    ClipboardFormat::Image,
    ClipboardFormat::Html,
    ClipboardFormat::Rtf,
    ClipboardFormat::Text,
];

type SharedClipboard = Arc<Mutex<Box<dyn ClipboardBackend>>>;

/// An in-flight pull of one clipboard's files.
struct ActiveTransfer {
    offer: ClipboardOffer,
    dir: PathBuf,
    /// Indices into `offer.files` that still need fetching, in order.
    queue: Vec<u32>,
    position: usize,
    sink: Option<FileSink>,
    received: Vec<PathBuf>,
    id: TransferId,
    bytes_received: u64,
    last_progress_log: u64,
}

pub struct ClipboardSession {
    clipboard: SharedClipboard,
    sync: ClipboardSync,
    download_base: PathBuf,
    active: Option<ActiveTransfer>,
    next_transfer_id: u64,
    /// Files the peer offered and may request from us, by generation.
    served: Option<(u64, Vec<PathBuf>)>,
    /// The file currently being sent to the peer.
    outgoing: Option<(TransferId, FileSource)>,
}

impl ClipboardSession {
    pub async fn new(
        clipboard: Box<dyn ClipboardBackend>,
        download_base: PathBuf,
    ) -> anyhow::Result<Self> {
        let mut clipboard = clipboard;
        let initial = clipboard.change_count().unwrap_or(0);
        Ok(Self {
            clipboard: Arc::new(Mutex::new(clipboard)),
            sync: ClipboardSync::new(initial),
            download_base,
            active: None,
            next_transfer_id: 1,
            served: None,
            outgoing: None,
        })
    }

    /// Polls the local clipboard, returning announcements when the user copied
    /// something.
    ///
    /// The platform call runs on a blocking thread: opening the clipboard retries while
    /// another application holds it, which must never stall the input path.
    pub async fn poll_local(&mut self) -> anyhow::Result<Vec<Message>> {
        let mut out = Vec::new();
        if !crate::live::share_files() {
            if let Some(active) = self.active.take() {
                out.push(Message::FileCancel {
                    transfer: active.id,
                });
                crate::logbuf::note("文件同步已关闭，已取消接收");
            }
            self.outgoing = None;
            self.served = None;
        }

        let clipboard = Arc::clone(&self.clipboard);
        let change = tokio::task::spawn_blocking(move || {
            let mut guard = clipboard.blocking_lock();
            guard.change_count()
        })
        .await?
        .unwrap_or(0);

        let PollOutcome::Changed { seq } = self.sync.poll(change) else {
            return Ok(out);
        };

        let include_files = crate::live::share_files();
        let clipboard = Arc::clone(&self.clipboard);
        let offer = tokio::task::spawn_blocking(move || {
            let mut guard = clipboard.blocking_lock();
            guard.current_offer(seq, include_files)
        })
        .await?;

        let Ok(Some(offer)) = offer else {
            return Ok(out);
        };

        // Remember the absolute paths so the peer can pull them; the offer itself only
        // carries relative paths.
        if include_files && offer.has(ClipboardFormat::Files) {
            let clipboard = Arc::clone(&self.clipboard);
            let paths = tokio::task::spawn_blocking(move || {
                let mut guard = clipboard.blocking_lock();
                guard.read_file_paths()
            })
            .await?
            .unwrap_or_default();
            self.served = Some((seq, paths));
        }

        tracing::info!(
            seq,
            formats = ?offer.formats,
            files = offer.files.len(),
            "local clipboard changed, announcing"
        );
        if offer.has(ClipboardFormat::Image) {
            crate::logbuf::note("已捕获剪贴板图片，正在同步到对面…");
        }
        out.push(Message::ClipboardOffer(offer));
        Ok(out)
    }

    /// Handles a clipboard or file message from the peer, returning replies to send.
    pub async fn handle(&mut self, msg: Message) -> anyhow::Result<Vec<Message>> {
        match msg {
            Message::ClipboardOffer(offer) => self.on_offer(offer).await,
            Message::ClipboardRequest { seq, format } => self.on_request(seq, format).await,
            Message::ClipboardData { seq, payload } => self.on_data(seq, payload).await,
            Message::FileRequest {
                transfer,
                seq,
                index,
            } => self.on_file_request(transfer, seq, index).await,
            Message::FileChunk {
                transfer,
                data,
                last,
                ..
            } => self.on_file_chunk(transfer, data, last).await,
            Message::FileError { transfer, reason } => {
                tracing::warn!(?transfer, reason, "peer reported a file error");
                self.active = None;
                Ok(Vec::new())
            }
            Message::FileCancel { transfer } => {
                if self.active.as_ref().is_some_and(|a| a.id == transfer) {
                    self.active = None;
                    crate::logbuf::note("对面取消了文件传输");
                }
                if self.outgoing.as_ref().is_some_and(|(id, _)| *id == transfer) {
                    self.outgoing = None;
                }
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }

    async fn on_offer(&mut self, mut offer: ClipboardOffer) -> anyhow::Result<Vec<Message>> {
        if !self.sync.should_accept(&offer) {
            tracing::debug!(seq = offer.seq, "ignoring stale clipboard offer");
            return Ok(Vec::new());
        }

        let removed = offer.sanitise_files();
        if removed > 0 {
            tracing::warn!(removed, "dropped unsafe file paths from peer offer");
        }
        self.sync.mark_accepted(offer.seq);

        if !crate::live::share_files() {
            offer.formats.retain(|f| *f != ClipboardFormat::Files);
            offer.files.clear();
            offer.total_bytes = 0;
        }

        let Some(best) = offer.preferred_for_sync(ACCEPTED_FORMATS) else {
            return Ok(Vec::new());
        };

        if best == ClipboardFormat::Files {
            return self.begin_file_pull(offer).await;
        }

        Ok(vec![Message::ClipboardRequest {
            seq: offer.seq,
            format: best,
        }])
    }

    async fn on_request(
        &mut self,
        seq: u64,
        format: ClipboardFormat,
    ) -> anyhow::Result<Vec<Message>> {
        // Only serve the generation currently on our clipboard; an old request would
        // otherwise return whatever replaced it.
        if seq != self.sync.local_seq() {
            tracing::debug!(seq, current = self.sync.local_seq(), "declining stale request");
            return Ok(Vec::new());
        }

        let clipboard = Arc::clone(&self.clipboard);
        let payload = tokio::task::spawn_blocking(move || {
            let mut guard = clipboard.blocking_lock();
            guard.read(format)
        })
        .await?;

        match payload {
            Ok(payload) => {
                if payload.byte_len() > MAX_INLINE_PAYLOAD_BYTES {
                    tracing::warn!(
                        bytes = payload.byte_len(),
                        limit = MAX_INLINE_PAYLOAD_BYTES,
                        ?format,
                        "clipboard payload is too large to send in one frame"
                    );
                    crate::logbuf::note(&format!(
                        "剪贴板内容太大（{}），超过 {} 上限，已跳过。文件请用资源管理器复制，不要当图片粘贴。",
                        format_bytes(payload.byte_len() as u64),
                        format_bytes(MAX_INLINE_PAYLOAD_BYTES as u64),
                    ));
                    return Ok(Vec::new());
                }
                Ok(vec![Message::ClipboardData { seq, payload }])
            }
            Err(e) => {
                tracing::warn!(error = %e, ?format, "could not read local clipboard");
                if format == ClipboardFormat::Image {
                    crate::logbuf::note(&format!("读取剪贴板图片失败：{e}"));
                }
                Ok(Vec::new())
            }
        }
    }

    async fn on_data(&mut self, seq: u64, payload: ClipboardPayload) -> anyhow::Result<Vec<Message>> {
        let bytes = payload.byte_len();
        let is_image = matches!(payload, ClipboardPayload::Image(_));
        let clipboard = Arc::clone(&self.clipboard);
        let change = tokio::task::spawn_blocking(move || {
            let mut guard = clipboard.blocking_lock();
            guard.write(&payload)?;
            guard.change_count()
        })
        .await?;

        match change {
            Ok(count) => {
                // Recording our own write is what stops the two machines echoing this
                // clipboard back and forth indefinitely.
                self.sync.note_local_write(count);
                tracing::info!(seq, bytes, "applied remote clipboard");
                if is_image {
                    crate::logbuf::note("已同步图片到本机剪贴板，可直接粘贴。");
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not write local clipboard");
                crate::logbuf::note(&format!("写入剪贴板失败：{e}"));
            }
        }
        Ok(Vec::new())
    }

    async fn begin_file_pull(&mut self, offer: ClipboardOffer) -> anyhow::Result<Vec<Message>> {
        let dir = transfer::prepare_download_dir(&self.download_base, offer.seq).await?;

        // Directories carry no payload; create them up front so empty ones survive.
        for entry in offer.files.iter().filter(|f| f.is_dir) {
            if let Ok(path) = transfer::safe_join(&dir, &entry.path) {
                let _ = tokio::fs::create_dir_all(&path).await;
            }
        }

        let queue: Vec<u32> = offer
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.is_dir)
            .map(|(i, _)| i as u32)
            .collect();

        let id = TransferId(self.next_transfer_id);
        self.next_transfer_id += 1;

        tracing::info!(
            files = queue.len(),
            bytes = offer.total_bytes,
            dir = %dir.display(),
            "pulling clipboard files"
        );
        crate::logbuf::note(&format!(
            "开始接收文件：{} 个，共 {}",
            queue.len(),
            format_bytes(offer.total_bytes)
        ));

        if queue.is_empty() {
            // A selection of empty directories: publish immediately.
            let paths = collect_roots(&offer, &dir);
            self.publish_files(paths).await?;
            return Ok(Vec::new());
        }

        let first = queue[0];
        let seq = offer.seq;
        self.active = Some(ActiveTransfer {
            offer,
            dir,
            queue,
            position: 0,
            sink: None,
            received: Vec::new(),
            id,
            bytes_received: 0,
            last_progress_log: 0,
        });

        Ok(vec![Message::FileRequest {
            transfer: id,
            seq,
            index: first,
        }])
    }

    async fn on_file_request(
        &mut self,
        transfer: TransferId,
        seq: u64,
        index: u32,
    ) -> anyhow::Result<Vec<Message>> {
        if !crate::live::share_files() {
            return Ok(vec![Message::FileError {
                transfer,
                reason: "file sharing is disabled".into(),
            }]);
        }
        let Some((served_seq, paths)) = &self.served else {
            return Ok(vec![Message::FileError {
                transfer,
                reason: "no files are being served".into(),
            }]);
        };
        if *served_seq != seq {
            return Ok(vec![Message::FileError {
                transfer,
                reason: "requested clipboard generation is no longer current".into(),
            }]);
        }

        // Resolve the requested index against the same expansion the offer described.
        let Some(path) = resolve_served_path(paths, index) else {
            return Ok(vec![Message::FileError {
                transfer,
                reason: format!("no file at index {index}"),
            }]);
        };

        match FileSource::open(&path).await {
            Ok(source) => {
                self.outgoing = Some((transfer, source));
                self.pump_outgoing().await
            }
            Err(e) => Ok(vec![Message::FileError {
                transfer,
                reason: format!("{e:#}"),
            }]),
        }
    }

    /// Emits the next chunk of the file currently being sent.
    pub async fn pump_outgoing(&mut self) -> anyhow::Result<Vec<Message>> {
        if !crate::live::share_files() {
            self.outgoing = None;
            return Ok(Vec::new());
        }
        let Some((id, source)) = self.outgoing.as_mut() else {
            return Ok(Vec::new());
        };
        let id = *id;

        let (data, digest) = source.next_chunk().await?;
        let offset = 0; // Chunks are strictly sequential, so the receiver appends.
        if digest.is_some() {
            self.outgoing = None;
        }
        Ok(vec![Message::FileChunk {
            transfer: id,
            offset,
            data,
            last: digest,
        }])
    }

    pub fn has_outgoing(&self) -> bool {
        self.outgoing.is_some()
    }

    async fn on_file_chunk(
        &mut self,
        transfer: TransferId,
        data: Vec<u8>,
        last: Option<[u8; 32]>,
    ) -> anyhow::Result<Vec<Message>> {
        if !crate::live::share_files() {
            self.active = None;
            return Ok(Vec::new());
        }
        let Some(active) = self.active.as_mut() else {
            return Ok(Vec::new());
        };
        if active.id != transfer {
            return Ok(Vec::new());
        }

        if active.sink.is_none() {
            let index = active.queue[active.position] as usize;
            let entry = &active.offer.files[index];
            active.sink = Some(FileSink::create(&active.dir, entry).await?);
        }

        if let Some(sink) = active.sink.as_mut() {
            sink.write_chunk(&data).await?;
        }
        active.bytes_received += data.len() as u64;
        if active.bytes_received.saturating_sub(active.last_progress_log) >= 8 * 1024 * 1024 {
            crate::logbuf::note(&format!(
                "正在接收文件…已收到 {}",
                format_bytes(active.bytes_received)
            ));
            active.last_progress_log = active.bytes_received;
        }

        let Some(digest) = last else {
            return Ok(Vec::new());
        };

        let sink = active.sink.take().expect("sink exists after writing");
        let path = sink
            .finish(digest)
            .await
            .context("verifying a received file")?;
        active.received.push(path);

        active.position += 1;
        if active.position < active.queue.len() {
            let next = active.queue[active.position];
            let seq = active.offer.seq;
            return Ok(vec![Message::FileRequest {
                transfer,
                seq,
                index: next,
            }]);
        }

        // Every file arrived: publish the selection to the local clipboard.
        let active = self.active.take().expect("active transfer");
        let roots = collect_roots(&active.offer, &active.dir);
        let published = if roots.is_empty() { active.received } else { roots };

        tracing::info!(count = published.len(), "clipboard files ready to paste");
        crate::logbuf::note(&format!(
            "文件已就绪，可以粘贴（{}）",
            format_bytes(active.offer.total_bytes)
        ));
        self.publish_files(published).await?;
        Ok(Vec::new())
    }

    async fn publish_files(&mut self, paths: Vec<PathBuf>) -> anyhow::Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let clipboard = Arc::clone(&self.clipboard);
        let change = tokio::task::spawn_blocking(move || {
            let mut guard = clipboard.blocking_lock();
            guard.write_files(&paths)?;
            guard.change_count()
        })
        .await?;

        match change {
            Ok(count) => self.sync.note_local_write(count),
            Err(e) => tracing::warn!(error = %e, "could not place files on the clipboard"),
        }
        Ok(())
    }
}

/// The top-level items of a selection, which are what belong on the clipboard.
///
/// Pasting should reproduce the folder the user copied, not its flattened contents.
fn collect_roots(offer: &ClipboardOffer, dir: &std::path::Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for entry in &offer.files {
        let top = entry.path.split('/').next().unwrap_or(&entry.path);
        let candidate = dir.join(top);
        if !roots.contains(&candidate) {
            roots.push(candidate);
        }
    }
    roots
}

fn format_bytes(n: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    if n as f64 >= GB {
        format!("{:.1} GB", n as f64 / GB)
    } else if n as f64 >= MB {
        format!("{:.1} MB", n as f64 / MB)
    } else if n >= 1024 {
        format!("{:.0} KB", n as f64 / KB)
    } else {
        format!("{n} B")
    }
}

/// Maps an offer index back onto one of the absolute paths being served.
///
/// The offer expands directories, so index `n` refers to the `n`th *file* in the same
/// depth-first order both sides derive from the selection.
fn resolve_served_path(paths: &[PathBuf], index: u32) -> Option<PathBuf> {
    let mut files = Vec::new();
    for root in paths {
        collect_files(root, &mut files);
    }
    files.get(index as usize).cloned()
}

fn collect_files(path: &std::path::Path, out: &mut Vec<PathBuf>) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.is_dir() {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        let mut children: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        // Sorted so both machines walk the tree in the same order.
        children.sort();
        for child in children {
            collect_files(&child, out);
        }
    } else {
        out.push(path.to_path_buf());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skm_core::screen::ScreenId;

    #[test]
    fn roots_collapse_a_folder_into_one_clipboard_entry() {
        let mut offer = ClipboardOffer::new(1, ScreenId::new("peer"));
        offer.files = vec![
            skm_core::FileEntry {
                path: "project".into(),
                size: 0,
                is_dir: true,
                modified: None,
            },
            skm_core::FileEntry {
                path: "project/a.txt".into(),
                size: 1,
                is_dir: false,
                modified: None,
            },
            skm_core::FileEntry {
                path: "project/sub/b.txt".into(),
                size: 1,
                is_dir: false,
                modified: None,
            },
        ];

        let roots = collect_roots(&offer, std::path::Path::new("/downloads"));
        assert_eq!(roots.len(), 1, "the folder must paste as a single item");
        assert!(roots[0].ends_with("project"));
    }

    #[test]
    fn separate_selections_stay_separate() {
        let mut offer = ClipboardOffer::new(1, ScreenId::new("peer"));
        offer.files = vec![
            skm_core::FileEntry {
                path: "a.txt".into(),
                size: 1,
                is_dir: false,
                modified: None,
            },
            skm_core::FileEntry {
                path: "b.txt".into(),
                size: 1,
                is_dir: false,
                modified: None,
            },
        ];
        assert_eq!(collect_roots(&offer, std::path::Path::new("/d")).len(), 2);
    }

    #[test]
    fn served_paths_are_walked_depth_first_and_sorted() {
        let root = std::env::temp_dir().join("skm_session_order");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), b"1").unwrap();
        std::fs::write(root.join("sub").join("b.txt"), b"2").unwrap();

        let mut files = Vec::new();
        collect_files(&root, &mut files);

        assert_eq!(files.len(), 2);
        // Deterministic ordering is what lets both machines agree on indices.
        assert!(files[0].ends_with("a.txt"));
        assert!(files[1].ends_with("b.txt"));

        std::fs::remove_dir_all(&root).ok();
    }
}
