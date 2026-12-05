//! Traffic padding protocol for NaiveProxy.
//!
//! Maps to cronet-go's naive_conn.go padding logic. Adds random padding to
//! the first 8 chunks to obfuscate traffic patterns.

use std::io::{Read, Write};

const PADDING_COUNT: usize = 8;
const MAX_PADDING_CHUNK_SIZE: usize = 65535;

#[derive(Clone, Debug)]
enum ReadPhase {
    Header {
        header: [u8; 3],
        filled: usize,
        frames_left: usize,
    },
    Payload {
        remaining: usize,
        padding: usize,
        frames_left: usize,
    },
    Padding {
        remaining: usize,
        frames_left: usize,
    },
    Plain,
}

impl ReadPhase {
    fn next_frame(frames_left: usize) -> Self {
        if frames_left == 0 {
            Self::Plain
        } else {
            Self::Header {
                header: [0; 3],
                filled: 0,
                frames_left,
            }
        }
    }

    fn after_payload(padding: usize, frames_left: usize) -> Self {
        if padding == 0 {
            Self::next_frame(frames_left)
        } else {
            Self::Padding {
                remaining: padding,
                frames_left,
            }
        }
    }
}

#[derive(Clone, Debug)]
enum WritePhase {
    Framed { frames_left: usize },
    Plain,
}

/// Manages padding for a NaiveProxy connection.
#[derive(Clone, Debug)]
pub struct PaddingManager {
    read: ReadPhase,
    write: WritePhase,
}

impl PaddingManager {
    pub fn new() -> Self {
        Self {
            read: ReadPhase::next_frame(PADDING_COUNT),
            write: WritePhase::Framed {
                frames_left: PADDING_COUNT,
            },
        }
    }

