//! Offline report view. Session text goes in escaped HTML, never in the fixed script.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use base64::Engine;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};
use sha2::{Digest, Sha256};
use tau_agent::AgentMessage;
use tau_agent::session::{EntryKind, EntryLabel, SessionEntry};
use tau_ai::{AssistantContent, AssistantMessage, ContentBlock, ImageContent, StopReason, ToolResultMessage, UserContent};

use super::{ExportMeta, pretty_json, stats_line};
use crate::session::{tree_entry_title, tree_layout};
use crate::session_manager::format_time;
use crate::stats::{format_cost, format_tokens};

const STYLE: &str = include_str!("session.css");
const SCRIPT: &str = include_str!("session.js");
const CONTROLS: &str = r#"<div id="controls" class="controls" hidden>
<label>Theme <select id="appearance"><option value="auto">System</option><option value="light">Light</option><option value="dark">Dark</option></select></label>
<label>Filter <input id="search" type="search"></label>
<label><input id="show-tool" type="checkbox" checked> Tools</label>
<label><input id="show-event" type="checkbox" checked> Events</label>
<button id="expand" type="button">Expand all</button><button id="collapse" type="button">Collapse all</button>
</div>"#;

fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            ch => escaped.push(ch),
        }
    }
    escaped
}

fn markdown(text: &str) -> String {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut links = Vec::new();
    let events = Parser::new_ext(text, options).filter_map(|event| match event {
        Event::Html(raw) | Event::InlineHtml(raw) => Some(Event::Text(raw)),
        Event::Start(Tag::Image { .. }) | Event::End(TagEnd::Image) => None,
        Event::Start(Tag::Link { ref dest_url, .. }) => {
            // Only explicit web/mail links. Relative or other destinations become text.
            let linked = reqwest::Url::parse(dest_url).is_ok_and(|url| matches!(url.scheme(), "https" | "http" | "mailto"));
            links.push(linked);
            linked.then_some(event)
        }
        Event::End(TagEnd::Link) => links.pop().unwrap_or(false).then_some(event),
        event => Some(event),
    });
    let mut rendered = String::new();
    html::push_html(&mut rendered, events);
    rendered
}

fn image_markup(image: &ImageContent) -> String {
    if matches!(image.mime_type.as_str(), "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp") {
        format!("<img loading=\"lazy\" alt=\"Attached image\" src=\"data:{};base64,{}\">", image.mime_type, escape(&image.data))
    } else {
        "<span>[Unsupported image]</span>".to_owned()
    }
}

fn blocks(blocks: &[ContentBlock]) -> String {
    let mut rendered = String::new();
    for block in blocks {
        match block {
            ContentBlock::Text(text) => {
                let _ = write!(rendered, "<pre>{}</pre>", escape(&text.text));
            }
            ContentBlock::Image(image) => rendered.push_str(&image_markup(image)),
        }
    }
    rendered
}

fn details(class: &str, group: &str, summary: &str, inner: &str) -> String {
    format!("<details class=\"{class}\" data-fold=\"{group}\"><summary>{}</summary><div class=\"inner\">{inner}</div></details>", escape(summary))
}

fn turn(class: &str, role: &str, body: &str) -> String {
    format!("<div class=\"{class}\"><div class=\"role\">{}</div><div class=\"body\">{body}</div></div>", escape(role))
}

fn user(content: &UserContent) -> String {
    let mut body = escape(&content.text());
    for image in content.images() {
        body.push_str("<br>");
        body.push_str(&image_markup(image));
    }
    body
}

fn call_summary(name: &str, arguments: &tau_ai::JsonObject) -> String {
    let hint = ["command", "path", "pattern", "query", "url"].iter().find_map(|key| arguments.get(*key).and_then(|value| value.as_str()));
    match hint {
        Some(hint) => format!("{name}: {}", hint.lines().next().unwrap_or_default()),
        None => name.to_owned(),
    }
}

