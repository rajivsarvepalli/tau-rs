//! Server-sent events decoding for streaming model APIs.
//!
//! Follows the SSE format (fields `event` and `data`, blank line dispatches, `:` comments, and a
//! line ending of CRLF, LF or a bare CR, which is what the grammar allows) with two tolerances real
//! servers need: data frames that are empty or blank are dropped, and a server that omits the blank
//! line between two JSON events still yields two events.
//!
//! What it will not do is hold a stream for as long as the server cares to send one. Every byte
//! arriving is the server's choice, including how much to send before ending a line, so the two
//! things the decoder has to keep -- the line it is in the middle of, and the data of the event it
//! has not dispatched -- are bounded, and passing a bound is an error rather than a bigger buffer.
//! The AWS event-stream decoder in [`crate::eventstream`] holds the same kind of line for the same
//! reason.

use thiserror::Error;

/// One dispatched event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// A stream that will not fit the decoder's bounds.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SseLimit {
    /// A line that went on past [`MAX_LINE_BYTES`] without ending.
    #[error("{bytes} bytes of one line without an end, past the {} limit", shown_limit(*.limit))]
    Line { bytes: usize, limit: usize },
    /// The data of one event past [`MAX_DATA_BYTES`], because no blank line dispatched it.
    #[error("{bytes} bytes of one event without a blank line, past the {} limit", shown_limit(*.limit))]
    Event { bytes: usize, limit: usize },
}

/// The longest line the decoder holds while it waits for its end: the same ceiling
/// [`crate::eventstream`] holds an AWS frame to, for the same reason.
///
/// The largest event any provider sends is a few kilobytes, so nothing real is refused by this;
/// what is refused is a stream that never ends a line, which is bytes chosen by whoever answered
/// and memory taken by whoever asked.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// The longest data field of one event that has not been dispatched, which is the same hazard
/// arrived at from the other side: the blank line that would end it is the server's to send.
pub const MAX_DATA_BYTES: usize = 16 * 1024 * 1024;
/// A byte-order mark at the head of the stream is an encoding marker, not the start of a field.
const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// A bound in the words an error message has room for: `8.0MB`, not `8388608`.
fn shown_limit(bytes: usize) -> String {
    if bytes >= 1024 * 1024 { format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0)) } else { format!("{bytes}B") }
}

