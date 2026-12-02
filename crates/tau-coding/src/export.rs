//! Exporting a session: a self-contained HTML page, Markdown, or the raw JSONL.
//!
//! The active transcript includes what compaction has summarized; HTML also shows the
//! visible branch tree. Private attachments are explicit opt-ins.

mod html;

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use tau_agent::AgentMessage;
use tau_agent::session::{
    EntryKind, JsonlSessionStorage, Leaf, SESSION_FORMAT_VERSION, SessionEntry, SessionHeader, SessionState, SessionStorage, detach_missing_parents,
    entry_to_line,
};
use tau_ai::{AssistantContent, ContentBlock, ToolResultMessage};

use crate::catalog::Catalog;
use crate::commands::{ExportFormat, HtmlExportOptions};
use crate::fsutil::write_private_atomic;
use crate::session::{CodingSession, SessionError};
use crate::session_manager::format_time;
use crate::stats::{SessionStats, calculate_session_stats, format_cost, format_tokens};

/// What an export says about the session besides its messages.
#[derive(Debug, Clone)]
pub struct ExportMeta {
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub model: String,
    /// Unix milliseconds.
    pub created_at: i64,
    pub stats: SessionStats,
}

fn pretty_json(value: &impl serde::Serialize) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

/// The tool results that answer the assistant message at `index`: the results between it and
/// the next assistant message. Call ids are only unique within one response for some models,
/// so results are matched to the turn they follow, not looked up across the whole session.
fn results_of(path: &[SessionEntry], index: usize) -> HashMap<&str, &ToolResultMessage> {
    path[index + 1..]
        .iter()
        .filter_map(|entry| entry.message())
        .take_while(|message| message.as_assistant().is_none())
        .filter_map(|message| message.as_tool_result())
        .map(|result| (result.tool_call_id.as_str(), result))
        .collect()
}

fn stats_line(meta: &ExportMeta) -> String {
    let stats = &meta.stats;
    let mut parts = vec![
        format!("{} turns", stats.turn_count),
        format!("{} tool calls", stats.tool_call_count),
        format!("{} tokens in", format_tokens(stats.input_tokens)),
        format!("{} out", format_tokens(stats.output_tokens)),
    ];
    if let Some(cost) = stats.estimated_cost {
        parts.push(format!("about {}", format_cost(cost)));
    }
    parts.join(" · ")
}

/// Render an active path as one HTML report, with no private attachments.
pub fn render_html(meta: &ExportMeta, path: &[SessionEntry]) -> String {
    html::render(meta, path, path, &HashMap::new(), None, None)
}

// ----- Markdown -----

/// A code fence longer than any run of backticks in `text`, so the text cannot close it.
fn fenced(text: &str, language: &str) -> String {
    let mut longest = 0;
    let mut current = 0;
    for ch in text.chars() {
        current = if ch == '`' { current + 1 } else { 0 };
        longest = longest.max(current);
    }
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}{language}\n{}\n{fence}", text.trim_end_matches('\n'))
}

fn blocks_text(blocks: &[ContentBlock]) -> String {
    let parts: Vec<String> = blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.text.clone(),
            ContentBlock::Image(image) => format!("[image: {}]", image.mime_type),
        })
        .collect();
    parts.join("\n")
}

