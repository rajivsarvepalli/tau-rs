//! The `read` tool: text files with line windows, and images as attachments.

use base64::Engine;
use serde::Deserialize;
use serde_json::json;
use tau_agent::{AgentTool, AgentToolResult, ToolContext, ToolError};
use tau_ai::ContentBlock;

use crate::tools::image::{MAX_SOURCE_IMAGE_BYTES, image_family, process_image, supported_mime, unsupported_reason};
use crate::tools::truncate::{DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_MAX_OUTPUT_LINES, TruncatedBy, format_size, truncate_head};
use crate::tools::{ImageSupport, ToolEnv};

/// Bytes read to recognize an oversized image without loading it.
const IMAGE_SNIFF_BYTES: usize = 64 * 1024;
/// Larger text files are not loaded; the model is told to read a part with the shell.
const MAX_TEXT_FILE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
}

fn omitted_image(path: &str, mime_type: &str, bytes: u64, reason: &str) -> AgentToolResult {
    AgentToolResult::text(format!("Read image file [{mime_type}]\n[Image omitted: {reason}.]"))
        .with_details(json!({"path": path, "sourceMimeType": mime_type, "bytes": bytes}))
}

async fn read_prefix(path: &std::path::Path, limit: usize) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut buffer = Vec::with_capacity(limit);
    tokio::fs::File::open(path).await?.take(limit as u64).read_to_end(&mut buffer).await?;
    Ok(buffer)
}

async fn read_image(env: &ToolEnv, shown: &str, data: Vec<u8>, mime_type: &'static str) -> AgentToolResult {
    let source_bytes = data.len() as u64;
    if env.image_support() == ImageSupport::Unsupported {
        return omitted_image(
            shown,
            mime_type,
            source_bytes,
            "current model does not support image input. Image contents are unavailable; do not infer or \
             describe them. Ask the user to switch to a vision-capable model",
        );
    }
    // Decoding and resizing are CPU work; keep them off the async workers.
    let processed =
        tokio::task::spawn_blocking(move || process_image(&data, mime_type)).await.unwrap_or_else(|error| Err(format!("image processing failed ({error})")));
    match processed {
        Err(reason) => omitted_image(shown, mime_type, source_bytes, &reason),
        Ok(image) => {
            let notes: String = image.notes.iter().map(|note| format!("\n[{note}]")).collect();
            let details = json!({
                "path": shown,
                "sourceMimeType": mime_type,
                "bytes": source_bytes,
                "mimeType": image.mime_type,
                "processedBytes": image.data.len(),
                "width": image.width,
                "height": image.height,
            });
            let encoded = base64::engine::general_purpose::STANDARD.encode(&image.data);
            AgentToolResult {
                content: vec![ContentBlock::text(format!("Read image file [{}]{notes}", image.mime_type)), ContentBlock::image(encoded, image.mime_type)],
                details,
                ..AgentToolResult::default()
            }
        }
    }
}

/// The lines of a text file, found by scanning it rather than by listing them.
///
/// `read` is told to use `offset` and `limit` for a large file, and obeying that used to cost the
/// whole file three times over: a copy with the line endings rewritten, a `Vec` of one slice per
/// line of the *file*, and a joined copy of the lines being returned. Two lines of a 77 MB log took
/// 339 ms and about 300 MB to read. What a window needs is the byte range it covers and how many
/// lines the file has, and both are counts over the bytes.
struct Lines<'a> {
    text: &'a str,
    /// How many lines there are. A final line break ends the last line; it does not start
    /// another, which is the rule `split_lines` applies to the list.
    total: usize,
}

impl<'a> Lines<'a> {
    fn new(text: &'a str) -> Self {
        if text.is_empty() {
            return Self { text, total: 0 };
        }
        // `split` rather than a byte-at-a-time count: for a char pattern it goes through the same
        // searched routine the rest of this does, and counting newlines over a large file is the
        // one pass over it this tool cannot avoid.
        let pieces = text.split('\n').count();
        let total = if text.ends_with('\n') { pieces - 1 } else { pieces };
        Self { text, total }
    }

    /// The byte range of `count` lines from `start` (counting from 0), with the length of the
    /// first of them -- which is what the message about a line too wide to show has to name, and
    /// is not the length of anything in the range when the range was cut short.
    fn window(&self, start: usize, count: usize) -> (std::ops::Range<usize>, usize) {
        let (mut from, mut first) = (0usize, self.text.len());
        let mut index = 0;
        let mut offset = 0;
        while let Some(at) = self.text[offset..].find('\n') {
            let break_at = offset + at;
            if index == start {
                from = offset;
                first = break_at - offset;
            }
            index += 1;
            if index == start + count {
                // The break that ends the last line kept is not part of the joined window.
                return (from..break_at, first);
            }
            offset = break_at + 1;
        }
        // Fewer breaks in the file than the window asked to stop at, which means the window ends
        // with the file: the last line ran to the end of it with no break after it.
        if index == start {
            from = offset;
            first = self.text.len() - offset;
        }
        (from..self.text.len(), first)
    }
}

