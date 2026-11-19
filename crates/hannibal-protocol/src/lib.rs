//! Wire protocol between the hannibal host and `hannibal-pty-shim`.
//!
//! WSL containers (through MXC) only give a process plain stdin/stdout pipes, so the
//! host multiplexes keyboard input and terminal-size changes onto the shim's stdin as
//! frames:
//!
//! ```text
//! [kind: u8][len: u32 little-endian][payload: len bytes]
//! ```
//!
//! The shim's stdout is the raw pseudo-terminal output (no framing) and its exit code is
//! the child's exit code (`128 + signal` when the child was killed by a signal).

use std::fmt;
use std::io::{self, Read, Write};

/// Largest payload a single frame may carry.
pub const MAX_PAYLOAD: usize = 64 * 1024;

/// Size of the fixed frame header.
pub const HEADER_LEN: usize = 5;

const KIND_DATA: u8 = 0;
const KIND_RESIZE: u8 = 1;
const KIND_EOF: u8 = 2;

/// A host → shim message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// Bytes to write to the terminal's input (keystrokes, pastes).
    Data(Vec<u8>),
    /// The host terminal changed size.
    Resize { cols: u16, rows: u16 },
    /// No more input: the shim sends the terminal's EOF character (normally `^D`) and
    /// stops reading. Closing the stream without this frame hangs up the session instead.
    Eof,
}

impl Frame {
    /// Appends the encoded frame to `out`.
    ///
    /// # Panics
    /// If a `Data` payload is larger than [`MAX_PAYLOAD`]; use [`data_frames`] to split input.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Frame::Data(bytes) => {
                assert!(bytes.len() <= MAX_PAYLOAD, "data frame exceeds MAX_PAYLOAD");
                push_header(out, KIND_DATA, bytes.len());
                out.extend_from_slice(bytes);
            }
            Frame::Resize { cols, rows } => {
                push_header(out, KIND_RESIZE, 4);
                out.extend_from_slice(&cols.to_le_bytes());
                out.extend_from_slice(&rows.to_le_bytes());
            }
            Frame::Eof => push_header(out, KIND_EOF, 0),
        }
    }

    /// Encodes the frame into a new buffer.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    /// Writes the encoded frame to `w` (not flushed).
    pub fn write_to<W: Write + ?Sized>(&self, w: &mut W) -> io::Result<()> {
        w.write_all(&self.encode())
    }
}

/// Splits arbitrary input into `Data` frames no larger than [`MAX_PAYLOAD`].
pub fn data_frames(bytes: &[u8]) -> impl Iterator<Item = Frame> + '_ {
    bytes.chunks(MAX_PAYLOAD).map(|c| Frame::Data(c.to_vec()))
}

fn push_header(out: &mut Vec<u8>, kind: u8, len: usize) {
    out.push(kind);
    out.extend_from_slice(&(len as u32).to_le_bytes());
}

/// A malformed frame was received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    UnknownKind(u8),
    TooLarge(usize),
    BadLength { kind: u8, len: usize },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::UnknownKind(k) => write!(f, "unknown frame kind {k}"),
            DecodeError::TooLarge(n) => write!(f, "frame payload of {n} bytes exceeds {MAX_PAYLOAD}"),
            DecodeError::BadLength { kind, len } => {
                write!(f, "frame kind {kind} has invalid payload length {len}")
            }
        }
    }
}

impl std::error::Error for DecodeError {}

impl From<DecodeError> for io::Error {
    fn from(e: DecodeError) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, e)
    }
}

/// Incremental decoder: feed it bytes as they arrive, pull frames out.
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Buffers newly received bytes.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Returns the next complete frame, or `Ok(None)` if more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, DecodeError> {
        if self.buf.len() < HEADER_LEN {
            return Ok(None);
        }
        let kind = self.buf[0];
        let len = u32::from_le_bytes(self.buf[1..HEADER_LEN].try_into().unwrap()) as usize;
        validate(kind, len)?;
        if self.buf.len() < HEADER_LEN + len {
            return Ok(None);
        }
        let payload: Vec<u8> = self.buf.drain(..HEADER_LEN + len).skip(HEADER_LEN).collect();
        Ok(Some(build(kind, payload)))
    }

    /// Bytes buffered but not yet returned as a frame.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}