fn assistant(message: &AssistantMessage, results: &HashMap<&str, &ToolResultMessage>) -> String {
    let mut body = String::new();
    for block in &message.content {
        match block {
            AssistantContent::Text(text) => body.push_str(&markdown(&text.text)),
            AssistantContent::Thinking(thought) if !thought.thinking.trim().is_empty() => {
                body.push_str(&details("thinking", "thinking", "Thinking", &format!("<pre>{}</pre>", escape(&thought.thinking))));
            }
            AssistantContent::Thinking(_) => {}
            AssistantContent::ToolCall(call) => {
                let mut inner = format!("<pre>{}</pre>", escape(&pretty_json(&call.arguments)));
                let result = results.get(call.id.as_str());
                if let Some(result) = result {
                    inner.push_str(&blocks(&result.content));
                }
                let failed = result.is_some_and(|result| result.is_error);
                let summary = format!("{}{}", call_summary(&call.name, &call.arguments), if failed { " (failed)" } else { "" });
                body.push_str(&details(if failed { "tool failed" } else { "tool" }, "tool", &summary, &inner));
            }
        }
    }
    if let Some(error) = message.error_message.as_deref().filter(|_| message.stop_reason.is_failure()) {
        let label = if message.stop_reason == StopReason::Aborted { "Stopped" } else { "Error" };
        let _ = write!(body, "<p class=\"error\">{label}: {}</p>", escape(error));
    }
    body
}

/// One visible record, with the group used by filters. Non-displayed extension data and
/// branch navigation records never reach the HTML except in an explicit JSONL attachment.
fn fragment(entry: &SessionEntry, results: &HashMap<&str, &ToolResultMessage>) -> Option<String> {
    Some(match &entry.kind {
        EntryKind::Message { message } => match message.as_ref() {
            AgentMessage::User(message) => turn("user", "You", &user(&message.content)),
            AgentMessage::Assistant(message) => turn("assistant", "Tau", &assistant(message, results)),
            AgentMessage::ToolResult(result) => {
                let class = if result.is_error { "tool failed" } else { "tool" };
                details(class, "tool", &format!("{} result", result.tool_name), &blocks(&result.content))
            }
            AgentMessage::BashExecution(bash) => {
                let private = if bash.exclude_from_context { " (not shown to the model)" } else { "" };
                let title = format!("You ran: {}{private}", bash.command);
                details("tool", "tool", &title, &format!("<pre>{}</pre>", escape(&bash.output)))
            }
            AgentMessage::Custom(message) if message.display => turn("user", &message.custom_type, &user(&message.content)),
            _ => return None,
        },
        EntryKind::CustomMessage { custom_type, content, display: true, .. } => turn("user", custom_type, &user(content)),
        EntryKind::Compaction { summary, .. } => details("note", "event", "Earlier context was compacted into this summary", &markdown(summary)),
        EntryKind::BranchSummary { summary, .. } => details("note", "event", "Summary of another branch", &markdown(summary)),
        EntryKind::ModelChange { provider, model } => {
            let model = provider.as_ref().map_or_else(|| model.clone(), |provider| format!("{provider}/{model}"));
            format!("<p class=\"note\">Model: {}</p>", escape(&model))
        }
        EntryKind::ThinkingLevelChange { thinking_level } => {
            format!("<p class=\"note\">Thinking level: {}</p>", escape(thinking_level.as_deref().unwrap_or("unavailable")))
        }
        _ => return None,
    })
}

fn visible_group(entry: &SessionEntry) -> Option<&'static str> {
    if entry.is_context_only() {
        return None;
    }
    Some(match &entry.kind {
        EntryKind::Message { message } => match message.as_ref() {
            AgentMessage::User(_) => "message",
            AgentMessage::Assistant(message) if message.has_tool_calls() && message.text().trim().is_empty() && message.thinking_text().trim().is_empty() => {
                "tool"
            }
            AgentMessage::Assistant(_) => "message",
            AgentMessage::ToolResult(_) | AgentMessage::BashExecution(_) => "tool",
            AgentMessage::Custom(_) => "message",
            _ => return None,
        },
        EntryKind::CustomMessage { .. } => "message",
        EntryKind::Compaction { .. } | EntryKind::BranchSummary { .. } | EntryKind::ModelChange { .. } | EntryKind::ThinkingLevelChange { .. } => "event",
        _ => return None,
    })
}

