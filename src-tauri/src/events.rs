use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_FRAME_BYTES: u64 = 64 * 1024 * 1024;

pub struct WsConnection {
    stream: TcpStream,
    fragment: Vec<u8>,
}

struct Frame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

pub fn connect(host: &str, port: u16, path: &str) -> io::Result<WsConnection> {
    let mut stream = TcpStream::connect((host, port))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
        ws_key()
    );
    stream.write_all(request.as_bytes())?;

    let mut head = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    loop {
        if head.len() > 16 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "websocket handshake headers too large",
            ));
        }
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head);
    if !text.starts_with("HTTP/1.1 101") {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!(
                "websocket upgrade failed: {}",
                text.lines().next().unwrap_or_default()
            ),
        ));
    }
    Ok(WsConnection {
        stream,
        fragment: Vec::new(),
    })
}

impl WsConnection {
    /// Blocks until a complete text message arrives or the peer closes the
    /// connection. Read timeouts are surfaced as errors so the caller can
    /// reconnect: a timeout may occur mid-frame, so the stream is not reusable.
    pub fn next_message(&mut self) -> io::Result<Option<String>> {
        loop {
            let frame = self.read_frame()?;
            match frame.opcode {
                1 => {
                    if frame.fin {
                        return Ok(Some(String::from_utf8_lossy(&frame.payload).into_owned()));
                    }
                    self.fragment = frame.payload;
                }
                0 => {
                    self.fragment.extend_from_slice(&frame.payload);
                    if frame.fin {
                        let message = std::mem::take(&mut self.fragment);
                        return Ok(Some(String::from_utf8_lossy(&message).into_owned()));
                    }
                }
                9 => {
                    let _ = self.send_frame(0xA, &frame.payload);
                }
                8 => return Ok(None),
                _ => {}
            }
        }
    }

    fn read_frame(&mut self) -> io::Result<Frame> {
        let h0 = read_u8(&mut self.stream)?;
        let h1 = read_u8(&mut self.stream)?;
        let fin = h0 & 0x80 != 0;
        let opcode = h0 & 0x0F;
        let masked = h1 & 0x80 != 0;
        let mut len = u64::from(h1 & 0x7F);
        if len == 126 {
            len = u64::from(read_u16(&mut self.stream)?);
        } else if len == 127 {
            len = read_u64(&mut self.stream)?;
        }
        if len > MAX_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "websocket frame too large",
            ));
        }
        let mut mask = [0u8; 4];
        if masked {
            self.stream.read_exact(&mut mask)?;
        }
        let mut payload = vec![0u8; len as usize];
        if len > 0 {
            self.stream.read_exact(&mut payload)?;
        }
        if masked {
            for (i, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[i % 4];
            }
        }
        Ok(Frame {
            fin,
            opcode,
            payload,
        })
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut header = vec![0x80 | opcode];
        let len = payload.len();
        if len < 126 {
            header.push(len as u8);
        } else if len <= 0xFFFF {
            header.push(126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
        header.extend_from_slice(payload);
        self.stream.write_all(&header)
    }
}

fn read_u8(reader: &mut impl Read) -> io::Result<u8> {
    let mut byte = [0u8; 1];
    reader.read_exact(&mut byte)?;
    Ok(byte[0])
}

fn read_u16(reader: &mut impl Read) -> io::Result<u16> {
    let mut bytes = [0u8; 2];
    reader.read_exact(&mut bytes)?;
    Ok(u16::from_be_bytes(bytes))
}

fn read_u64(reader: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

fn ws_key() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut bytes = [0u8; 16];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = (now >> (i * 8)) as u8
            ^ (std::process::id() as u8)
            ^ (i as u8).wrapping_mul(73).wrapping_add(0x5A);
    }
    base64_encode(&bytes)
}

fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let triple = u32::from(b0) << 16 | u32::from(b1) << 8 | u32::from(b2);
        out.push(ALPHABET[(triple >> 18) as usize & 63] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(triple >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[triple as usize & 63] as char
        } else {
            '='
        });
    }
    out
}