/// Reads one frame from a blocking reader. Returns `Ok(None)` on a clean end of stream
/// (no partial frame buffered).
pub fn read_frame<R: Read + ?Sized>(r: &mut R) -> io::Result<Option<Frame>> {
    let mut header = [0u8; HEADER_LEN];
    let mut got = 0;
    while got < HEADER_LEN {
        match r.read(&mut header[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let kind = header[0];
    let len = u32::from_le_bytes(header[1..].try_into().unwrap()) as usize;
    validate(kind, len)?;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Some(build(kind, payload)))
}

fn validate(kind: u8, len: usize) -> Result<(), DecodeError> {
    match kind {
        KIND_DATA if len > MAX_PAYLOAD => Err(DecodeError::TooLarge(len)),
        KIND_DATA => Ok(()),
        KIND_RESIZE if len == 4 => Ok(()),
        KIND_EOF if len == 0 => Ok(()),
        KIND_RESIZE | KIND_EOF => Err(DecodeError::BadLength { kind, len }),
        other => Err(DecodeError::UnknownKind(other)),
    }
}

fn build(kind: u8, payload: Vec<u8>) -> Frame {
    match kind {
        KIND_DATA => Frame::Data(payload),
        KIND_RESIZE => Frame::Resize {
            cols: u16::from_le_bytes([payload[0], payload[1]]),
            rows: u16::from_le_bytes([payload[2], payload[3]]),
        },
        _ => Frame::Eof,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Frame> {
        vec![
            Frame::Data(b"ls -la\r".to_vec()),
            Frame::Resize { cols: 120, rows: 40 },
            Frame::Data(Vec::new()),
            Frame::Data("héllo ✓".as_bytes().to_vec()),
            Frame::Eof,
        ]
    }

    #[test]
    fn round_trips_through_reader() {
        let mut wire = Vec::new();
        for f in sample() {
            f.encode_into(&mut wire);
        }
        let mut r = &wire[..];
        let mut got = Vec::new();
        while let Some(f) = read_frame(&mut r).unwrap() {
            got.push(f);
        }
        assert_eq!(got, sample());
    }

    #[test]
    fn decoder_handles_byte_at_a_time_input() {
        let wire: Vec<u8> = sample().iter().flat_map(Frame::encode).collect();
        let mut d = Decoder::new();
        let mut got = Vec::new();
        for b in wire {
            d.push(&[b]);
            while let Some(f) = d.next_frame().unwrap() {
                got.push(f);
            }
        }
        assert_eq!(got, sample());
        assert_eq!(d.pending(), 0);
    }

    #[test]
    fn rejects_oversized_and_malformed_frames() {
        let mut d = Decoder::new();
        d.push(&[KIND_DATA]);
        d.push(&((MAX_PAYLOAD as u32) + 1).to_le_bytes());
        assert_eq!(d.next_frame(), Err(DecodeError::TooLarge(MAX_PAYLOAD + 1)));

        let mut r: &[u8] = &[KIND_RESIZE, 3, 0, 0, 0, 1, 2, 3];
        assert_eq!(read_frame(&mut r).unwrap_err().kind(), io::ErrorKind::InvalidData);

        let mut r: &[u8] = &[9, 0, 0, 0, 0];
        assert_eq!(read_frame(&mut r).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn truncated_stream_is_an_error() {
        let wire = Frame::Data(b"abc".to_vec()).encode();
        let mut r = &wire[..wire.len() - 1];
        assert_eq!(read_frame(&mut r).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        let mut r = &wire[..2];
        assert_eq!(read_frame(&mut r).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn large_input_is_chunked() {
        let big = vec![7u8; MAX_PAYLOAD * 2 + 10];
        let frames: Vec<_> = data_frames(&big).collect();
        assert_eq!(frames.len(), 3);
        let joined: Vec<u8> = frames
            .into_iter()
            .flat_map(|f| match f {
                Frame::Data(d) => d,
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(joined, big);
    }
}