fn tree_title(entry: &SessionEntry) -> String {
    match &entry.kind {
        EntryKind::ModelChange { model, .. } => format!("Model: {model}"),
        EntryKind::ThinkingLevelChange { thinking_level } => format!("Thinking level: {}", thinking_level.as_deref().unwrap_or("unavailable")),
        EntryKind::Message { message } if message.as_tool_result().is_some() => {
            message.as_tool_result().map(|result| format!("{} result", result.tool_name)).unwrap_or_default()
        }
        _ => tree_entry_title(entry),
    }
}

fn tree(entries: &[SessionEntry], path: &[SessionEntry], labels: &HashMap<String, EntryLabel>, targets: &HashMap<&str, usize>) -> String {
    let active: HashSet<_> = path.iter().map(|entry| entry.id.as_str()).collect();
    let mut out = String::from("<ol class=\"tree\">\n");
    for (index, indent) in tree_layout(entries) {
        let entry = &entries[index];
        let Some(group) = visible_group(entry) else { continue };
        let title = escape(&tree_title(entry));
        let depth = indent.min(8);
        let _ = write!(out, "<li data-row=\"{group}\" style=\"padding-inline-start:{depth}rem\">");
        let here = active.contains(entry.id.as_str());
        let side = if here { "Active path" } else { "Other branch" };
        let time = escape(&format_time(entry.timestamp));
        let bookmark = labels.get(&entry.id).map(|label| format!(" · {}", escape(&label.label))).unwrap_or_default();
        let note = format!("<span class=\"row-meta\">{side} · {time}{bookmark}</span>");
        if let Some(target) = targets.get(entry.id.as_str()) {
            let _ = write!(out, "<a href=\"#entry-{target}\">{title}</a>{note}");
        } else if let Some(body) = fragment(entry, &HashMap::new()) {
            let _ = write!(out, "<details><summary>{title}{note}</summary><div class=\"inner\">{body}</div></details>");
        }
        out.push_str("</li>\n");
    }
    out.push_str("</ol>");
    out
}

fn usage(meta: &ExportMeta) -> String {
    let stats = &meta.stats;
    let fresh = stats.input_tokens.saturating_sub(stats.cached_input_tokens).saturating_sub(stats.cache_write_tokens);
    let tokens =
        [("Fresh input", fresh), ("Cache reads", stats.cached_input_tokens), ("Cache writes", stats.cache_write_tokens), ("Output", stats.output_tokens)];
    let maximum = tokens.iter().map(|(_, count)| *count).max().unwrap_or(0).max(1);
    let mut body = String::from("<p class=\"note\">Usage of the active branch, including summary requests when recorded.</p><dl class=\"stats\">");
    let items = [
        ("Turns", stats.turn_count.to_string()),
        ("Model responses", stats.assistant_message_count.to_string()),
        ("Tool calls", stats.tool_call_count.to_string()),
        ("Total input tokens", format_tokens(stats.input_tokens)),
        ("Output tokens", format_tokens(stats.output_tokens)),
        ("Cache hit rate", stats.cache_hit_rate().map_or_else(|| "Not reported".to_owned(), |rate| format!("{:.1}%", rate * 100.0))),
        ("Estimated cost", stats.estimated_cost.map_or_else(|| "Not available".to_owned(), format_cost)),
        ("Output speed", stats.output_tokens_per_second().map_or_else(|| "Not reported".to_owned(), |rate| format!("{rate:.1} tokens/s"))),
        ("Time to first output", stats.average_time_to_first_output_ms().map_or_else(|| "Not reported".to_owned(), |ms| format!("{ms:.0} ms"))),
    ];
    for (label, value) in items {
        let _ = write!(body, "<div><dt>{label}</dt><dd>{}</dd></div>", escape(&value));
    }
    body.push_str("</dl><h3>Tokens by kind</h3><ul class=\"usage-bars\">");
    for (label, count) in tokens {
        let _ = write!(
            body,
            "<li><span>{label}</span><meter min=\"0\" max=\"{maximum}\" value=\"{count}\" aria-label=\"{label}\"></meter><span>{count}</span></li>"
        );
    }
    body.push_str("</ul>");
    body
}