    /// Read data with padding stripping.
    /// Padding-only frames are skipped. EOF is clean only between complete
    /// frames; truncated frames and transport errors are propagated.
    pub fn read_with_padding<R: Read>(
        &mut self,
        reader: &mut R,
        buffer: &mut [u8],
    ) -> std::io::Result<(usize, bool)> {
        if buffer.is_empty() {
            return Ok((0, false));
        }
        let mut had_frame = false;
        loop {
            match &mut self.read {
                ReadPhase::Header {
                    header,
                    filled,
                    frames_left,
                } => {
                    match reader.read(&mut header[*filled..]) {
                        Ok(0) if *filled == 0 => return Ok((0, had_frame)),
                        Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                        Ok(n) => *filled += n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                    if *filled == header.len() {
                        let remaining = u16::from_be_bytes([header[0], header[1]]) as usize;
                        let padding = header[2] as usize;
                        let frames_left = *frames_left - 1;
                        had_frame = true;
                        self.read = if remaining == 0 {
                            ReadPhase::after_payload(padding, frames_left)
                        } else {
                            ReadPhase::Payload {
                                remaining,
                                padding,
                                frames_left,
                            }
                        };
                    }
                }
                ReadPhase::Payload {
                    remaining,
                    padding,
                    frames_left,
                } => {
                    let end = (*remaining).min(buffer.len());
                    let n = reader.read(&mut buffer[..end])?;
                    if n == 0 {
                        return Err(std::io::ErrorKind::UnexpectedEof.into());
                    }
                    *remaining -= n;
                    if *remaining == 0 {
                        self.read = ReadPhase::after_payload(*padding, *frames_left);
                    }
                    return Ok((n, had_frame));
                }
                ReadPhase::Padding {
                    remaining,
                    frames_left,
                } => {
                    let mut discard = [0; 255];
                    match reader.read(&mut discard[..*remaining]) {
                        Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                        Ok(n) => *remaining -= n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                    if *remaining == 0 {
                        self.read = ReadPhase::next_frame(*frames_left);
                    }
                }
                ReadPhase::Plain => return reader.read(buffer).map(|n| (n, had_frame)),
            }
        }
    }

    /// Write data with padding.
    pub fn write_with_padding<W: Write>(
        &mut self,
        writer: &mut W,
        data: &[u8],
    ) -> std::io::Result<usize> {
        let len = data.len();

        if let WritePhase::Framed { .. } = self.write {
            if len > MAX_PADDING_CHUNK_SIZE {
                return self.write_chunked(writer, data);
            }

            let mut packet = Vec::new();
            self.encode_chunk(data, &mut packet);
            writer.write_all(&packet)?;
            self.commit_chunk();
            return Ok(len);
        }

        writer.write_all(data)?;
        Ok(len)
    }

    /// Write large data by chunking.
    fn write_chunked<W: Write>(&mut self, writer: &mut W, data: &[u8]) -> std::io::Result<usize> {
        let mut written = 0;
        let mut remaining = data;

        while !remaining.is_empty() {
            let chunk_end = MAX_PADDING_CHUNK_SIZE.min(remaining.len());
            let chunk = &remaining[..chunk_end];
            remaining = &remaining[chunk_end..];

            let n = self.write_with_padding(writer, chunk)?;
            written += n;
        }

        Ok(written)
    }

    pub(crate) fn encode_chunk(&self, data: &[u8], packet: &mut Vec<u8>) {
        use rand::Rng;
        packet.clear();
        if self.writer_replaceable() {
            packet.extend_from_slice(data);
            return;
        }
        debug_assert!(data.len() <= MAX_PADDING_CHUNK_SIZE);
        let padding = rand::thread_rng().gen_range(0..256);
        packet.reserve(3 + data.len() + padding);
        packet.extend_from_slice(&(data.len() as u16).to_be_bytes());
        packet.push(padding as u8);
        packet.extend_from_slice(data);
        packet.resize(packet.len() + padding, 0);
    }

    pub(crate) fn commit_chunk(&mut self) {
        if let WritePhase::Framed { frames_left } = self.write {
            self.write = if frames_left == 1 {
                WritePhase::Plain
            } else {
                WritePhase::Framed {
                    frames_left: frames_left - 1,
                }
            };
        }
    }

    pub fn reader_replaceable(&self) -> bool {
        matches!(self.read, ReadPhase::Plain)
    }

    pub fn writer_replaceable(&self) -> bool {
        matches!(self.write, WritePhase::Plain)
    }

    pub fn front_headroom(&self) -> usize {
        if !self.writer_replaceable() { 3 } else { 0 }
    }

    pub fn rear_headroom(&self) -> usize {
        if !self.writer_replaceable() { 255 } else { 0 }
    }

    pub fn writer_mtu(&self) -> usize {
        if !self.writer_replaceable() {
            MAX_PADDING_CHUNK_SIZE
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_padding_roundtrip() {
        let data = b"Hello, NaiveProxy!";

        // Write with padding
        let mut padded_buf = Vec::new();
        {
            let mut cursor = Cursor::new(&mut padded_buf);
            let mut pm = PaddingManager::new();
            pm.write_with_padding(&mut cursor, data).unwrap();
        }

        // Read back with padding stripping
        let mut out = vec![0u8; 128];
        let mut pm2 = PaddingManager::new();
        let mut reader = Cursor::new(&padded_buf);
        let (n, _) = pm2.read_with_padding(&mut reader, &mut out).unwrap();
        assert_eq!(&out[..n], data);
    }

    #[test]
    fn test_padding_multiple_writes() {
        let data = b"Hello, NaiveProxy!";

        let mut padded_buf = Vec::new();

        // Write multiple times with padding (only first PADDING_COUNT get framed)
        {
            let mut cursor = Cursor::new(&mut padded_buf);
            let mut pm = PaddingManager::new();
            for _ in 0..PADDING_COUNT {
                pm.write_with_padding(&mut cursor, data).unwrap();
            }
        }

        // Read back
        let mut out = vec![0u8; 128];
        let mut pm2 = PaddingManager::new();
        let mut reader = Cursor::new(&padded_buf);
        for _ in 0..PADDING_COUNT {
            let (n, _) = pm2.read_with_padding(&mut reader, &mut out).unwrap();
            assert_eq!(&out[..n], data);
        }
    }
}