/// A session branch as Markdown.
pub fn render_markdown(meta: &ExportMeta, path: &[SessionEntry]) -> String {
    let mut out = format!(
        "# {}\n\n- Model: {}\n- Working directory: {}\n- Started: {}\n- {}\n- Session: {}\n",
        meta.title,
        meta.model,
        meta.cwd,
        format_time(meta.created_at),
        stats_line(meta),
        meta.session_id
    );
    let mut section = |heading: &str, body: &str| out.push_str(&format!("\n## {heading}\n\n{}\n", body.trim_end()));
    for (index, entry) in path.iter().enumerate() {
        match &entry.kind {
            EntryKind::Message { message } => match message.as_ref() {
                AgentMessage::User(user) => {
                    let images = user.content.images().len();
                    let note = if images > 0 { format!("\n\n[{images} image(s) attached]") } else { String::new() };
                    section("You", &format!("{}{note}", user.text()));
                }
                AgentMessage::Assistant(assistant) => {
                    let results = results_of(path, index);
                    let mut body = String::new();
                    for block in &assistant.content {
                        match block {
                            AssistantContent::Text(text) => body.push_str(&format!("{}\n\n", text.text.trim_end())),
                            AssistantContent::Thinking(thinking) if thinking.thinking.trim().is_empty() => {}
                            AssistantContent::Thinking(thinking) => {
                                let quoted: Vec<String> = thinking.thinking.lines().map(|line| format!("> {line}")).collect();
                                body.push_str(&format!("> **Thinking**\n{}\n\n", quoted.join("\n")));
                            }
                            AssistantContent::ToolCall(call) => {
                                body.push_str(&format!("**Tool call: {}**\n\n{}\n\n", call.name, fenced(&pretty_json(&call.arguments), "json")));
                                if let Some(result) = results.get(call.id.as_str()) {
                                    let status = if result.is_error { "failed" } else { "ok" };
                                    body.push_str(&format!("Result ({status}):\n\n{}\n\n", fenced(&blocks_text(&result.content), "")));
                                }
                            }
                        }
                    }
                    if let Some(error) = assistant.error_message.as_deref().filter(|_| assistant.stop_reason.is_failure()) {
                        body.push_str(&format!("**Error:** {error}\n"));
                    }
                    section("Tau", &body);
                }
                AgentMessage::BashExecution(bash) => section("You ran", &format!("{}\n\n{}", fenced(&bash.command, "bash"), fenced(&bash.output, ""))),
                AgentMessage::Custom(custom) if custom.display => section(&custom.custom_type, &custom.content.text()),
                _ => {}
            },
            EntryKind::CustomMessage { custom_type, content, display: true, .. } => section(custom_type, &content.text()),
            EntryKind::Compaction { summary, .. } => section("Summary of earlier context", summary),
            EntryKind::BranchSummary { summary, .. } => section("Summary of another branch", summary),
            _ => {}
        }
    }
    out
}

// ----- JSONL -----

/// The whole session, every branch, in the format of a session file.
pub fn render_jsonl(header: &SessionHeader, entries: &[SessionEntry]) -> Result<String, SessionError> {
    if header.version > SESSION_FORMAT_VERSION {
        return Err(SessionError::Invalid(format!("Cannot attach version {} JSONL with this build of Tau.", header.version)));
    }
    let mut header = header.clone();
    // Parsed older entries have been migrated and are written in the current format.
    header.version = SESSION_FORMAT_VERSION;
    let mut out = serde_json::to_string(&header).map_err(|error| SessionError::Invalid(error.to_string()))?;
    out.push('\n');
    for entry in entries {
        out.push_str(&entry_to_line(entry)?);
    }
    Ok(out)
}

fn destination_for(cwd: &Path, session_id: &str, format: ExportFormat, destination: Option<&Path>) -> PathBuf {
    let short: String = session_id.chars().take(8).map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' { ch } else { '_' }).collect();
    let default_name = format!("tau-session-{short}.{}", format.extension());
    match destination {
        None => cwd.join(default_name),
        Some(path) => {
            let path = if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) };
            if path.is_dir() { path.join(default_name) } else { path }
        }
    }
}

