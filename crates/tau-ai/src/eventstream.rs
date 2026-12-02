//! AWS event-stream framing (`application/vnd.amazon.eventstream`), used by Bedrock streaming.
//!
//! A frame is: total length (u32), headers length (u32), CRC32 of those 8 bytes, the headers,
//! the payload, and a CRC32 of everything before it. All integers are big-endian.

/// Frames larger than this are rejected rather than buffered.
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const PRELUDE_BYTES: usize = 12;
const TRAILER_BYTES: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderValue {
    Bool(bool),
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Bytes(Vec<u8>),
    String(String),
    Timestamp(i64),
    Uuid([u8; 16]),
}

/// One decoded message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub headers: Vec<(String, HeaderValue)>,
    pub payload: Vec<u8>,
}

impl Frame {
    /// A string-valued header, such as `:event-type` or `:message-type`.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find_map(|(key, value)| match value {
            HeaderValue::String(text) if key == name => Some(text.as_str()),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("event-stream frame of {0} bytes exceeds the limit")]
    TooLarge(usize),
    #[error("event-stream frame is malformed: {0}")]
    Malformed(&'static str),
    #[error("event-stream frame failed its {0} checksum")]
    Checksum(&'static str),
}

/// Incremental decoder: feed it body chunks as they arrive.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buffer: Vec<u8>,
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes received but not yet part of a complete frame.
    pub fn pending_bytes(&self) -> usize {
        self.buffer.len()
    }

    /// Decode a chunk, returning every frame it completes.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Frame>, FrameError> {
        self.buffer.extend_from_slice(bytes);
        let mut frames = Vec::new();
        loop {
            if self.buffer.len() < PRELUDE_BYTES {
                break;
            }
            let total = read_u32(&self.buffer, 0) as usize;
            let headers_len = read_u32(&self.buffer, 4) as usize;
            if total > MAX_FRAME_BYTES {
                return Err(FrameError::TooLarge(total));
            }
            if total < PRELUDE_BYTES + TRAILER_BYTES + headers_len {
                return Err(FrameError::Malformed("lengths do not fit"));
            }
            if crc32fast::hash(&self.buffer[..8]) != read_u32(&self.buffer, 8) {
                return Err(FrameError::Checksum("prelude"));
            }
            if self.buffer.len() < total {
                break;
            }
            let frame_bytes: Vec<u8> = self.buffer.drain(..total).collect();
            if crc32fast::hash(&frame_bytes[..total - TRAILER_BYTES]) != read_u32(&frame_bytes, total - TRAILER_BYTES) {
                return Err(FrameError::Checksum("message"));
            }
            let headers = parse_headers(&frame_bytes[PRELUDE_BYTES..PRELUDE_BYTES + headers_len])?;
            let payload = frame_bytes[PRELUDE_BYTES + headers_len..total - TRAILER_BYTES].to_vec();
            frames.push(Frame { headers, payload });
        }
        Ok(frames)
    }
}

fn parse_headers(mut bytes: &[u8]) -> Result<Vec<(String, HeaderValue)>, FrameError> {
    fn take<'a>(bytes: &mut &'a [u8], count: usize) -> Result<&'a [u8], FrameError> {
        if bytes.len() < count {
            return Err(FrameError::Malformed("truncated header"));
        }
        let (head, rest) = bytes.split_at(count);
        *bytes = rest;
        Ok(head)
    }
    let mut headers = Vec::new();
    while !bytes.is_empty() {
        let name_len = take(&mut bytes, 1)?[0] as usize;
        let name = String::from_utf8(take(&mut bytes, name_len)?.to_vec()).map_err(|_| FrameError::Malformed("header name is not UTF-8"))?;
        let kind = take(&mut bytes, 1)?[0];
        let value = match kind {
            0 => HeaderValue::Bool(true),
            1 => HeaderValue::Bool(false),
            2 => HeaderValue::Byte(take(&mut bytes, 1)?[0] as i8),
            3 => {
                let raw = take(&mut bytes, 2)?;
                HeaderValue::Short(i16::from_be_bytes([raw[0], raw[1]]))
            }
            4 => {
                let raw = take(&mut bytes, 4)?;
                HeaderValue::Int(i32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]))
            }
            5 | 8 => {
                let raw = take(&mut bytes, 8)?;
                let mut array = [0u8; 8];
                array.copy_from_slice(raw);
                let value = i64::from_be_bytes(array);
                if kind == 5 { HeaderValue::Long(value) } else { HeaderValue::Timestamp(value) }
            }
            6 | 7 => {
                let raw = take(&mut bytes, 2)?;
                let len = u16::from_be_bytes([raw[0], raw[1]]) as usize;
                let data = take(&mut bytes, len)?.to_vec();
                if kind == 6 {
                    HeaderValue::Bytes(data)
                } else {
                    HeaderValue::String(String::from_utf8(data).map_err(|_| FrameError::Malformed("header value is not UTF-8"))?)
                }
            }
            9 => {
                let mut uuid = [0u8; 16];
                uuid.copy_from_slice(take(&mut bytes, 16)?);
                HeaderValue::Uuid(uuid)
            }
            _ => return Err(FrameError::Malformed("unknown header type")),
        };
        headers.push((name, value));
    }
    Ok(headers)
}

