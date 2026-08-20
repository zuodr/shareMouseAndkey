//! Length-prefixed message framing over any byte stream.
//!
//! Frames are `[u32 big-endian length][postcard payload]`. The reader and writer are
//! separate types so a connection can be split and driven concurrently: input must keep
//! flowing towards a client while a clipboard payload streams back the other way.

use skm_core::proto::MAX_FRAME_BYTES;
use skm_core::Message;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::Error;

const LENGTH_BYTES: usize = 4;

pub struct FrameReader<R> {
    inner: R,
    /// Reused across reads so steady-state traffic performs no allocation.
    buf: Vec<u8>,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(2048),
        }
    }

    /// Reads exactly one message, or returns [`Error::PeerClosed`] at a clean end of
    /// stream.
    pub async fn read_message(&mut self) -> Result<Message, Error> {
        let mut len_bytes = [0u8; LENGTH_BYTES];
        match self.inner.read_exact(&mut len_bytes).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(Error::PeerClosed)
            }
            Err(e) => return Err(Error::Io(e)),
        }

        let len = u32::from_be_bytes(len_bytes) as usize;
        if len == 0 {
            return Err(Error::MalformedFrame("zero-length frame".into()));
        }
        // Checked before allocating: an attacker must not be able to make us reserve
        // gigabytes by sending a four-byte header.
        if len > MAX_FRAME_BYTES {
            return Err(Error::FrameTooLarge {
                len,
                max: MAX_FRAME_BYTES,
            });
        }

        self.buf.clear();
        self.buf.resize(len, 0);
        self.inner
            .read_exact(&mut self.buf)
            .await
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => Error::PeerClosed,
                _ => Error::Io(e),
            })?;

        Message::decode(&self.buf).map_err(Error::Core)
    }

    pub fn into_inner(self) -> R {
        self.inner
    }
}

pub struct FrameWriter<W> {
    inner: W,
    buf: Vec<u8>,
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(2048),
        }
    }

    /// Writes one message as a single frame.
    ///
    /// The header and payload go out in one `write_all` because a partial write of the
    /// length prefix followed by a cancelled future would desynchronise the stream
    /// permanently.
    pub async fn write_message(&mut self, msg: &Message) -> Result<(), Error> {
        let payload = msg.encode().map_err(Error::Core)?;
        if payload.len() > MAX_FRAME_BYTES {
            return Err(Error::FrameTooLarge {
                len: payload.len(),
                max: MAX_FRAME_BYTES,
            });
        }

        self.buf.clear();
        self.buf
            .reserve(LENGTH_BYTES + payload.len());
        self.buf
            .extend_from_slice(&(payload.len() as u32).to_be_bytes());
        self.buf.extend_from_slice(&payload);

        self.inner.write_all(&self.buf).await.map_err(Error::Io)?;
        Ok(())
    }

    /// Flushes buffered bytes. Called after a burst; individual input events rely on
    /// `TCP_NODELAY` rather than explicit flushing to keep latency down.
    pub async fn flush(&mut self) -> Result<(), Error> {
        self.inner.flush().await.map_err(Error::Io)
    }

    pub fn into_inner(self) -> W {
        self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skm_core::event::InputEvent;
    use skm_core::keycode::{key, Modifiers};

    /// Round-trips messages through an in-memory duplex pipe.
    async fn round_trip(messages: Vec<Message>) -> Vec<Message> {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let expected = messages.len();

        let writer_task = tokio::spawn(async move {
            let mut w = FrameWriter::new(client);
            for m in &messages {
                w.write_message(m).await.unwrap();
            }
            w.flush().await.unwrap();
            // Dropping the writer closes the pipe, ending the reader loop.
        });

        let mut r = FrameReader::new(server);
        let mut got = Vec::new();
        for _ in 0..expected {
            got.push(r.read_message().await.unwrap());
        }
        writer_task.await.unwrap();
        got
    }

    #[tokio::test]
    async fn messages_survive_the_round_trip_in_order() {
        let sent = vec![
            Message::Input(InputEvent::MouseMove { dx: 5, dy: -3 }),
            Message::Input(InputEvent::Key {
                code: key::V,
                pressed: true,
                repeat: false,
                mods: Modifiers::LEFT_CTRL,
            }),
            Message::ReleaseAll,
            Message::Ping { nonce: 42 },
        ];
        assert_eq!(round_trip(sent.clone()).await, sent);
    }

    #[tokio::test]
    async fn a_clean_close_reports_peer_closed() {
        let (client, server) = tokio::io::duplex(1024);
        drop(client);

        let mut r = FrameReader::new(server);
        assert!(matches!(r.read_message().await, Err(Error::PeerClosed)));
    }

    #[tokio::test]
    async fn an_oversized_header_is_rejected_before_allocating() {
        let (mut client, server) = tokio::io::duplex(1024);
        // Claim a 4 GB payload without sending any of it.
        client.write_all(&u32::MAX.to_be_bytes()).await.unwrap();

        let mut r = FrameReader::new(server);
        match r.read_message().await {
            Err(Error::FrameTooLarge { len, .. }) => assert_eq!(len, u32::MAX as usize),
            other => panic!("expected a size rejection, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_truncated_payload_does_not_yield_a_message() {
        let (mut client, server) = tokio::io::duplex(1024);
        client.write_all(&100u32.to_be_bytes()).await.unwrap();
        client.write_all(b"only a few bytes").await.unwrap();
        drop(client);

        let mut r = FrameReader::new(server);
        assert!(r.read_message().await.is_err());
    }

    #[tokio::test]
    async fn zero_length_frames_are_rejected() {
        let (mut client, server) = tokio::io::duplex(1024);
        client.write_all(&0u32.to_be_bytes()).await.unwrap();

        let mut r = FrameReader::new(server);
        assert!(matches!(
            r.read_message().await,
            Err(Error::MalformedFrame(_))
        ));
    }
}