/// Resolve existing aliases and normalize the missing suffix without creating it.
fn write_location(path: &Path) -> io::Result<PathBuf> {
    let mut existing = path;
    let mut missing = Vec::new();
    loop {
        match existing.canonicalize() {
            Ok(mut resolved) => {
                for name in missing.into_iter().rev() {
                    if name == ".." {
                        resolved.pop();
                    } else if name != "." {
                        resolved.push(name);
                    }
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                // An unresolved link may point at the other path. Do not guess its identity.
                if !matches!(std::fs::symlink_metadata(existing), Err(ref error) if error.kind() == ErrorKind::NotFound) {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
        let (Some(component), Some(parent)) = (existing.components().next_back(), existing.parent()) else {
            return Err(io::Error::new(ErrorKind::NotFound, "no existing directory"));
        };
        missing.push(component.as_os_str());
        existing = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    }
}

fn same_export_location(source: &Path, destination: &Path) -> io::Result<bool> {
    let regular = |path: &Path| match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(ErrorKind::InvalidInput, "not a regular file")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    };
    if regular(source)? && regular(destination)? {
        return same_file::is_same_file(source, destination);
    }
    let (source, destination) = (write_location(source)?, write_location(destination)?);
    // When either path is missing, the file system cannot resolve its spelling for us.
    Ok(source == destination || source.as_os_str().eq_ignore_ascii_case(destination.as_os_str()))
}

/// The destination and a warning to surface to the person exporting, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportReport {
    pub path: PathBuf,
    pub warning: Option<&'static str>,
}

fn sharing_warning(entries: &[SessionEntry], format: ExportFormat, html: HtmlExportOptions) -> Option<&'static str> {
    if html.include_system || html.include_jsonl {
        return Some("This export includes an attachment that may contain private content. Review it before sharing.");
    }
    if format == ExportFormat::Jsonl {
        return Some("Review the JSONL before sharing: it can contain hidden entries and summaries.");
    }
    if entries.iter().any(|entry| entry.is_context_only() || matches!(entry.kind, EntryKind::BranchSummary { .. } | EntryKind::Compaction { .. })) {
        let review = if format == ExportFormat::Html {
            "Review Transcript and Tree before sharing: visible messages and summaries can quote hidden context."
        } else {
            "Review the transcript before sharing: visible messages and summaries can quote hidden context."
        };
        return Some(review);
    }
    None
}

struct ExportDocument<'a> {
    meta: &'a ExportMeta,
    header: &'a SessionHeader,
    state: &'a SessionState,
    entries: &'a [SessionEntry],
    system_prompt: Option<&'a str>,
    source_file: Option<&'a Path>,
    imported_from: Option<&'a Path>,
}

impl ExportDocument<'_> {
    fn write(&self, format: ExportFormat, base: &Path, destination: Option<&Path>, html: HtmlExportOptions) -> Result<ExportReport, SessionError> {
        html.check_format(format).map_err(SessionError::Invalid)?;
        if self.entries.is_empty() {
            return Err(SessionError::Invalid("There is nothing to export yet.".to_owned()));
        }
        let path = destination_for(base, &self.meta.session_id, format, destination);
        let text = match format {
            ExportFormat::Html => {
                let system = if html.include_system {
                    Some(self.system_prompt.ok_or_else(|| SessionError::Invalid("--include-system requires an open session; use /export.".to_owned()))?)
                } else {
                    None
                };
                let jsonl = html.include_jsonl.then(|| self.jsonl()).transpose()?;
                html::render(self.meta, self.entries, &self.state.path, &self.state.labels, jsonl.as_deref(), system)
            }
            ExportFormat::Markdown => render_markdown(self.meta, &self.state.path),
            ExportFormat::Jsonl => self.jsonl()?,
        };
        for source in [self.source_file, self.imported_from].into_iter().flatten() {
            let same = same_export_location(source, &path)
                .map_err(|error| SessionError::Invalid(format!("Could not check that the export destination is separate from the session file: {error}")))?;
            if same {
                return Err(SessionError::Invalid("Choose an export destination other than the original session file.".to_owned()));
            }
        }
        write_private_atomic(&path, text.as_bytes()).map_err(|error| SessionError::Invalid(format!("Could not write {}: {error}", path.display())))?;
        let warning = sharing_warning(if format == ExportFormat::Markdown { &self.state.path } else { self.entries }, format, html);
        Ok(ExportReport { path, warning })
    }

    fn jsonl(&self) -> Result<String, SessionError> {
        render_jsonl(self.header, self.entries)
    }
}

