//! A minimal HTTP/1.1 server for adapter tests: canned responses, optional streamed chunks with
//! pauses, and a record of every request received.

#![allow(clippy::unwrap_used)]
#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone)]
pub struct MockResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Body chunks, each sent after its pause.
    pub chunks: Vec<(Duration, Vec<u8>)>,
    /// Keep the connection open after the last chunk until the client goes away.
    pub hang: bool,
    /// End the connection without the terminating chunk, so the body stops arriving.
    pub cut: bool,
}

impl MockResponse {
    pub fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self { status, headers: vec![("content-type".into(), content_type.into())], chunks: vec![(Duration::ZERO, body.into())], hang: false, cut: false }
    }

    /// An SSE response with one `data:` line per payload, then a blank line.
    pub fn sse(payloads: &[&str]) -> Self {
        let body: String = payloads.iter().map(|payload| format!("data: {payload}\n\n")).collect();
        Self::new(200, "text/event-stream", body)
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn hanging(mut self) -> Self {
        self.hang = true;
        self
    }

    /// Send the chunks it was given and then hang up, leaving the body unfinished. A proxy killed
    /// mid-reply does this, and a failed response whose body never arrived is not the same fact as
    /// one whose body was empty.
    pub fn cut_short(mut self) -> Self {
        self.cut = true;
        self
    }
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

#[derive(Debug, Clone)]
pub struct MockServer {
    pub url: String,
    pub requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

impl MockServer {
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

/// Serve `responses` in order, one per request, on a random local port.
pub async fn serve(responses: Vec<MockResponse>) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(responses)));
    let recorded = Arc::clone(&requests);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { return };
            let recorded = Arc::clone(&recorded);
            let queue = Arc::clone(&queue);
            tokio::spawn(async move {
                handle(stream, recorded, queue).await;
            });
        }
    });
    MockServer { url, requests }
}

async fn handle(mut stream: TcpStream, recorded: Arc<Mutex<Vec<RecordedRequest>>>, queue: Arc<Mutex<std::collections::VecDeque<MockResponse>>>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let Ok(read) = stream.read(&mut chunk).await else { return };
        if read == 0 {
            return;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let headers: Vec<(String, String)> =
        lines.filter_map(|line| line.split_once(':')).map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned())).collect();
    let length = headers.iter().find(|(name, _)| name == "content-length").and_then(|(_, value)| value.parse::<usize>().ok()).unwrap_or(0);
    let mut body = buffer[header_end..].to_vec();
    while body.len() < length {
        let Ok(read) = stream.read(&mut chunk).await else { return };
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    recorded.lock().unwrap().push(RecordedRequest { method, path, headers, body });
    let response = queue.lock().unwrap().pop_front();
    let Some(response) = response else {
        let _ = stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
        return;
    };
    let mut head = format!("HTTP/1.1 {} Mock\r\ntransfer-encoding: chunked\r\nconnection: close\r\n", response.status);
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    for (pause, bytes) in &response.chunks {
        if !pause.is_zero() {
            tokio::time::sleep(*pause).await;
        }
        if bytes.is_empty() {
            continue;
        }
        let frame = [format!("{:x}\r\n", bytes.len()).into_bytes(), bytes.clone(), b"\r\n".to_vec()].concat();
        if stream.write_all(&frame).await.is_err() {
            return;
        }
        let _ = stream.flush().await;
    }
    if response.hang {
        tokio::time::sleep(Duration::from_secs(30)).await;
        return;
    }
    if response.cut {
        let _ = stream.shutdown().await;
        return;
    }
    let _ = stream.write_all(b"0\r\n\r\n").await;
}