/// Incremental decoder: feed it body chunks as they arrive.
#[derive(Debug)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
    /// Bytes of data held for the event not yet dispatched, so the bound is checked without
    /// joining the lines together again at every one.
    data_bytes: usize,
    /// Whether nothing has been fed yet, which is the only place a byte-order mark can be.
    at_start: bool,
    line_limit: usize,
    data_limit: usize,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::with_limits(MAX_LINE_BYTES, MAX_DATA_BYTES)
    }

    /// The same decoder with the bounds a test wants. Production calls [`SseDecoder::new`].
    pub fn with_limits(line_limit: usize, data_limit: usize) -> Self {
        Self { buffer: Vec::new(), event: None, data: Vec::new(), data_bytes: 0, at_start: true, line_limit, data_limit }
    }

    /// Decode a chunk. Returns the events completed by it, or the stream that will not fit.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, SseLimit> {
        self.buffer.extend_from_slice(bytes);
        self.drop_byte_order_mark();
        let mut events = Vec::new();
        let mut consumed = 0;
        loop {
            let rest = &self.buffer[consumed..];
            let Some(offset) = rest.iter().position(|byte| *byte == b'\n' || *byte == b'\r') else {
                if rest.len() > self.line_limit {
                    return Err(SseLimit::Line { bytes: rest.len(), limit: self.line_limit });
                }
                break;
            };
            let end = consumed + offset;
            let mut next = end + 1;
            if self.buffer[end] == b'\r' {
                // A CR at the very end of what has arrived is undecided: the next byte may be the
                // LF of a CRLF. Holding it costs one byte and keeps an empty line from being seen
                // where a line ending was.
                if next == self.buffer.len() {
                    break;
                }
                if self.buffer[next] == b'\n' {
                    next += 1;
                }
            }
            let line = self.buffer[consumed..end].to_vec();
            consumed = next;
            self.line(&line, &mut events)?;
        }
        self.buffer.drain(..consumed);
        Ok(events)
    }

    /// Flush at end of body: a final line without newline and a pending event both count.
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, SseLimit> {
        let mut events = Vec::new();
        let line = std::mem::take(&mut self.buffer);
        // A CR the body ended on was held back by `feed` waiting for an LF that is not coming. It
        // ended a line; there is nothing after it to be the other half of a CRLF.
        let line = match line.last() {
            Some(b'\r') => &line[..line.len() - 1],
            _ => &line[..],
        };
        if !line.is_empty() {
            self.line(line, &mut events)?;
        }
        self.dispatch(&mut events);
        Ok(events)
    }

    /// A byte-order mark is only a mark at the start of the stream. When less of it than three
    /// bytes has arrived, the decision waits for the rest; past three bytes, or as soon as the
    /// bytes cannot be the mark, there is nothing left to wait for.
    fn drop_byte_order_mark(&mut self) {
        if !self.at_start {
            return;
        }
        if self.buffer.starts_with(&BOM) {
            self.buffer.drain(..BOM.len());
            self.at_start = false;
        } else if self.buffer.len() >= BOM.len() || !BOM.starts_with(&self.buffer) {
            self.at_start = false;
        }
    }

    fn line(&mut self, line: &[u8], events: &mut Vec<SseEvent>) -> Result<(), SseLimit> {
        if line.is_empty() {
            self.dispatch(events);
            return Ok(());
        }
        if line[0] == b':' {
            return Ok(());
        }
        let text = String::from_utf8_lossy(line);
        let (field, value) = match text.find(':') {
            Some(colon) => {
                let value = &text[colon + 1..];
                (&text[..colon], value.strip_prefix(' ').unwrap_or(value))
            }
            None => (&text[..], ""),
        };
        match field {
            "data" => {
                if self.pending_is_complete_json(value) {
                    self.dispatch(events);
                }
                self.data_bytes += value.len() + 1;
                if self.data_bytes > self.data_limit {
                    return Err(SseLimit::Event { bytes: self.data_bytes, limit: self.data_limit });
                }
                self.data.push(value.to_owned());
            }
            "event" => {
                if !self.data.is_empty() {
                    self.dispatch(events);
                }
                self.event = Some(value.to_owned());
            }
            _ => {}
        }
        Ok(())
    }

    /// A pending data value that already parses as JSON belongs to a finished event, so a server
    /// that sends events with no blank line between them still yields two.
    ///
    /// The parse is tried only when the value just added ends the way a JSON object or array ends,
    /// which is the only way the pending text can have just become complete. Without that, a stream
    /// of `data:` lines that never parse re-parsed everything it held at every line.
    fn pending_is_complete_json(&self, added: &str) -> bool {
        if self.data.is_empty() {
            return false;
        }
        let tail = added.trim_end();
        if !(tail.ends_with('}') || tail.ends_with(']')) {
            return false;
        }
        let joined = self.data.join("\n");
        let trimmed = joined.trim();
        (trimmed.starts_with('{') || trimmed.starts_with('[')) && serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_ok()
    }

    fn dispatch(&mut self, events: &mut Vec<SseEvent>) {
        let event = self.event.take();
        if self.data.is_empty() {
            return;
        }
        let data = self.data.join("\n");
        self.data.clear();
        self.data_bytes = 0;
        if data.trim().is_empty() {
            return;
        }
        events.push(SseEvent { event, data });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(chunks: &[&str]) -> Vec<SseEvent> {
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(decoder.feed(chunk.as_bytes()).expect("within the bounds"));
        }
        events.extend(decoder.finish().expect("within the bounds"));
        events
    }

    /// The same over bytes, for what arrives before UTF-8 is a thing that can be asked about.
    fn decoded(bytes: &[&[u8]]) -> Vec<SseEvent> {
        let mut decoder = SseDecoder::new();
        let mut events = Vec::new();
        for chunk in bytes {
            events.extend(decoder.feed(chunk).expect("within the bounds"));
        }
        events.extend(decoder.finish().expect("within the bounds"));
        events
    }

    #[test]
    fn splits_events_across_arbitrary_chunk_boundaries() {
        let events = decode(&["data: {\"a\"", ":1}\n\nevent: ping\r\nda", "ta: x\r\n\r\n"]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], SseEvent { event: None, data: "{\"a\":1}".into() });
        assert_eq!(events[1], SseEvent { event: Some("ping".into()), data: "x".into() });
    }

    #[test]
    fn joins_multi_line_data_and_skips_comments_and_empty_frames() {
        let events = decode(&[": keepalive\n\ndata: {\ndata: \"b\": 2}\n\ndata:\n\ndata:   \n\n"]);
        assert_eq!(events, [SseEvent { event: None, data: "{\n\"b\": 2}".into() }]);
    }

    #[test]
    fn separates_json_events_without_blank_lines() {
        let events = decode(&["data: {\"n\":1}\ndata: {\"n\":2}\ndata: [DONE]\n"]);
        let data: Vec<_> = events.iter().map(|event| event.data.as_str()).collect();
        assert_eq!(data, ["{\"n\":1}", "{\"n\":2}", "[DONE]"]);
    }

    #[test]
    fn flushes_a_final_line_without_newline() {
        let events = decode(&["data: tail"]);
        assert_eq!(events[0].data, "tail");
    }

    /// The grammar ends a line with CRLF, LF *or a bare CR*, and a decoder that splits only on LF
    /// reads a CR-ended stream as one line that never ends: no event ever arrives, and the buffer
    /// grows for as long as the server sends.
    #[test]
    fn a_bare_carriage_return_ends_a_line() {
        // Two events, because the empty line between them is what dispatches.
        assert_eq!(decode(&["data: one\r\rdata: two\r\r"]), [SseEvent { event: None, data: "one".into() }, SseEvent { event: None, data: "two".into() }]);
        // And a CR stream reads exactly as the LF stream that means the same thing: two data
        // lines of one event, then the blank line that dispatches it.
        assert_eq!(decode(&["data: one\rdata: two\r\r"]), decode(&["data: one\ndata: two\n\n"]));
    }

    /// The other half of the same rule: a CR that is the last byte of a chunk is not yet known to
    /// end a line, because the next chunk may begin with the LF that belongs to it. Treating it as
    /// an ending is what makes one CRLF look like two lines, and a blank line dispatches.
    #[test]
    fn a_carriage_return_at_the_end_of_a_chunk_waits_for_its_other_half() {
        assert_eq!(decode(&["data: one\r", "\ndata: two\r\n\r\n"]), [SseEvent { event: None, data: "one\ntwo".into() }]);
        // And when nothing follows, the CR really was the ending.
        assert_eq!(decode(&["data: one\r", "data: two\r\n\r\n"]), [SseEvent { event: None, data: "one\ntwo".into() }]);
        assert_eq!(decode(&["data: one\r"]), [SseEvent { event: None, data: "one".into() }]);
    }

    /// A stream that never ends a line is a stream the decoder will not hold. Every byte of it is
    /// the server's choice, and this buffer was bounded by nothing.
    #[test]
    fn a_line_that_never_ends_is_a_refusal_and_not_a_bigger_buffer() {
        let mut decoder = SseDecoder::with_limits(64, 64);
        let mut fed = 0;
        let mut error = None;
        for _ in 0..8 {
            let chunk = vec![b'x'; 16];
            fed += chunk.len();
            if let Err(limit) = decoder.feed(&chunk) {
                error = Some(limit);
                break;
            }
        }
        let error = error.expect("the bound is met and not out-run");
        assert!(matches!(error, SseLimit::Line { limit: 64, .. }), "{error:?}");
        assert_eq!(fed, 80, "the line that passed the bound is the one named");
        assert!(error.to_string().contains("80 bytes of one line without an end"), "{error}");
    }

    /// The data of one event is the other thing held open until the server chooses to dispatch it.
    #[test]
    fn an_event_that_never_finishes_is_a_refusal_too() {
        let mut decoder = SseDecoder::with_limits(1024, 64);
        let mut error = None;
        for index in 0..40 {
            let chunk = format!("data: never ends {index}\n");
            if let Err(limit) = decoder.feed(chunk.as_bytes()) {
                error = Some(limit);
                break;
            }
        }
        let error = error.expect("no blank line, so the data grows until it is refused");
        assert!(matches!(error, SseLimit::Event { limit: 64, .. }), "{error:?}");
        assert!(error.to_string().contains("without a blank line"), "{error}");
    }

    /// A byte-order mark is an encoding marker; the WHATWG stream says to ignore it. Kept, it
    /// prefixes the first field's name, `data` stops being recognised, and the line is dropped --
    /// which for a stream whose only event is `data: [DONE]` means an answer that never came.
    #[test]
    fn a_byte_order_mark_leads_the_stream_and_is_not_part_of_it() {
        assert_eq!(decode(&["\u{FEFF}data: {\"n\":1}\n\n"]), [SseEvent { event: None, data: "{\"n\":1}".into() }]);
        // Split across chunks, so the mark is not in one piece when the first is read. Three bytes
        // of it, in three of them, is the worst case.
        assert_eq!(decoded(&[&[0xEF], &[0xBB], &[0xBF], b"data: x\n\n"]), [SseEvent { event: None, data: "x".into() }]);
        // Only at the start: one inside a data value is content, and content keeps what it holds.
        assert_eq!(decode(&["data: \u{FEFF}x\n\n"]), [SseEvent { event: None, data: "\u{FEFF}x".into() }]);
        // And a body that starts with something that cannot be the mark is not held back for it.
        assert_eq!(decoded(&[b"data: x", b"\n\n"]), [SseEvent { event: None, data: "x".into() }]);
    }

    /// The tolerance that splits two JSON events with no blank line re-parses what is pending. On a
    /// stream of lines that never parse, that was the whole buffer again at every line; the value
    /// just added has to be able to have completed it, which is what this checks.
    #[test]
    fn lines_that_never_parse_are_held_and_not_re_read() {
        let mut decoder = SseDecoder::with_limits(1024 * 1024, 1024 * 1024);
        // 2,000 lines that will never be JSON. Before, each one parsed the whole of what was held.
        for index in 0..2_000 {
            decoder.feed(format!("data: not json {index}\n").as_bytes()).unwrap();
        }
        // The stream still dispatches its event when the blank line arrives.
        let events = decoder.feed(b"\n".as_slice()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data.lines().count(), 2_000);
        // And a complete JSON value on the line that ends it is still seen without a blank line.
        let mut decoder = SseDecoder::new();
        let mut events = decoder.feed(b"data: {\"a\":1}\ndata: {\"b\":2}\n").unwrap();
        events.extend(decoder.finish().unwrap());
        assert_eq!(events.iter().map(|event| event.data.as_str()).collect::<Vec<_>>(), ["{\"a\":1}", "{\"b\":2}"]);
    }
}