/// Export a session file without opening the session: no provider or credentials are needed.
/// A relative or missing destination is resolved against `base`.
pub async fn export_session_file(
    catalog: &Catalog,
    file: &Path,
    format: ExportFormat,
    destination: Option<&Path>,
    base: &Path,
) -> Result<PathBuf, SessionError> {
    export_session_file_with_options(catalog, file, format, destination, base, HtmlExportOptions::default()).await
}

/// Export a saved session, optionally with a downloadable copy of all its entries.
pub async fn export_session_file_with_options(
    catalog: &Catalog,
    file: &Path,
    format: ExportFormat,
    destination: Option<&Path>,
    base: &Path,
    html: HtmlExportOptions,
) -> Result<PathBuf, SessionError> {
    Ok(export_session_file_report(catalog, file, format, destination, base, html).await?.path)
}

/// Export a file and report whether the result warrants review before sharing.
pub async fn export_session_file_report(
    catalog: &Catalog,
    file: &Path,
    format: ExportFormat,
    destination: Option<&Path>,
    base: &Path,
    html: HtmlExportOptions,
) -> Result<ExportReport, SessionError> {
    let read = JsonlSessionStorage::new(file, None).read().await?;
    let mut entries = read.entries;
    detach_missing_parents(&mut entries);
    let state = SessionState::from_entries(&entries, Leaf::Last).map_err(|error| SessionError::Invalid(error.to_string()))?;
    let stem = file.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
    let pricing = |provider: &str, model: &str, prompt_tokens: u64| catalog.provider(provider).and_then(|entry| entry.cost_for(model, prompt_tokens));
    let model = match (&state.provider, &state.model) {
        (Some(provider), Some(model)) => format!("{provider}/{model}"),
        (None, Some(model)) => model.clone(),
        _ => "unknown model".to_owned(),
    };
    let header = read.header.unwrap_or_else(|| {
        let mut header = SessionHeader::new(stem, None);
        header.created_at = entries.first().map_or(0, |entry| entry.timestamp);
        for entry in &entries {
            if let EntryKind::SessionInfo { cwd, created_at, .. } = &entry.kind {
                header.cwd.clone_from(cwd);
                if let Some(created_at) = created_at {
                    header.created_at = *created_at;
                }
                if cwd.is_some() || created_at.is_some() {
                    break;
                }
            }
        }
        header
    });
    let meta = ExportMeta {
        session_id: header.id.clone(),
        title: state.name.clone().unwrap_or_else(|| "Tau session".to_owned()),
        cwd: header.cwd.clone().unwrap_or_default(),
        model,
        created_at: header.created_at,
        stats: calculate_session_stats(&state.path, &pricing),
    };
    ExportDocument { meta: &meta, header: &header, state: &state, entries: &entries, system_prompt: None, source_file: Some(file), imported_from: None }.write(
        format,
        base,
        destination,
        html,
    )
}

impl CodingSession {
    /// Write the session to a file and return its path. Without a destination the file goes
    /// into the working directory.
    pub fn export(&self, format: ExportFormat, destination: Option<&Path>) -> Result<PathBuf, SessionError> {
        self.export_with_options(format, destination, HtmlExportOptions::default())
    }

    /// Export the session with the requested HTML attachments, if any.
    pub fn export_with_options(&self, format: ExportFormat, destination: Option<&Path>, html: HtmlExportOptions) -> Result<PathBuf, SessionError> {
        Ok(self.export_report(format, destination, html)?.path)
    }