/// Encode a frame with string headers. Used by tests and fakes of event-stream servers.
pub fn encode_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut header_bytes = Vec::new();
    for (name, value) in headers {
        header_bytes.push(name.len() as u8);
        header_bytes.extend_from_slice(name.as_bytes());
        header_bytes.push(7);
        header_bytes.extend_from_slice(&(value.len() as u16).to_be_bytes());
        header_bytes.extend_from_slice(value.as_bytes());
    }
    let total = PRELUDE_BYTES + header_bytes.len() + payload.len() + TRAILER_BYTES;
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&(total as u32).to_be_bytes());
    frame.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
    let prelude_crc = crc32fast::hash(&frame);
    frame.extend_from_slice(&prelude_crc.to_be_bytes());
    frame.extend_from_slice(&header_bytes);
    frame.extend_from_slice(payload);
    let message_crc = crc32fast::hash(&frame);
    frame.extend_from_slice(&message_crc.to_be_bytes());
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_frames_split_across_chunks() {
        let first = encode_frame(&[(":event-type", "messageStart"), (":message-type", "event")], b"{\"role\":\"assistant\"}");
        let second = encode_frame(&[(":event-type", "messageStop")], b"{}");
        let mut stream = first.clone();
        stream.extend_from_slice(&second);
        let mut decoder = FrameDecoder::new();
        let mut frames = Vec::new();
        for chunk in stream.chunks(7) {
            frames.extend(decoder.feed(chunk).unwrap());
        }
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].header(":event-type"), Some("messageStart"));
        assert_eq!(frames[0].header(":message-type"), Some("event"));
        assert_eq!(frames[0].payload, b"{\"role\":\"assistant\"}");
        assert_eq!(frames[1].header(":event-type"), Some("messageStop"));
        assert_eq!(decoder.pending_bytes(), 0);
    }

    /// One event as Bedrock frames it. The bytes were written by an encoder that shares no code
    /// with this file, and botocore's decoder reads the same headers and payload from them.
    #[test]
    fn agrees_with_a_reference_frame() {
        const REFERENCE: &str = "0000009e00000057fe1b824f0b3a6576656e742d74797065070011636f6e74656e74426c6f636b44656c74610d3a636f6e74656e742d747970650700106170706c69636174696f6e2f6a736f6e0d3a6d6573736167652d747970650700056576656e747b22636f6e74656e74426c6f636b496e646578223a302c2264656c7461223a7b2274657874223a224869227d2c2270223a22616263227d9343f010";
        let bytes: Vec<u8> = (0..REFERENCE.len()).step_by(2).map(|at| u8::from_str_radix(&REFERENCE[at..at + 2], 16).unwrap()).collect();
        let headers = [(":event-type", "contentBlockDelta"), (":content-type", "application/json"), (":message-type", "event")];
        let payload = br#"{"contentBlockIndex":0,"delta":{"text":"Hi"},"p":"abc"}"#;
        let frames = FrameDecoder::new().feed(&bytes).unwrap();
        assert_eq!(frames.len(), 1);
        for (name, value) in headers {
            assert_eq!(frames[0].header(name), Some(value));
        }
        assert_eq!(frames[0].payload, payload);
        assert_eq!(encode_frame(&headers, payload), bytes);
    }

    #[test]
    fn rejects_corrupted_frames() {
        let mut frame = encode_frame(&[(":event-type", "x")], b"{}");
        let last = frame.len() - 5;
        frame[last] ^= 0xff;
        assert_eq!(FrameDecoder::new().feed(&frame), Err(FrameError::Checksum("message")));
        let mut frame = encode_frame(&[], b"{}");
        frame[9] ^= 0xff;
        assert_eq!(FrameDecoder::new().feed(&frame), Err(FrameError::Checksum("prelude")));
    }
}