fn read_text(raw_path: &str, shown: &str, text: &str, offset: Option<u64>, limit: Option<u64>) -> Result<AgentToolResult, ToolError> {
    // Rewriting the line endings copies the file, so it happens only when there is a carriage
    // return to rewrite. `selected` below has to be normalized text either way: the lines are cut
    // at `\n`, and a `\r` left at the end of one would reach the model.
    let normalized: std::borrow::Cow<str> = if text.contains('\r') { text.replace("\r\n", "\n").replace('\r', "\n").into() } else { text.into() };
    let text = normalized.as_ref();
    let lines = Lines::new(text);
    let total = lines.total;
    if total == 0 {
        return Ok(AgentToolResult::text("[File is empty.]").with_details(json!({"path": shown, "totalLines": 0})));
    }
    // Both numbers are `u64`s from a tool call and the file is indexed by `usize`: `as` truncates
    // them into each other on a 32-bit target, and `start + limit` overflowed. A limit past the
    // last line means the rest of the file, which is what "at most this many lines" asks for.
    let start = usize::try_from(offset.unwrap_or(0).saturating_sub(1)).unwrap_or(usize::MAX);
    if start >= total {
        return Err(ToolError::new(format!("Offset {} is beyond end of file ({total} lines total)", offset.unwrap_or(0))));
    }
    let rest = total - start;
    let count = match limit {
        Some(limit) => usize::try_from(limit.min(rest as u64)).unwrap_or(rest),
        None => rest,
    };
    let end = start + count;
    let (range, first_line) = lines.window(start, count);
    let selected = &text[range];
    let truncation = truncate_head(selected, DEFAULT_MAX_OUTPUT_LINES, DEFAULT_MAX_OUTPUT_BYTES);
    let first = start + 1;

    let output = if truncation.first_line_exceeds_limit {
        format!(
            "[Line {first} is {}, exceeds {} limit. Use bash: sed -n '{first}p' {raw_path} | head -c {DEFAULT_MAX_OUTPUT_BYTES}]",
            format_size(first_line),
            format_size(DEFAULT_MAX_OUTPUT_BYTES)
        )
    } else if truncation.truncated {
        let last = first + truncation.output_lines - 1;
        let limit_note = match truncation.truncated_by {
            Some(TruncatedBy::Bytes) => format!(" ({} limit)", format_size(DEFAULT_MAX_OUTPUT_BYTES)),
            _ => String::new(),
        };
        format!("{}\n\n[Showing lines {first}-{last} of {total}{limit_note}. Use offset={} to continue.]", truncation.content, last + 1)
    } else if end < total {
        format!("{}\n\n[{} more lines in file. Use offset={} to continue.]", truncation.content, total - end, end + 1)
    } else {
        truncation.content.clone()
    };
    let shown_lines = if truncation.truncated { truncation.output_lines } else { end - start };
    Ok(AgentToolResult::text(output).with_details(json!({
        "path": shown,
        "totalLines": total,
        "firstLine": first,
        "lastLine": (first + shown_lines).saturating_sub(1),
        "truncation": truncation,
    })))
}