    /// The same as exporting with options, with a warning for the frontend to display.
    pub fn export_report(&self, format: ExportFormat, destination: Option<&Path>, html: HtmlExportOptions) -> Result<ExportReport, SessionError> {
        let (meta, header, state, entries, system_prompt, source_file, imported_from) = {
            let core = self.core();
            let pricing =
                |provider: &str, model: &str, prompt_tokens: u64| core.catalog.provider(provider).and_then(|entry| entry.cost_for(model, prompt_tokens));
            let meta = ExportMeta {
                title: core.state.name.clone().unwrap_or_else(|| "Tau session".to_owned()),
                cwd: self.cwd().display().to_string(),
                model: core.selection.model_ref().key(),
                created_at: core.header.created_at,
                stats: calculate_session_stats(&core.state.path, &pricing),
                session_id: core.header.id.clone(),
            };
            let system_prompt = html.include_system.then(|| core.system.text.clone());
            let source_file = core.storage.path().map(Path::to_path_buf);
            (meta, core.header.clone(), core.state.clone(), core.entries.clone(), system_prompt, source_file, core.imported_from.clone())
        };
        ExportDocument {
            meta: &meta,
            header: &header,
            state: &state,
            entries: &entries,
            system_prompt: system_prompt.as_deref(),
            source_file: source_file.as_deref(),
            imported_from: imported_from.as_deref(),
        }
        .write(format, self.cwd(), destination, html)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tau_ai::{AssistantMessage, TextContent, ThinkingContent, ToolCall};

    fn entry(kind: EntryKind) -> SessionEntry {
        SessionEntry::new(None, kind)
    }

    fn message(message: AgentMessage) -> SessionEntry {
        entry(EntryKind::Message { message: Arc::new(message) })
    }

    fn sample() -> (ExportMeta, Vec<SessionEntry>) {
        let mut assistant = AssistantMessage::new("api", "anthropic", "claude");
        assistant.content = vec![
            AssistantContent::Thinking(ThinkingContent::new("let me <think>")),
            AssistantContent::Text(TextContent::new("Here is **the fix**:\n\n```rust\nfn main() {}\n```\n\n<script>alert(1)</script>")),
            AssistantContent::ToolCall(ToolCall::new("c1", "bash", serde_json::json!({"command": "ls -la"}).as_object().cloned().unwrap())),
        ];
        let result = ToolResultMessage::new("c1", "bash", vec![ContentBlock::text("a.txt\n```\nb.txt")], false);
        // A later turn that uses the same call id again, as some models do.
        let mut again = AssistantMessage::new("api", "anthropic", "claude");
        again.content = vec![AssistantContent::ToolCall(ToolCall::new("c1", "read", serde_json::json!({"path": "z.rs"}).as_object().cloned().unwrap()))];
        let second = ToolResultMessage::new("c1", "read", vec![ContentBlock::text("contents of z")], false);
        let path = vec![
            message(AgentMessage::user("fix <b>this</b> & that")),
            message(AgentMessage::Assistant(assistant)),
            message(AgentMessage::ToolResult(result)),
            message(AgentMessage::Assistant(again)),
            message(AgentMessage::ToolResult(second)),
            entry(EntryKind::Compaction {
                summary: "## Goal\nship".into(),
                first_kept_entry_id: None,
                tokens_before: None,
                usage: None,
                provider: None,
                model: None,
                response_provider: None,
                replaces_entry_ids: None,
            }),
        ];
        let meta = ExportMeta {
            session_id: "abc".into(),
            title: "Fix <it>".into(),
            cwd: "/work".into(),
            model: "anthropic/claude".into(),
            created_at: 1_700_000_000_000,
            stats: SessionStats::default(),
        };
        (meta, path)
    }

    #[test]
    fn html_is_self_contained_and_never_passes_markup_through() {
        let (meta, path) = sample();
        let page = render_html(&meta, &path);
        assert!(page.starts_with("<!doctype html>"));
        assert!(page.contains("<title>Fix &lt;it&gt;</title>"));
        assert!(page.contains("fix &lt;b&gt;this&lt;/b&gt; &amp; that"));
        assert!(page.contains("<strong>the fix</strong>"));
        assert!(page.contains("<code class=\"language-rust\">fn main() {}"));
        assert_eq!(page.matches("<script>").count(), 1, "only the fixed control script is executable");
        assert!(page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(page.contains("<summary>bash: ls -la</summary>"));
        assert!(page.contains("a.txt"), "the result is shown inside its call");
        let (first, second) = (page.find("a.txt").unwrap(), page.find("contents of z").unwrap());
        assert!(page.find("<summary>bash: ls -la</summary>").unwrap() < first && first < page.find("<summary>read: z.rs</summary>").unwrap());
        assert!(page.find("<summary>read: z.rs</summary>").unwrap() < second, "a reused call id still pairs with its own turn");
        assert_eq!(page.matches("contents of z").count(), 1);
        assert!(page.contains("let me &lt;think&gt;"));
        assert!(page.contains("Earlier context was compacted into this summary"));
        assert!(!page.contains("http://") && !page.contains("https://"), "no external resources");
    }

    #[tokio::test]
    async fn html_exports_visible_branches_but_requires_opt_in_for_private_attachments() {
        use crate::testing::{ScriptedSession, fake::FakeTurn};
        use base64::Engine;

        let opened = ScriptedSession::open_with(vec![FakeTurn::text("An answer")], |options| {
            options.system_prompt = Some("A private setup note for <export>".into());
        })
        .await
        .unwrap();
        opened.ask("Current question").await.unwrap();
        let session = &opened.session;
        let private = session.append_custom_entry("private", serde_json::json!({"data": "Hidden extension data"})).await.unwrap();
        session.send_custom_message("draft", "Hidden model context", false, serde_json::Value::Null, false).await.unwrap();
        let first = session.tree().into_iter().find(|row| row.title.contains("Current question")).unwrap();
        session.set_label(&first.entry_id, Some("Before <change>")).await.unwrap();
        let mut entries = session.entries();
        let leaf = session.state().leaf_id.clone().unwrap();
        let mut side = message(AgentMessage::user("Earlier branch text"));
        side.parent_id = Some(first.entry_id);
        entries.push(side);
        let state = SessionState::from_entries(&entries, Leaf::Entry(&leaf)).unwrap();
        let (meta, _) = sample();
        let header = SessionHeader::new("abc", None);
        let document = ExportDocument {
            meta: &meta,
            header: &header,
            state: &state,
            entries: &entries,
            system_prompt: Some("A private setup note for <export>"),
            source_file: None,
            imported_from: None,
        };
        let report = document.write(ExportFormat::Html, &opened.cwd, Some(Path::new("review.html")), HtmlExportOptions::default()).unwrap();
        assert!(report.warning.is_some_and(|warning| warning.contains("can quote hidden context")));
        let page = std::fs::read_to_string(report.path).unwrap();
        assert!(page.contains("id=\"tree\"") && page.contains("Earlier branch text"));
        assert!(page.contains("Before &lt;change&gt;") && page.contains("Other branch"));
        assert!(page.contains("id=\"usage\"") && page.contains("<meter "));
        for private_text in ["Hidden extension data", "Hidden model context", "A private setup note", "Download JSONL"] {
            assert!(!page.contains(private_text), "default export included {private_text}");
        }
        assert!(page.contains("Full JSONL: no. Current system prompt: no."));

        session.run_command("/export --include-jsonl --include-system attached.html").await.unwrap();
        let page = std::fs::read_to_string(opened.cwd.join("attached.html")).unwrap();
        assert!(page.contains("Full JSONL: yes. Current system prompt: yes."));
        assert!(page.contains("A private setup note for &lt;export&gt;"));
        let encoded = page.split_once("data:application/x-ndjson;base64,").unwrap().1.split('"').next().unwrap();
        let decoded = base64::engine::general_purpose::STANDARD.decode(encoded).unwrap();
        let decoded = String::from_utf8(decoded).unwrap();
        let attached = tau_agent::session::parse_session(&decoded);
        assert!(attached.skipped.is_empty());
        assert!(attached.entries.iter().any(|entry| entry == &private));
        assert!(decoded.contains("Hidden model context"));
        assert!(!decoded.contains("A private setup note"), "the prompt is not historical session data");
    }

    #[test]
    fn a_report_embeds_only_the_fixed_script_and_no_remote_images() {
        use base64::Engine;
        use sha2::{Digest, Sha256};
        let (meta, _) = sample();
        let text = "![Preview](https://example.invalid/preview.png) [Local path](file:///example) [Read more](https://example.invalid/notes)";
        let page = render_html(&meta, &[message(AgentMessage::Assistant(AssistantMessage::from_text(text)))]);
        assert!(page.contains("Preview"));
        assert!(!page.contains("<img"), "Markdown images must not create resource elements");
        assert!(!page.contains("href=\"https://example.invalid/preview.png\""), "an image destination must not turn into a link");
        assert!(!page.contains("href=\"file:"));
        assert!(page.contains("href=\"https://example.invalid/notes\""));
        let script = page.split_once("<script>").unwrap().1.split_once("</script>").unwrap().0;
        let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(script.as_bytes()));
        assert!(page.contains(&format!("script-src 'sha256-{hash}'")));
        assert_eq!(script, include_str!("export/session.js").replace("\r\n", "\n").replace('\r', "\n"));
    }

    #[tokio::test]
    async fn export_never_overwrites_its_source_session() {
        use crate::testing::{ScriptedSession, fake::FakeTurn};
        let opened = ScriptedSession::open(vec![FakeTurn::text("Done")], Vec::new()).await.unwrap();
        opened.ask("Start").await.unwrap();
        let file = opened.session.session_file().unwrap();
        let before = std::fs::read(&file).unwrap();
        assert!(opened.session.export(ExportFormat::Html, Some(&file)).is_err());
        assert!(export_session_file(&opened.session.catalog(), &file, ExportFormat::Jsonl, Some(&file), &opened.cwd).await.is_err());
        assert_eq!(std::fs::read(&file).unwrap(), before);
        let hard_link = opened.cwd.join("file-alias.jsonl");
        std::fs::hard_link(&file, &hard_link).unwrap();
        assert!(opened.session.export(ExportFormat::Html, Some(&hard_link)).is_err());
        assert_eq!(std::fs::read(&hard_link).unwrap(), before);
    }

    #[tokio::test]
    async fn export_cannot_take_the_path_reserved_for_a_new_sessions_first_write() {
        use crate::testing::{ScriptedSession, fake::FakeTurn};
        let opened = ScriptedSession::open(vec![FakeTurn::text("Done")], Vec::new()).await.unwrap();
        let session = &opened.session;
        assert!(session.session_file().is_none());
        let file = session.session_manager().session_path(session.cwd(), &session.session_id()).unwrap();
        assert!(!file.exists());
        let blocked = |destination: &Path| {
            let error = session.export(ExportFormat::Html, Some(destination)).unwrap_err();
            assert!(error.to_string().contains("original session file"), "{error}");
        };
        blocked(&file);
        let project = file.parent().unwrap();
        assert!(!project.exists());
        let variant = project.with_file_name(project.file_name().unwrap().to_ascii_uppercase()).join(file.file_name().unwrap().to_ascii_uppercase());
        blocked(&variant);
        #[cfg(unix)]
        {
            let directory = file.parent().unwrap();
            std::fs::create_dir_all(directory).unwrap();
            let alias = opened.cwd.join("alternate-path");
            std::os::unix::fs::symlink(directory, &alias).unwrap();
            blocked(&alias.join(file.file_name().unwrap()));
        }
        assert!(!file.exists());
        opened.ask("Start").await.unwrap();
        let stored = JsonlSessionStorage::new(file, None).read().await.unwrap();
        assert_eq!(stored.header.unwrap().id, session.session_id());
        assert!(stored.skipped.is_empty());
    }

    #[tokio::test]
    async fn a_forks_jsonl_keeps_its_original_header_in_both_export_paths() {
        use crate::testing::{ScriptedSession, fake::FakeTurn};
        use base64::Engine;
        let opened = ScriptedSession::open(vec![FakeTurn::text("Done")], Vec::new()).await.unwrap();
        opened.ask("Start").await.unwrap();
        let fork = opened.session.fork(None).await.unwrap();
        let file = fork.session_file().unwrap();
        let recorded = JsonlSessionStorage::new(&file, None).read().await.unwrap().header.unwrap();
        assert_eq!(recorded.parent_session.as_deref(), Some(opened.session.session_id().as_str()));
        let html = HtmlExportOptions { include_jsonl: true, include_system: false };
        let live = fork.export_with_options(ExportFormat::Html, Some(Path::new("live.html")), html).unwrap();
        let saved =
            export_session_file_with_options(&fork.catalog(), &file, ExportFormat::Html, Some(Path::new("saved.html")), &opened.cwd, html).await.unwrap();
        for exported in [live, saved] {
            let page = std::fs::read_to_string(exported).unwrap();
            let encoded = page.split_once("data:application/x-ndjson;base64,").unwrap().1.split('"').next().unwrap();
            let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).unwrap();
            let attached = tau_agent::session::parse_session(std::str::from_utf8(&bytes).unwrap());
            assert_eq!(attached.header.as_ref(), Some(&recorded));
        }
    }

