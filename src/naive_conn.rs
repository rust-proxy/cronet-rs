//! NaiveConn - a padded connection over Cronet's bidirectional stream.
//!
//! Maps to cronet-go's naive_conn.go. Wraps a BidirectionalConn with
//! the NaiveProxy padding protocol and provides the handshake logic.

use std::collections::HashMap;
use std::io::{Read, Write};

use crate::bidirectional::{BidirectionalConn, ReadHalf, StreamCancel, WriteHalf};
use crate::error::CronetError;
use crate::padding::PaddingManager;

pub(crate) enum Handshake {
    AwaitingHeaders,
    Accepted,
    Rejected(u16),
}

impl Handshake {
    pub(crate) fn resolve(
        &mut self,
        receive: impl FnOnce() -> Result<u16, CronetError>,
    ) -> Result<u16, CronetError> {
        let status = match *self {
            Self::Accepted => return Ok(200),
            Self::Rejected(status) => return Err(CronetError::BadStatus(status.to_string())),
            Self::AwaitingHeaders => receive()?,
        };
        if status == 200 {
            *self = Self::Accepted;
            log::debug!("handshake succeeded with status 200");
            Ok(status)
        } else {
            *self = Self::Rejected(status);
            Err(CronetError::BadStatus(status.to_string()))
        }
    }
}

pub(crate) fn response_status(headers: &HashMap<String, String>) -> Result<u16, CronetError> {
    headers
        .get(":status")
        .and_then(|status| status.parse().ok())
        .ok_or_else(|| CronetError::BadStatus("missing :status header".into()))
}

/// The NaiveConn interface: a TCP-like connection over Cronet with padding.
pub struct NaiveConn {
    inner: BidirectionalConn,
    padding: PaddingManager,
    handshake: Handshake,
}

impl NaiveConn {
    /// Cancel this CONNECT independently, including while another thread waits
    /// for its response headers. Keep the client engine alive until the handle is dropped.
    pub fn cancel_handle(&self) -> StreamCancel {
        self.inner.cancel_handle()
    }

    /// Split an authenticated tunnel into independently progressing I/O halves.
    /// Padding counters are directional, so each half retains its own state.
    /// Keep the client engine alive until both halves and the cancel handle
    /// have been dropped. Cancel the stream to wake an idle blocking reader.
    pub fn into_split(
        mut self,
    ) -> std::result::Result<(NaiveReadHalf, NaiveWriteHalf, StreamCancel), CronetError> {
        self.handshake()?;
        let Self { inner, padding, .. } = self;
        let (reader, writer, cancel) = inner.into_split();
        Ok((
            NaiveReadHalf {
                inner: reader,
                padding: padding.clone(),
            },
            NaiveWriteHalf {
                inner: writer,
                padding,
            },
            cancel,
        ))
    }
    pub fn new(inner: BidirectionalConn) -> Self {
        Self {
            inner,
            padding: PaddingManager::new(),
            handshake: Handshake::AwaitingHeaders,
        }
    }

    /// Perform the handshake by waiting for response headers.
    /// Returns 200 on acceptance. A rejection is cached for subsequent I/O.
    pub fn handshake(&mut self) -> std::result::Result<u16, CronetError> {
        self.handshake
            .resolve(|| response_status(&self.inner.wait_for_headers()?))
    }

    /// Generate a random padding header value (string form for HTTP headers).
    pub fn generate_padding_header() -> Vec<u8> {
        use rand::Rng;
        let mut rng = rand::thread_rng();
        let padding_len = rng.gen_range(30..62);
        let mut padding = vec![0u8; padding_len];
        let chars: &[u8] = b"!#$()+<>?@[]^`{}";
        for i in 0..16.min(padding_len) {
            padding[i] = chars[rng.gen_range(0..chars.len())];
        }
        for i in 16..padding_len {
            padding[i] = b'~';
        }
        padding
    }
}

/// The read direction of an authenticated Naive tunnel.
pub struct NaiveReadHalf {
    inner: ReadHalf,
    padding: PaddingManager,
}

/// The write direction of an authenticated Naive tunnel.
pub struct NaiveWriteHalf {
    inner: WriteHalf,
    padding: PaddingManager,
}

impl NaiveWriteHalf {
    /// Finish the request direction without canceling the response direction.
    /// Padding writes complete synchronously, so END_STREAM follows the last
    /// complete padding frame and must not itself be encoded as padding.
    pub fn shutdown(&mut self) -> std::io::Result<()> {
        self.inner.shutdown()
    }
}

impl Read for NaiveReadHalf {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.padding
            .read_with_padding(&mut self.inner, buf)
            .map(|r| r.0)
    }
}

impl Write for NaiveWriteHalf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.padding.write_with_padding(&mut self.inner, buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl Read for NaiveConn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.handshake().map_err(std::io::Error::other)?;
        self.padding
            .read_with_padding(&mut self.inner, buf)
            .map(|r| r.0)
    }
}

impl Write for NaiveConn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.handshake().map_err(std::io::Error::other)?;
        self.padding.write_with_padding(&mut self.inner, buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush();
        Ok(())
    }
}

// Dropping the inner connection cancels and destroys its native stream.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_header_wait_then_reuse_the_decision() {
        for status in [200, 407] {
            let mut handshake = Handshake::AwaitingHeaders;
            assert!(
                handshake
                    .resolve(|| Err(CronetError::ConnectionClosed))
                    .is_err()
            );
            let first = handshake.resolve(|| Ok(status));
            let cached = handshake.resolve(|| panic!("already received headers"));
            for result in [first, cached] {
                if status == 200 {
                    assert_eq!(result.unwrap(), 200);
                } else {
                    assert!(matches!(result, Err(CronetError::BadStatus(s)) if s == "407"));
                }
            }
        }
    }
}