pub(super) fn render(
    meta: &ExportMeta,
    entries: &[SessionEntry],
    path: &[SessionEntry],
    labels: &HashMap<String, EntryLabel>,
    jsonl: Option<&str>,
    system: Option<&str>,
) -> String {
    let mut targets = HashMap::new();
    let mut calls = HashMap::new();
    let mut answers: HashMap<&str, HashMap<&str, &ToolResultMessage>> = HashMap::new();
    let mut result_to_call = HashMap::new();
    // Active tool results link back to their own assistant row, even when a later turn
    // reuses the ID. Don't duplicate result text or images in the tree.
    for entry in path {
        let Some(message) = entry.message() else { continue };
        if let Some(assistant) = message.as_assistant() {
            calls.clear();
            calls.extend(assistant.tool_calls().map(|call| (call.id.as_str(), entry.id.as_str())));
        } else if let Some(result) = message.as_tool_result()
            && let Some(caller) = calls.remove(result.tool_call_id.as_str())
        {
            answers.entry(caller).or_default().insert(&result.tool_call_id, result);
            result_to_call.insert(entry.id.as_str(), caller);
        }
    }
    let empty = HashMap::new();
    let mut transcript = String::new();
    for entry in path {
        if result_to_call.contains_key(entry.id.as_str()) {
            continue;
        }
        let Some(group) = visible_group(entry) else { continue };
        let Some(body) = fragment(entry, answers.get(entry.id.as_str()).unwrap_or(&empty)) else { continue };
        let position = targets.len();
        targets.insert(entry.id.as_str(), position);
        let _ = writeln!(transcript, "<article class=\"transcript-row\" id=\"entry-{position}\" data-row=\"{group}\">{body}</article>");
    }
    for (result, caller) in result_to_call {
        if let Some(&anchor) = targets.get(caller) {
            targets.insert(result, anchor);
        }
    }
    let system_text = system.map_or_else(String::new, |system| {
        details("system", "system", "Current system prompt at export time (may include private instructions)", &format!("<pre>{}</pre>", escape(system)))
    });
    let download = jsonl.map_or_else(String::new, |text| {
        let encoded = base64::engine::general_purpose::STANDARD.encode(text);
        format!("<a download=\"tau-session.jsonl\" href=\"data:application/x-ndjson;base64,{encoded}\">Download JSONL</a>")
    });
    // The HTML parser normalizes line endings before checking the policy hash.
    let script = SCRIPT.replace("\r\n", "\n").replace('\r', "\n");
    let script_hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(script.as_bytes()));
    let title = escape(&meta.title);
    let model = escape(&meta.model);
    let created = escape(&format_time(meta.created_at));
    let cwd = escape(&meta.cwd);
    let stats = escape(&stats_line(meta));
    let session = escape(&meta.session_id);
    let branches = tree(entries, path, labels, &targets);
    let usage = usage(meta);
    let include_jsonl = if jsonl.is_some() { "yes" } else { "no" };
    let include_system = if system.is_some() { "yes" } else { "no" };
    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; base-uri 'none'; form-action 'none'; img-src data:; style-src 'unsafe-inline'; script-src 'sha256-{script_hash}'">
<title>{title}</title>
<style>{STYLE}</style>
</head>
<body>
<main>
<header><h1>{title}</h1><div class="meta"><p>{model} · {created}</p><p>{cwd}</p><p>{stats}</p><p>Session {session}</p></div></header>
<nav class="nav" aria-label="Session views"><a data-panel-link href="#transcript">Transcript</a><a data-panel-link href="#tree">Tree</a><a data-panel-link href="#usage">Usage</a>{download}</nav>
{CONTROLS}
<section data-panel id="transcript"><h2>Transcript</h2>{system_text}{transcript}<p data-empty hidden>No matching entries.</p></section>
<section data-panel id="tree"><h2>Session tree</h2>{branches}<p data-empty hidden>No matching entries.</p></section>
<section data-panel id="usage"><h2>Usage</h2>{usage}</section>
<footer>Contains the active transcript and visible branches. Full JSONL: {include_jsonl}. Current system prompt: {include_system}.</footer>
</main>
<script>{script}</script>
</body>
</html>
"##
    )
}