    #[test]
    fn hidden_rows_do_not_leave_gaps_in_transcript_anchors() {
        let (meta, _) = sample();
        let path = [
            message(AgentMessage::user("One")),
            entry(EntryKind::Custom { custom_type: "private".into(), data: serde_json::Value::Null }),
            message(AgentMessage::user("Two")),
        ];
        let page = render_html(&meta, &path);
        assert!(page.contains("id=\"entry-0\""));
        assert!(page.contains("id=\"entry-1\""));
        assert!(!page.contains("entry-2"));
    }

    #[test]
    fn markdown_keeps_code_inside_fences_that_cannot_be_closed_early() {
        let (meta, path) = sample();
        let text = render_markdown(&meta, &path);
        assert!(text.starts_with("# Fix <it>\n\n- Model: anthropic/claude\n"));
        assert!(text.contains("## You\n\nfix <b>this</b> & that\n"));
        assert!(text.contains("> **Thinking**\n> let me <think>"));
        assert!(text.contains("**Tool call: bash**\n\n```json\n{\n  \"command\": \"ls -la\"\n}\n```"));
        assert!(text.contains("Result (ok):\n\n````\na.txt\n```\nb.txt\n````"));
        assert!(text.contains("## Summary of earlier context\n\n## Goal\nship"));
    }