pub fn read_tool(env: ToolEnv) -> AgentTool {
    AgentTool::typed(
        "read",
        format!(
            "Read the contents of a file. Supports text files and images (jpg, png, gif, webp, bmp). Images are \
             sent to vision-capable models as attachments. For text files, output is truncated to \
             {DEFAULT_MAX_OUTPUT_LINES} lines or {}KB (whichever is hit first). Use offset/limit for large files. \
             When you need the full file, continue with offset until complete.",
            DEFAULT_MAX_OUTPUT_BYTES / 1024
        ),
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Path to the file to read"},
                "offset": {"type": "integer", "minimum": 0, "description": "Line number to start reading from"},
                "limit": {"type": "integer", "minimum": 1, "description": "Maximum number of lines to read"},
            },
            "required": ["path"],
        }),
        move |arguments: ReadArgs, _context: ToolContext| {
            let env = env.clone();
            async move {
                let path = env.resolve(&arguments.path);
                let shown = path.display().to_string();
                let metadata = tokio::fs::metadata(&path).await.map_err(|_| ToolError::new(format!("File not found: {shown}")))?;
                if metadata.is_dir() {
                    return Err(ToolError::new(format!("Path is a directory: {shown}. Use bash (ls) to list it.")));
                }
                let size = metadata.len();
                if size > MAX_SOURCE_IMAGE_BYTES as u64 {
                    let prefix = read_prefix(&path, IMAGE_SNIFF_BYTES).await?;
                    if let Some(family) = image_family(&prefix) {
                        let reason = unsupported_reason(&prefix).map(str::to_owned).unwrap_or_else(|| {
                            format!("source is {}, exceeding the {} processing limit", format_size(size as usize), format_size(MAX_SOURCE_IMAGE_BYTES))
                        });
                        return Ok(omitted_image(&shown, family, size, &reason));
                    }
                    if size > MAX_TEXT_FILE_BYTES {
                        return Err(ToolError::new(format!(
                            "{shown} is {}, too large to read at once. Use bash to read part of it, for example: \
                             sed -n '1,200p' {}",
                            format_size(size as usize),
                            arguments.path
                        )));
                    }
                }
                let data = tokio::fs::read(&path).await.map_err(|error| ToolError::new(format!("Could not read {shown}: {error}")))?;
                if let Some(reason) = unsupported_reason(&data) {
                    let family = image_family(&data).unwrap_or("image");
                    return Ok(omitted_image(&shown, family, size, reason));
                }
                if let Some(mime_type) = supported_mime(&data) {
                    return Ok(read_image(&env, &shown, data, mime_type).await);
                }
                let text = String::from_utf8(data).map_err(|_| {
                    ToolError::new(format!(
                        "{shown} is neither UTF-8 text nor a supported image ({}). Use bash to inspect it, for example: \
                         file {}",
                        format_size(size as usize),
                        arguments.path
                    ))
                })?;
                read_text(&arguments.path, &shown, &text, arguments.offset, arguments.limit)
            }
        },
    )
    .with_prompt_snippet("Read file contents")
    .with_prompt_guidelines(["Use read to examine files instead of cat or sed."])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::truncate::split_lines;
    use tau_ai::{CancellationToken, JsonObject};

    async fn run(tool: &AgentTool, arguments: serde_json::Value) -> Result<AgentToolResult, ToolError> {
        let arguments: JsonObject = arguments.as_object().cloned().unwrap();
        let checked = tool.check_arguments(&arguments).map_err(ToolError::new)?;
        tool.execute(checked, ToolContext::new("call", CancellationToken::new())).await
    }

    /// File work is done off the threads that run the session, so a read that takes its
    /// time holds nothing else up. A named pipe makes a read wait for as long as the test
    /// likes, and this runtime has one thread.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_read_that_waits_does_not_hold_up_everything_else() {
        use std::time::{Duration, Instant};

        let directory = tempfile::tempdir().unwrap();
        let pipe = directory.path().join("slow.txt");
        assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        // The writer comes when it is told to, or after five seconds. So a read done on the
        // runtime's own thread shows here as a late answer, not as a test that never ends.
        let (go, told) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            let _ = told.recv_timeout(Duration::from_secs(5));
            std::fs::write(pipe, "through the pipe\n").unwrap();
        });
        let tool = read_tool(ToolEnv::new(directory.path()));
        let started = Instant::now();
        let reading = tokio::spawn(async move { run(&tool, json!({"path": "slow.txt"})).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!reading.is_finished(), "nobody has written yet");
        assert!(started.elapsed() < Duration::from_secs(3), "everything else went on while the read waited");
        go.send(()).unwrap();
        assert_eq!(reading.await.unwrap().unwrap().text_content(), "through the pipe");
        writer.join().unwrap();
    }

    #[tokio::test]
    async fn text_is_read_whole_or_by_window_with_continuation_hints() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("f.txt"), "one\r\ntwo\nthree\nfour\n").unwrap();
        std::fs::write(directory.path().join("empty.txt"), "").unwrap();
        let tool = read_tool(ToolEnv::new(directory.path()));

        let whole = run(&tool, json!({"path": "f.txt"})).await.unwrap();
        assert_eq!(whole.text_content(), "one\ntwo\nthree\nfour");
        assert_eq!(whole.details["totalLines"], 4, "a final newline does not add a line");

        let window = run(&tool, json!({"path": "f.txt", "offset": 2, "limit": 2})).await.unwrap();
        assert_eq!(window.text_content(), "two\nthree\n\n[1 more lines in file. Use offset=4 to continue.]");
        assert_eq!((window.details["firstLine"].as_u64(), window.details["lastLine"].as_u64()), (Some(2), Some(3)));

        let last = run(&tool, json!({"path": "f.txt", "offset": 4})).await.unwrap();
        assert_eq!(last.text_content(), "four");
        let error = run(&tool, json!({"path": "f.txt", "offset": 5})).await.unwrap_err();
        assert_eq!(error.message, "Offset 5 is beyond end of file (4 lines total)");
        assert_eq!(run(&tool, json!({"path": "empty.txt"})).await.unwrap().text_content(), "[File is empty.]");
    }

    /// The scan replaces `split_lines(&text)` and `lines[start..end].join("\n")`. It agrees with
    /// them for every window of every awkward text, including the ones where the arithmetic was
    /// wrong before: a final line break, a file that is only breaks, a window that runs past the
    /// end, and a window of one line at the very last line.
    #[test]
    fn the_scan_finds_the_same_window_the_list_would() {
        // A line wider than the output limit, which is the case that names a length
        // without keeping the line.
        let wide = "x".repeat(300);
        let texts = [
            "",
            "\n",
            "\r",
            "a",
            "a\n",
            "a\nb",
            "one\r\ntwo\nthree\n",
            "\n\n",
            "\n\n\n",
            "a\n\n",
            "\na",
            "one\ntwo\nthree\nfour\n",
            "one\ntwo\nthree\nfour",
            "a\r\nb\r\nc",
            "\r\n",
            wide.as_str(),
            "é\n日本語\nend",
            "\nend",
        ];
        for text in texts {
            let text = text.replace("\r\n", "\n").replace('\r', "\n");
            let text = text.as_str();
            let list = split_lines(text);
            let scanned = Lines::new(text);
            assert_eq!(scanned.total, list.len(), "total lines of {text:?}");
            for start in 0..list.len() {
                for count in 1..=list.len() - start {
                    let joined = list[start..start + count].join("\n");
                    let (range, first_line) = scanned.window(start, count);
                    assert_eq!(&text[range.clone()], joined.as_str(), "window {start}+{count} of {text:?}");
                    assert_eq!(first_line, list[start].len(), "first line of window {start}+{count} of {text:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn long_files_are_truncated_with_the_next_offset() {
        let directory = tempfile::tempdir().unwrap();
        let body: String = (1..=2500).map(|n| format!("line {n}\n")).collect();
        std::fs::write(directory.path().join("long.txt"), body).unwrap();
        std::fs::write(directory.path().join("wide.txt"), "x".repeat(60 * 1024)).unwrap();
        let tool = read_tool(ToolEnv::new(directory.path()));
        let result = run(&tool, json!({"path": "long.txt"})).await.unwrap();
        let text = result.text_content();
        assert!(text.ends_with("line 2000\n\n[Showing lines 1-2000 of 2500. Use offset=2001 to continue.]"), "{}", &text[text.len() - 120..]);
        assert_eq!(result.details["truncation"]["truncatedBy"], "lines");
        let wide = run(&tool, json!({"path": "wide.txt"})).await.unwrap().text_content();
        assert!(wide.starts_with("[Line 1 is 60.0KB, exceeds 50.0KB limit. Use bash: sed -n '1p' wide.txt"), "{wide}");
    }

    #[tokio::test]
    async fn missing_binary_and_directory_paths_explain_themselves() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("blob.bin"), [0u8, 159, 146, 150, 255]).unwrap();
        let tool = read_tool(ToolEnv::new(directory.path()));
        let error = run(&tool, json!({"path": "nope.txt"})).await.unwrap_err();
        assert!(error.message.starts_with("File not found:"), "{}", error.message);
        let error = run(&tool, json!({"path": "."})).await.unwrap_err();
        assert!(error.message.starts_with("Path is a directory:"), "{}", error.message);
        let error = run(&tool, json!({"path": "blob.bin"})).await.unwrap_err();
        assert!(error.message.contains("neither UTF-8 text nor a supported image"), "{}", error.message);
        let error = run(&tool, json!({"path": "blob.bin", "limit": 0})).await.unwrap_err();
        assert!(error.message.contains("limit: must be at least 1"), "{}", error.message);
    }

    #[tokio::test]
    async fn images_are_attached_unless_the_model_cannot_see_them() {
        let directory = tempfile::tempdir().unwrap();
        let png = crate::tools::image::tests::encoded(8, 8, image::ImageFormat::Png);
        std::fs::write(directory.path().join("shot.dat"), &png).unwrap();
        let env = ToolEnv::new(directory.path());
        let tool = read_tool(env.clone());
        let result = run(&tool, json!({"path": "shot.dat"})).await.unwrap();
        assert_eq!(result.text_content(), "Read image file [image/png]");
        let ContentBlock::Image(image) = &result.content[1] else { panic!() };
        assert_eq!(image.mime_type, "image/png");
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(&image.data).unwrap(), png);
        assert_eq!(result.details["width"], 8);

        env.set_image_support(ImageSupport::Unsupported);
        let result = run(&tool, json!({"path": "shot.dat"})).await.unwrap();
        assert_eq!(result.content.len(), 1, "no image block for a text-only model");
        assert!(result.text_content().contains("[Image omitted: current model does not support image input."));
    }
}
