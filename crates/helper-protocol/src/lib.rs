//! The messages LiveSplit One exchanges with `livesplit-autosplitter`, the
//! small helper that reads game memory on its behalf.
//!
//! The app writes requests to the helper's stdin and reads one response per
//! request from its stdout. Every message is a frame: a little-endian `u32`
//! length followed by that many bytes, the first of which is the message tag.
//! Integers are little-endian.

use std::io::{self, Read, Write};

/// Bumped whenever a message changes. The app only talks to a helper that
/// answers [`Request::Hello`] with the same version.
pub const VERSION: u32 = 1;

/// The file name of the helper binary.
pub const HELPER_NAME: &str = "livesplit-autosplitter";

/// The most bytes a single [`Request::Read`] may ask for.
pub const MAX_READ_LEN: u32 = 16 * 1024 * 1024;

/// Requests are tiny; anything larger is a broken or hostile peer.
const MAX_REQUEST_FRAME: u32 = 64;
/// A data response plus its tag.
const MAX_RESPONSE_FRAME: u32 = MAX_READ_LEN + 1;

/// A request from the app to the helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// The first request. The helper answers with [`Response::Hello`].
    Hello { version: u32 },
    /// Checks that the process exists and may be read. Answered with
    /// [`Response::Ok`] or [`Response::Error`].
    Open { pid: u32 },
    /// Reads `len` bytes at `address`. Answered with [`Response::Data`] of
    /// exactly `len` bytes, or [`Response::Error`].
    Read { pid: u32, address: u64, len: u32 },
}

/// A response from the helper to the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    /// `privileged` tells whether the helper holds `CAP_SYS_PTRACE`, which is
    /// only used for logging.
    Hello {
        version: u32,
        privileged: bool,
    },
    Ok,
    Data(Vec<u8>),
    /// An OS error number, so it maps back onto [`io::Error`].
    Error {
        errno: i32,
    },
}

mod tag {
    pub const HELLO: u8 = 1;
    pub const OPEN: u8 = 2;
    pub const READ: u8 = 3;

    pub const OK: u8 = 2;
    pub const DATA: u8 = 3;
    pub const ERROR: u8 = 4;
}

impl Request {
    pub fn write_to(&self, w: &mut impl Write) -> io::Result<()> {
        let mut buf = Vec::with_capacity(24);
        match *self {
            Request::Hello { version } => {
                buf.push(tag::HELLO);
                buf.extend_from_slice(&version.to_le_bytes());
            }
            Request::Open { pid } => {
                buf.push(tag::OPEN);
                buf.extend_from_slice(&pid.to_le_bytes());
            }
            Request::Read { pid, address, len } => {
                buf.push(tag::READ);
                buf.extend_from_slice(&pid.to_le_bytes());
                buf.extend_from_slice(&address.to_le_bytes());
                buf.extend_from_slice(&len.to_le_bytes());
            }
        }
        write_frame(w, &buf)
    }

    /// Returns `Ok(None)` when the other side closed the stream cleanly.
    pub fn read_from(r: &mut impl Read) -> io::Result<Option<Self>> {
        let Some(frame) = read_frame(r, MAX_REQUEST_FRAME)? else {
            return Ok(None);
        };
        let mut f = Fields(&frame);
        let request = match f.u8()? {
            tag::HELLO => Request::Hello { version: f.u32()? },
            tag::OPEN => Request::Open { pid: f.u32()? },
            tag::READ => Request::Read {
                pid: f.u32()?,
                address: f.u64()?,
                len: f.u32()?,
            },
            other => return Err(invalid(format!("unknown request tag {other}"))),
        };
        f.finish()?;
        Ok(Some(request))
    }
}

impl Response {
    pub fn write_to(&self, w: &mut impl Write) -> io::Result<()> {
        let mut buf;
        match self {
            Response::Hello {
                version,
                privileged,
            } => {
                buf = vec![tag::HELLO];
                buf.extend_from_slice(&version.to_le_bytes());
                buf.push(*privileged as u8);
            }
            Response::Ok => buf = vec![tag::OK],
            Response::Data(data) => {
                buf = Vec::with_capacity(1 + data.len());
                buf.push(tag::DATA);
                buf.extend_from_slice(data);
            }
            Response::Error { errno } => {
                buf = vec![tag::ERROR];
                buf.extend_from_slice(&errno.to_le_bytes());
            }
        }
        write_frame(w, &buf)
    }