    #[test]
    fn jsonl_is_a_session_file_and_destinations_resolve() {
        let (_, path) = sample();
        let text = render_jsonl(&SessionHeader::new("abc", None), &path).unwrap();
        let read = tau_agent::session::parse_session(&text);
        assert_eq!(read.header.unwrap().id, "abc");
        let mut old = SessionHeader::new("earlier", None);
        old.parent_session = Some("parent".to_owned());
        old.version = SESSION_FORMAT_VERSION - 1;
        let migrated = render_jsonl(&old, &path).unwrap();
        let header = tau_agent::session::parse_session(&migrated).header.unwrap();
        assert_eq!(header.version, SESSION_FORMAT_VERSION);
        assert_eq!(header.parent_session, old.parent_session);
        old.version = SESSION_FORMAT_VERSION + 1;
        assert!(render_jsonl(&old, &path).is_err());
        assert_eq!(read.entries.len(), path.len());
        assert!(read.skipped.is_empty());

        let cwd = Path::new("/work");
        assert_eq!(destination_for(cwd, "0123456789abcdef", ExportFormat::Html, None), Path::new("/work/tau-session-01234567.html"));
        assert_eq!(destination_for(cwd, "abc", ExportFormat::Markdown, Some(Path::new("notes/out.md"))), Path::new("/work/notes/out.md"));
        // A destination that is a directory takes the default name inside it. Any directory will
        // do; `/tmp` was the one this test was written beside, and it is not a thing that exists
        // on every platform.
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            destination_for(cwd, "abc", ExportFormat::Jsonl, Some(directory.path())),
            directory.path().join("tau-session-abc.jsonl"),
            "an existing directory is where the file goes"
        );
    }
}
