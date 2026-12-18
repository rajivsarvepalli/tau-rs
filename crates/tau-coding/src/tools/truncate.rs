//! Keeping tool output small enough for a model: at most 2,000 lines or 50 KB.

use serde::Serialize;

pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 50 * 1024;
pub const DEFAULT_MAX_OUTPUT_LINES: usize = 2_000;

/// Which limit cut the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TruncatedBy {
    Lines,
    Bytes,
}

/// A slice of some output and how it relates to the whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Truncation {
    #[serde(skip)]
    pub content: String,
    pub truncated: bool,
    pub truncated_by: Option<TruncatedBy>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    /// The kept tail starts in the middle of a line (only from `truncate_tail`).
    pub last_line_partial: bool,
    /// The first line alone is over the byte limit, so nothing was kept (only from
    /// `truncate_head`).
    pub first_line_exceeds_limit: bool,
    pub max_lines: usize,
    pub max_bytes: usize,
}

/// The lines of `content`. A final newline ends the last line; it does not start another.
pub fn split_lines(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = content.split('\n').collect();
    if content.ends_with('\n') {
        lines.pop();
    }
    lines
}

fn whole(content: &str, total_lines: usize, max_lines: usize, max_bytes: usize) -> Truncation {
    Truncation {
        content: content.to_owned(),
        truncated: false,
        truncated_by: None,
        total_lines,
        total_bytes: content.len(),
        output_lines: total_lines,
        output_bytes: content.len(),
        last_line_partial: false,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// Keep the beginning of `content` within the limits, cutting only at line ends.
pub fn truncate_head(content: &str, max_lines: usize, max_bytes: usize) -> Truncation {
    let lines = split_lines(content);
    let total_lines = lines.len();
    if total_lines <= max_lines && content.len() <= max_bytes {
        return whole(content, total_lines, max_lines, max_bytes);
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut bytes = 0;
    let mut truncated_by = TruncatedBy::Lines;
    for (index, line) in lines.iter().take(max_lines).enumerate() {
        let line_bytes = line.len() + usize::from(index > 0);
        if bytes + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            break;
        }
        kept.push(line);
        bytes += line_bytes;
    }
    let first_line_exceeds_limit = kept.is_empty() && lines.first().is_some_and(|line| line.len() > max_bytes);
    let output = kept.join("\n");
    Truncation {
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes: content.len(),
        output_lines: kept.len(),
        output_bytes: output.len(),
        content: output,
        last_line_partial: false,
        first_line_exceeds_limit,
        max_lines,
        max_bytes,
    }
}

/// The last `max_bytes` bytes of `text`, starting at a character boundary.
pub fn tail_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Keep the end of `content` within the limits. If even the last line is too long, keep its end.
pub fn truncate_tail(content: &str, max_lines: usize, max_bytes: usize) -> Truncation {
    let lines = split_lines(content);
    let total_lines = lines.len();
    if total_lines <= max_lines && content.len() <= max_bytes {
        return whole(content, total_lines, max_lines, max_bytes);
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut bytes = 0;
    let mut truncated_by = TruncatedBy::Lines;
    let mut last_line_partial = false;
    for line in lines.iter().rev() {
        if kept.len() >= max_lines {
            break;
        }
        let line_bytes = line.len() + usize::from(!kept.is_empty());
        if bytes + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            if kept.is_empty() {
                kept.push(tail_bytes(line, max_bytes));
                last_line_partial = true;
            }
            break;
        }
        kept.push(line);
        bytes += line_bytes;
    }
    kept.reverse();
    let output = kept.join("\n");
    Truncation {
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes: content.len(),
        output_lines: kept.len(),
        output_bytes: output.len(),
        content: output,
        last_line_partial,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// `512B`, `1.5KB`, `2.0MB`, `4.0GB`.
pub fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        // And no terabyte tier on purpose. The one thing here that can grow without bound is the
        // sum of the command logs `tau doctor` counts, and by the time that reaches 1024GB the
        // sentence a person needs is not the size of the pile, it is the path of the directory it
        // is in -- which is why the doctor row names the directory next to the number.
        format!("{:.1}GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_output_is_kept_whole() {
        let result = truncate_head("a\nb\n", 10, 100);
        assert!(!result.truncated);
        assert_eq!((result.total_lines, result.content.as_str()), (2, "a\nb\n"));
        assert_eq!(split_lines("a\nb"), ["a", "b"]);
        assert!(split_lines("").is_empty());
    }

    #[test]
    fn head_cuts_at_line_ends_by_lines_or_bytes() {
        let content = "one\ntwo\nthree\nfour";
        let by_lines = truncate_head(content, 2, 100);
        assert_eq!((by_lines.content.as_str(), by_lines.truncated_by), ("one\ntwo", Some(TruncatedBy::Lines)));
        assert_eq!((by_lines.total_lines, by_lines.output_lines), (4, 2));
        let by_bytes = truncate_head(content, 10, 8);
        assert_eq!((by_bytes.content.as_str(), by_bytes.truncated_by), ("one\ntwo", Some(TruncatedBy::Bytes)));
        let too_long = truncate_head("abcdefghij\nx", 10, 5);
        assert!(too_long.first_line_exceeds_limit && too_long.content.is_empty());
    }

    #[test]
    fn tail_keeps_the_end_and_clips_an_oversized_last_line() {
        let content = "one\ntwo\nthree\nfour\n";
        let by_lines = truncate_tail(content, 2, 100);
        assert_eq!((by_lines.content.as_str(), by_lines.truncated_by), ("three\nfour", Some(TruncatedBy::Lines)));
        let by_bytes = truncate_tail(content, 10, 10);
        assert_eq!(by_bytes.content, "three\nfour");
        assert_eq!(by_bytes.truncated_by, Some(TruncatedBy::Bytes));
        let clipped = truncate_tail("short\nabcdefghéj", 10, 4);
        assert!(clipped.last_line_partial);
        assert_eq!(clipped.content, "héj");
        let clipped = truncate_tail("short\nabcdefghéj", 10, 2);
        assert_eq!(clipped.content, "j", "the cut lands on a character boundary");
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(format_size(512), "512B");
        assert_eq!(format_size(1536), "1.5KB");
        assert_eq!(format_size(50 * 1024), "50.0KB");
        assert_eq!(format_size(2 * 1024 * 1024), "2.0MB");
        assert_eq!(format_size(1024 * 1024 * 1024), "1.0GB");
        assert_eq!(format_size(1024 * 1024 * 1024 - 1), "1024.0MB", "the tier changes at a gigabyte and nowhere else");
        // The number a person reads is the number of digits they can hold in their head: a file
        // that is really 256 megabytes is not served by being called 262144 kilobytes, and one
        // that is really two gigabytes is not served by being called 2048.0MB.
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.0GB");
        assert_eq!(format_size(4_768_371_584), "4.4GB");
    }
}
