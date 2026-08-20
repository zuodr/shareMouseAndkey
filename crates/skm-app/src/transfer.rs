//! Streaming clipboard files between machines.
//!
//! Files are pulled one at a time. A single ordered stream keeps memory flat regardless
//! of selection size and makes progress reporting straightforward; on a LAN the link is
//! saturated by one transfer anyway.

use anyhow::{bail, Context};
use skm_core::clipboard::FileEntry;
use skm_core::proto::FILE_CHUNK_BYTES;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Reads one chunk of a file, returning the bytes and whether it was the last.
pub struct FileSource {
    file: tokio::fs::File,
    hasher: blake3::Hasher,
    remaining: u64,
}

impl FileSource {
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        let file = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("opening {} for transfer", path.display()))?;
        let remaining = file.metadata().await?.len();
        Ok(Self {
            file,
            hasher: blake3::Hasher::new(),
            remaining,
        })
    }

    /// Reads the next chunk. Returns `(data, digest_if_final)`.
    pub async fn next_chunk(&mut self) -> anyhow::Result<(Vec<u8>, Option<[u8; 32]>)> {
        let want = FILE_CHUNK_BYTES.min(self.remaining as usize).max(1);
        let mut buf = vec![0u8; want];

        let read = self.file.read(&mut buf).await?;
        buf.truncate(read);
        self.hasher.update(&buf);
        self.remaining = self.remaining.saturating_sub(read as u64);

        // A short read also ends the transfer: the file was truncated under us, and the
        // digest will not match on the far side, which is the correct outcome.
        let finished = read == 0 || self.remaining == 0;
        let digest = finished.then(|| *self.hasher.finalize().as_bytes());
        Ok((buf, digest))
    }
}

/// Accumulates an incoming file, verifying it before it becomes visible.
pub struct FileSink {
    /// Written to while the transfer is in flight, then renamed into place.
    temp_path: PathBuf,
    final_path: PathBuf,
    file: tokio::fs::File,
    hasher: blake3::Hasher,
    written: u64,
}

impl FileSink {
    pub async fn create(root: &Path, entry: &FileEntry) -> anyhow::Result<Self> {
        let final_path = safe_join(root, &entry.path)?;
        if let Some(parent) = final_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Written under a temporary name so a failed or cancelled transfer never leaves
        // a truncated file that looks complete.
        let temp_path = final_path.with_extension("skmpart");
        let file = tokio::fs::File::create(&temp_path)
            .await
            .with_context(|| format!("creating {}", temp_path.display()))?;

        Ok(Self {
            temp_path,
            final_path,
            file,
            hasher: blake3::Hasher::new(),
            written: 0,
        })
    }

    pub async fn write_chunk(&mut self, data: &[u8]) -> anyhow::Result<()> {
        self.file.write_all(data).await?;
        self.hasher.update(data);
        self.written += data.len() as u64;
        Ok(())
    }

    /// Verifies the digest and publishes the file under its real name.
    pub async fn finish(mut self, expected: [u8; 32]) -> anyhow::Result<PathBuf> {
        self.file.flush().await?;
        drop(self.file);

        let actual = *self.hasher.finalize().as_bytes();
        if actual != expected {
            // Corruption must not reach the user's clipboard as a valid-looking file.
            let _ = tokio::fs::remove_file(&self.temp_path).await;
            bail!(
                "checksum mismatch for {} after {} bytes",
                self.final_path.display(),
                self.written
            );
        }

        tokio::fs::rename(&self.temp_path, &self.final_path)
            .await
            .with_context(|| format!("publishing {}", self.final_path.display()))?;
        Ok(self.final_path)
    }
}