    /// Unlike requests, a response is always expected, so a closed stream is
    /// an error.
    pub fn read_from(r: &mut impl Read) -> io::Result<Self> {
        let frame = read_frame(r, MAX_RESPONSE_FRAME)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "the helper closed its output")
        })?;
        let mut f = Fields(&frame);
        let response = match f.u8()? {
            tag::HELLO => Response::Hello {
                version: f.u32()?,
                privileged: f.u8()? != 0,
            },
            tag::OK => Response::Ok,
            tag::DATA => return Ok(Response::Data(frame[1..].to_vec())),
            tag::ERROR => Response::Error { errno: f.i32()? },
            other => return Err(invalid(format!("unknown response tag {other}"))),
        };
        f.finish()?;
        Ok(response)
    }

    /// The response for a failed request.
    pub fn from_error(error: &io::Error) -> Self {
        Response::Error {
            // Errors without an OS error number are reported as EIO (5).
            errno: error.raw_os_error().unwrap_or(5),
        }
    }
}

fn write_frame(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len()).map_err(|_| invalid("message too large"))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

fn read_frame(r: &mut impl Read, max_len: u32) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0; 4];
    // Distinguish a clean close before a frame from one in the middle of it.
    let mut filled = 0;
    while filled < len.len() {
        match r.read(&mut len[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_le_bytes(len);
    if len == 0 || len > max_len {
        return Err(invalid(format!("bad message length {len}")));
    }
    let mut frame = vec![0; len as usize];
    r.read_exact(&mut frame)?;
    Ok(Some(frame))
}

struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        if self.0.len() < N {
            return Err(invalid("message too short"));
        }
        let (head, rest) = self.0.split_at(N);
        self.0 = rest;
        Ok(head.try_into().unwrap())
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take::<1>()?[0])
    }
    fn u32(&mut self) -> io::Result<u32> {
        self.take().map(u32::from_le_bytes)
    }
    fn i32(&mut self) -> io::Result<i32> {
        self.take().map(i32::from_le_bytes)
    }
    fn u64(&mut self) -> io::Result<u64> {
        self.take().map(u64::from_le_bytes)
    }
    fn finish(self) -> io::Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(invalid("message too long"))
        }
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip_request(request: Request) {
        let mut buf = Vec::new();
        request.write_to(&mut buf).unwrap();
        let mut r = &buf[..];
        assert_eq!(Request::read_from(&mut r).unwrap(), Some(request));
        assert_eq!(Request::read_from(&mut r).unwrap(), None);
    }

    fn round_trip_response(response: Response) {
        let mut buf = Vec::new();
        response.write_to(&mut buf).unwrap();
        assert_eq!(Response::read_from(&mut &buf[..]).unwrap(), response);
    }

    #[test]
    fn requests_round_trip() {
        round_trip_request(Request::Hello { version: VERSION });
        round_trip_request(Request::Open { pid: 1234 });
        round_trip_request(Request::Read {
            pid: u32::MAX,
            address: 0xFFFF_8000_1234_5678,
            len: 4096,
        });
    }

    #[test]
    fn responses_round_trip() {
        round_trip_response(Response::Hello {
            version: VERSION,
            privileged: true,
        });
        round_trip_response(Response::Ok);
        round_trip_response(Response::Data(vec![1, 2, 3]));
        round_trip_response(Response::Data(Vec::new()));
        round_trip_response(Response::Error { errno: 1 });
    }

    #[test]
    fn oversized_request_is_rejected() {
        let mut buf = (MAX_REQUEST_FRAME + 1).to_le_bytes().to_vec();
        buf.resize(buf.len() + MAX_REQUEST_FRAME as usize + 1, 0);
        assert!(Request::read_from(&mut &buf[..]).is_err());
    }

    #[test]
    fn truncated_frame_is_an_error() {
        let mut buf = Vec::new();
        Request::Open { pid: 1 }.write_to(&mut buf).unwrap();
        buf.pop();
        assert!(Request::read_from(&mut &buf[..]).is_err());
        // Cut inside the length prefix.
        assert!(Request::read_from(&mut &buf[..2]).is_err());
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &[tag::OPEN, 1, 0, 0, 0, 9]).unwrap();
        assert!(Request::read_from(&mut &buf[..]).is_err());
    }

    #[test]
    fn errors_keep_their_errno() {
        let response = Response::from_error(&io::Error::from_raw_os_error(1));
        assert_eq!(response, Response::Error { errno: 1 });
    }
}
