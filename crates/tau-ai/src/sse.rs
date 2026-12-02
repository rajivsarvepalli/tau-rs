//! Server-sent events decoding for streaming model APIs.
//!
//! Follows the SSE format (fields `event` and `data`, blank line dispatches, `:` comments, LF or
//! CRLF endings) with two tolerances real servers need: data frames that are empty or blank are
//! dropped, and a server that omits the blank line between two JSON events still yields two
//! events.

/// One dispatched event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental decoder: feed it body chunks as they arrive.
#[derive(Debug, Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decode a chunk. Returns the events completed by it.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        let mut consumed = 0;
        while let Some(offset) = self.buffer[consumed..].iter().position(|&byte| byte == b'\n') {
            let end = consumed + offset;
            let mut line = self.buffer[consumed..end].to_vec();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            consumed = end + 1;
            self.line(&line, &mut events);
        }
        self.buffer.drain(..consumed);
        events
    }

    /// Flush at end of body: a final line without newline and a pending event both count.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            let mut line = std::mem::take(&mut self.buffer);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.line(&line, &mut events);
        }
        self.dispatch(&mut events);
        events
    }

    fn line(&mut self, line: &[u8], events: &mut Vec<SseEvent>) {
        if line.is_empty() {
            self.dispatch(events);
            return;
        }
        if line[0] == b':' {
            return;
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
                if self.pending_is_complete_json() {
                    self.dispatch(events);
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
    }

    /// A pending data value that already parses as JSON belongs to a finished event.
    fn pending_is_complete_json(&self) -> bool {
        if self.data.is_empty() {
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
            events.extend(decoder.feed(chunk.as_bytes()));
        }
        events.extend(decoder.finish());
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
}