/// Joins a peer-supplied relative path onto a root, refusing anything that escapes it.
///
/// The path arrived over the network. Even between trusted machines, a malformed or
/// hostile entry must not be able to write outside the download directory.
pub fn safe_join(root: &Path, relative: &str) -> anyhow::Result<PathBuf> {
    let entry = FileEntry {
        path: relative.to_string(),
        size: 0,
        is_dir: false,
        modified: None,
    };
    if !entry.is_safe_relative_path() {
        bail!("refusing unsafe path from peer: {relative}");
    }

    let mut out = root.to_path_buf();
    for part in relative.split('/') {
        out.push(part);
    }

    // Belt and braces: confirm the assembled path is still inside the root, which also
    // catches anything the textual check might have missed.
    if !out.starts_with(root) {
        bail!("assembled path escaped the download directory: {relative}");
    }
    Ok(out)
}

/// Creates a fresh directory for one clipboard's worth of files.
pub async fn prepare_download_dir(base: &Path, seq: u64) -> anyhow::Result<PathBuf> {
    let dir = base.join(format!("clipboard-{seq}"));
    tokio::fs::create_dir_all(&dir)
        .await
        .with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// Default location for received files.
pub fn default_download_dir() -> PathBuf {
    std::env::temp_dir().join("skm-received")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn ordinary_relative_paths_join_under_the_root() {
        let root = Path::new("C:\\downloads");
        let joined = safe_join(root, "docs/report.pdf").unwrap();
        assert!(joined.starts_with(root));
        assert!(joined.ends_with("report.pdf"));
    }

    #[test]
    fn traversal_attempts_are_refused() {
        let root = Path::new("C:\\downloads");
        for hostile in [
            "../escape.txt",
            "docs/../../etc/passwd",
            "/absolute",
            "C:\\Windows\\System32\\evil.dll",
            "..\\backslash",
        ] {
            assert!(
                safe_join(root, hostile).is_err(),
                "path should have been refused: {hostile}"
            );
        }
    }

    #[tokio::test]
    async fn a_file_survives_the_round_trip_intact() {
        let root = temp_root("skm_transfer_ok");
        let source_path = root.join("source.bin");
        // Two and a bit chunks, so the multi-chunk path is exercised.
        let payload: Vec<u8> = (0..FILE_CHUNK_BYTES * 2 + 137)
            .map(|i| (i % 251) as u8)
            .collect();
        std::fs::write(&source_path, &payload).unwrap();

        let entry = FileEntry {
            path: "nested/copy.bin".into(),
            size: payload.len() as u64,
            is_dir: false,
            modified: None,
        };

        let mut src = FileSource::open(&source_path).await.unwrap();
        let mut sink = FileSink::create(&root, &entry).await.unwrap();

        let digest = loop {
            let (data, digest) = src.next_chunk().await.unwrap();
            sink.write_chunk(&data).await.unwrap();
            if let Some(d) = digest {
                break d;
            }
        };

        let published = sink.finish(digest).await.unwrap();
        assert_eq!(std::fs::read(&published).unwrap(), payload);
        // The temporary file must not be left behind.
        assert!(!published.with_extension("skmpart").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn a_corrupted_transfer_is_rejected_and_leaves_nothing() {
        let root = temp_root("skm_transfer_bad");
        let entry = FileEntry {
            path: "broken.bin".into(),
            size: 4,
            is_dir: false,
            modified: None,
        };

        let mut sink = FileSink::create(&root, &entry).await.unwrap();
        sink.write_chunk(b"data").await.unwrap();

        // Verify against a digest that does not match what was written.
        let result = sink.finish([0u8; 32]).await;
        assert!(result.is_err(), "corrupt data must not be published");
        assert!(
            !root.join("broken.bin").exists(),
            "no file may be published on checksum failure"
        );
        assert!(
            !root.join("broken.skmpart").exists(),
            "the partial file must be cleaned up"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn an_empty_file_transfers_and_terminates() {
        let root = temp_root("skm_transfer_empty");
        let source_path = root.join("empty.bin");
        std::fs::write(&source_path, b"").unwrap();

        let mut src = FileSource::open(&source_path).await.unwrap();
        let (data, digest) = src.next_chunk().await.unwrap();

        assert!(data.is_empty());
        assert!(digest.is_some(), "an empty file must finish on the first read");

        std::fs::remove_dir_all(&root).ok();
    }
}
