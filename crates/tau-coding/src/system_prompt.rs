//! Assembling the system prompt, and remembering where each part of it came from.
//!
//! The prompt is built from ordered sources: Tau's default prompt (or a replacement), appended
//! sections, project instructions, the skill index, and the date and working directory. The
//! same sources back the `/system` command, so a user can see exactly what the model was told
//! and why.

use std::path::{Path, PathBuf};

use tau_agent::AgentTool;

use crate::context_files::ContextFile;
use crate::skills::Skill;

/// Where a part of the system prompt comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptSourceKind {
    /// Tau's built-in prompt.
    Default,
    /// A replacement for the built-in prompt (`SYSTEM.md` or `--system-prompt`).
    System,
    /// Appended text (`APPEND_SYSTEM.md` or `--append-system-prompt`).
    Append,
    Extension,
    /// A project instruction file.
    Context,
    Skill,
    /// Date and working directory.
    Runtime,
}

impl PromptSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::System => "system",
            Self::Append => "append",
            Self::Extension => "extension",
            Self::Context => "context",
            Self::Skill => "skill",
            Self::Runtime => "runtime",
        }
    }
}

/// One contiguous, attributed part of the system prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPromptSource {
    pub kind: PromptSourceKind,
    pub label: String,
    /// A file path or a short description of the origin.
    pub source: String,
    /// The exact text this source contributes, separators included.
    pub content: String,
}

/// A free-form section added to the prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSection {
    pub title: Option<String>,
    pub body: String,
    pub source: String,
}

/// Where Tau's own documentation is, for questions about Tau itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocsPaths {
    pub readme: PathBuf,
    /// The directory with `guides/`, `reference/` and `internals/`.
    pub docs: PathBuf,
    /// The directory of the example extensions.
    pub examples: PathBuf,
}

/// The pages the system prompt points the agent to, relative to [`DocsPaths::docs`]. A test
/// keeps this list to pages that exist.
pub const DOCUMENTATION_PAGES: [&str; 8] = [
    "guides/extensions.md",
    "guides/skills-and-prompts.md",
    "guides/providers-and-models.md",
    "reference/configuration.md",
    "reference/cli.md",
    "reference/slash-commands.md",
    "guides/tui.md",
    "internals/architecture.md",
];

impl DocsPaths {
    /// The documentation of a Tau source tree, if `root` is one.
    pub fn in_source_tree(root: &Path) -> Option<Self> {
        let docs = Self { readme: root.join("README.md"), docs: root.join("docs"), examples: root.join("extensions") };
        (docs.readme.is_file() && docs.docs.is_dir()).then_some(docs)
    }
}

/// Everything the system prompt is built from.
#[derive(Debug, Clone)]
pub struct SystemPromptOptions<'a> {
    pub cwd: &'a Path,
    pub tools: &'a [AgentTool],
    pub skills: &'a [Skill],
    pub context_files: &'a [ContextFile],
    /// Replaces Tau's default prompt, with a description of where it came from.
    pub custom_prompt: Option<(&'a str, &'a str)>,
    /// Sections appended by the user, in order.
    pub append_sections: &'a [PromptSection],
    /// Sections appended by extensions, in order.
    pub extension_sections: &'a [PromptSection],
    pub extra_guidelines: &'a [String],
    pub docs: Option<&'a DocsPaths>,
    /// `YYYY-MM-DD`.
    pub current_date: &'a str,
}

impl Default for SystemPromptOptions<'_> {
    fn default() -> Self {
        Self {
            cwd: Path::new("."),
            tools: &[],
            skills: &[],
            context_files: &[],
            custom_prompt: None,
            append_sections: &[],
            extension_sections: &[],
            extra_guidelines: &[],
            docs: None,
            current_date: "",
        }
    }
}

/// A built system prompt with its sources.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SystemPrompt {
    pub text: String,
    pub sources: Vec<SystemPromptSource>,
}

fn shown(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The tool list of the default prompt: one line per tool that describes itself.
pub fn format_available_tools(tools: &[AgentTool]) -> String {
    let lines: Vec<String> = tools.iter().filter_map(|tool| tool.prompt_snippet.as_ref().map(|snippet| format!("- {}: {snippet}", tool.name))).collect();
    if lines.is_empty() { "(none)".to_owned() } else { lines.join("\n") }
}

/// The guidelines of the default prompt, without duplicates: tool guidance first, then Tau's.
pub fn collect_guidelines(tools: &[AgentTool], extra: &[String]) -> Vec<String> {
    let mut guidelines: Vec<String> = Vec::new();
    let mut add = |value: &str| {
        let value = value.trim();
        if !value.is_empty() && !guidelines.iter().any(|existing| existing == value) {
            guidelines.push(value.to_owned());
        }
    };
    let has = |name: &str| tools.iter().any(|tool| tool.name == name);
    let has_exploration_tools = has("grep") || has("find") || has("ls");
    if has("bash") && !has_exploration_tools {
        add("Use bash for file operations like ls, rg, find");
    } else if has("bash") {
        add("Prefer grep/find/ls tools over bash for file exploration (faster, respects .gitignore)");
    }
    for tool in tools {
        for guideline in &tool.prompt_guidelines {
            add(guideline);
        }
    }
    for guideline in extra {
        add(guideline);
    }
    for guideline in [
        "Inspect relevant files and project instructions before editing",
        "Make focused changes that preserve the project's architecture and style",
        "Do not overwrite or discard unrelated user changes",
        "Use the project's documented commands and package manager",
        "Run relevant tests, formatting, linting, and type checks after changes",
        "Report checks honestly; never claim a command passed unless you ran it",
        "Ask before destructive operations or materially ambiguous design choices",
        "Be concise in your responses",
        "Show file paths clearly when working with files",
    ] {
        add(guideline);
    }
    guidelines
}

fn documentation_section(docs: &DocsPaths) -> String {
    let [extensions, skills, providers, configuration, cli, commands, interface, architecture] = DOCUMENTATION_PAGES;
    format!(
        "Tau documentation (read only when the user asks about Tau itself: its extensions, skills, providers, \
         models, commands, interface, or how it is built):\n\
         - Main documentation: {}\n\
         - More documentation: {} (guides/, reference/, internals/)\n\
         - Example extensions: {}\n\
         - These are absolute paths. Read Tau's documentation there, not under the current working directory\n\
         - Where to look: writing or changing an extension ({extensions}, and the example extensions), skills and \
         prompt templates ({skills}), providers and models ({providers}, {configuration}), the command line and \
         slash commands ({cli}, {commands}), the interface ({interface}), how Tau is built ({architecture})\n\
         - Read the relevant pages completely and follow their links before changing anything about Tau",
        shown(&docs.readme),
        shown(&docs.docs),
        shown(&docs.examples)
    )
}

fn default_prompt(options: &SystemPromptOptions<'_>) -> String {
    let guidelines: Vec<String> = collect_guidelines(options.tools, options.extra_guidelines).into_iter().map(|guideline| format!("- {guideline}")).collect();
    let mut text = format!(
        "You are an expert coding assistant operating inside Tau, a coding agent harness. You help users by \
         reading files, executing commands, editing code, and writing new files.\n\n\
         Available tools:\n{}\n\n\
         In addition to the tools above, you may have access to other custom tools depending on the project.\n\n\
         Guidelines:\n{}",
        format_available_tools(options.tools),
        guidelines.join("\n")
    );
    if let Some(docs) = options.docs {
        text.push_str("\n\n");
        text.push_str(&documentation_section(docs));
    }
    text
}

fn section_text(section: &PromptSection) -> String {
    match &section.title {
        Some(title) => format!("## {title}\n\n{}", section.body),
        None => section.body.clone(),
    }
}

fn context_sources(files: &[ContextFile]) -> Vec<SystemPromptSource> {
    let last = files.len().saturating_sub(1);
    files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let path = shown(&file.path);
            let prefix = if index == 0 { "\n\n<project_context>\n\nProject-specific instructions and guidelines:\n\n" } else { "" };
            let suffix = if index == last { "\n</project_context>" } else { "\n" };
            SystemPromptSource {
                kind: PromptSourceKind::Context,
                label: "Project instructions".to_owned(),
                content: format!("{prefix}<project_instructions path=\"{}\">\n{}\n</project_instructions>{suffix}", escape_xml(&path), file.content),
                source: path,
            }
        })
        .collect()
}

fn skill_sources(skills: &[Skill]) -> Vec<SystemPromptSource> {
    let mut visible: Vec<&Skill> = skills.iter().filter(|skill| !skill.disable_model_invocation).collect();
    visible.sort_by(|a, b| a.name.cmp(&b.name));
    let last = visible.len().saturating_sub(1);
    visible
        .iter()
        .enumerate()
        .map(|(index, skill)| {
            let path = shown(&skill.path);
            let prefix = if index == 0 {
                "\n\nThe following skills provide specialized instructions for specific tasks.\n\
                 Read the full skill file when the task matches its description.\n\
                 When a skill file references a relative path, resolve it against the skill directory (parent of \
                 SKILL.md / dirname of the path) and use that absolute path in tool commands.\n\n\
                 <available_skills>\n"
            } else {
                "\n"
            };
            let entry = format!(
                "  <skill>\n    <name>{}</name>\n    <description>{}</description>\n    <location>{}</location>\n  </skill>",
                escape_xml(&skill.name),
                escape_xml(skill.description.as_deref().unwrap_or("No description")),
                escape_xml(&path)
            );
            let suffix = if index == last { "\n</available_skills>" } else { "" };
            SystemPromptSource {
                kind: PromptSourceKind::Skill,
                label: format!("Skill: {}", skill.name),
                source: path,
                content: format!("{prefix}{entry}{suffix}"),
            }
        })
        .collect()
}

/// Build the system prompt and attribute every part of it.
pub fn build_system_prompt(options: &SystemPromptOptions<'_>) -> SystemPrompt {
    let mut sources = Vec::new();
    match options.custom_prompt {
        Some((text, source)) => sources.push(SystemPromptSource {
            kind: PromptSourceKind::System,
            label: "System prompt override".to_owned(),
            source: source.to_owned(),
            content: text.to_owned(),
        }),
        None => sources.push(SystemPromptSource {
            kind: PromptSourceKind::Default,
            label: "Tau default prompt".to_owned(),
            source: "tau-coding".to_owned(),
            content: default_prompt(options),
        }),
    }
    for (sections, kind) in [(options.append_sections, PromptSourceKind::Append), (options.extension_sections, PromptSourceKind::Extension)] {
        for section in sections {
            sources.push(SystemPromptSource {
                kind,
                label: section.title.clone().unwrap_or_else(|| "Appended system prompt".to_owned()),
                source: section.source.clone(),
                content: format!("\n\n{}", section_text(section)),
            });
        }
    }
    sources.extend(context_sources(options.context_files));
    // Skills are files the model reads; without `read` they would be dead references.
    if options.tools.iter().any(|tool| tool.name == "read") {
        sources.extend(skill_sources(options.skills));
    }
    let cwd = shown(options.cwd);
    sources.push(SystemPromptSource {
        kind: PromptSourceKind::Runtime,
        label: "Current date".to_owned(),
        source: "Tau runtime".to_owned(),
        content: format!("\nCurrent date: {}", options.current_date),
    });
    sources.push(SystemPromptSource {
        kind: PromptSourceKind::Runtime,
        label: "Working directory".to_owned(),
        content: format!("\nCurrent working directory: {cwd}"),
        source: cwd,
    });
    sources.retain(|source| !source.content.is_empty());
    let text = sources.iter().map(|source| source.content.as_str()).collect();
    SystemPrompt { text, sources }
}

/// Today's date in the local time zone, `YYYY-MM-DD`.
pub fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

impl SystemPrompt {
    /// A Markdown source map of the prompt, for the `/system` command.
    pub fn format_sources(&self) -> String {
        let sections: Vec<String> = self
            .sources
            .iter()
            .enumerate()
            .map(|(index, source)| {
                let origin: String = source.source.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect();
                let origin = origin.trim();
                let mut fence = "`".to_owned();
                while origin.contains(&fence) {
                    fence.push('`');
                }
                format!("#### {:02} · {}\n\n**Source:** {fence}{origin}{fence}\n\n{}", index + 1, source.label, source.content.trim_start_matches('\n'))
            })
            .collect();
        sections.join("\n\n---\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ToolEnv, coding_tools};

    fn skill(name: &str, hidden: bool) -> Skill {
        Skill {
            name: name.into(),
            path: PathBuf::from(format!("/skills/{name}/SKILL.md")),
            content: String::new(),
            description: Some(format!("How to {name} <safely>")),
            disable_model_invocation: hidden,
        }
    }

    #[test]
    fn the_default_prompt_lists_tools_guidelines_context_skills_date_and_directory() {
        let tools = coding_tools(&ToolEnv::new("/work"));
        let skills = [skill("release", false), skill("secret", true), skill("deploy", false)];
        let context = [
            ContextFile { path: PathBuf::from("/work/AGENTS.md"), content: "Use cargo.".into() },
            ContextFile { path: PathBuf::from("/work/app/AGENTS.md"), content: "App rules.".into() },
        ];
        let append = [PromptSection { title: None, body: "Always answer in haiku.".into(), source: "--append-system-prompt".into() }];
        let prompt = build_system_prompt(&SystemPromptOptions {
            cwd: Path::new("/work/app"),
            tools: &tools,
            skills: &skills,
            context_files: &context,
            append_sections: &append,
            current_date: "2026-11-30",
            ..SystemPromptOptions::default()
        });
        let text = &prompt.text;
        assert!(text.starts_with("You are an expert coding assistant operating inside Tau"));
        assert!(text.contains("Available tools:\n- read: Read file contents\n- write: Create or overwrite files\n- edit: "));
        assert!(text.contains("Guidelines:\n- Use bash for file operations like ls, rg, find\n- Use read to examine files instead of cat or sed.\n"));
        assert!(text.contains("\n\nAlways answer in haiku.\n\n<project_context>\n\nProject-specific instructions and guidelines:\n\n<project_instructions path=\"/work/AGENTS.md\">\nUse cargo.\n</project_instructions>\n<project_instructions path=\"/work/app/AGENTS.md\">\nApp rules.\n</project_instructions>\n</project_context>"));
        assert!(text.contains("<available_skills>\n  <skill>\n    <name>deploy</name>\n    <description>How to deploy &lt;safely&gt;</description>\n    <location>/skills/deploy/SKILL.md</location>\n  </skill>\n  <skill>\n    <name>release</name>"));
        assert!(!text.contains("secret"), "a skill hidden from the model is not listed");
        assert!(text.ends_with("</available_skills>\nCurrent date: 2026-11-30\nCurrent working directory: /work/app"));
        assert!(!text.contains("Tau documentation"), "no docs section without installed docs");
        assert_eq!(prompt.sources.iter().map(|source| source.content.as_str()).collect::<String>(), *text);
        let kinds: Vec<&str> = prompt.sources.iter().map(|source| source.kind.as_str()).collect();
        assert_eq!(kinds, ["default", "append", "context", "context", "skill", "skill", "runtime", "runtime"]);
    }

    #[test]
    fn a_replacement_prompt_keeps_everything_else_and_skills_need_the_read_tool() {
        let skills = [skill("deploy", false)];
        let docs = DocsPaths { readme: "/d/README.md".into(), docs: "/d/docs".into(), examples: "/d/examples".into() };
        let prompt = build_system_prompt(&SystemPromptOptions {
            cwd: Path::new("/w"),
            skills: &skills,
            custom_prompt: Some(("You are a reviewer.", "/w/.tau/SYSTEM.md")),
            docs: Some(&docs),
            current_date: "2026-01-02",
            ..SystemPromptOptions::default()
        });
        assert_eq!(prompt.text, "You are a reviewer.\nCurrent date: 2026-01-02\nCurrent working directory: /w");
        let map = prompt.format_sources();
        assert!(map.starts_with("#### 01 · System prompt override\n\n**Source:** `/w/.tau/SYSTEM.md`\n\nYou are a reviewer."));
        assert!(map.contains("\n\n---\n\n#### 03 · Working directory"));

        let with_docs =
            build_system_prompt(&SystemPromptOptions { cwd: Path::new("/w"), docs: Some(&docs), current_date: "d", ..SystemPromptOptions::default() });
        assert!(with_docs.text.contains("Available tools:\n(none)"));
        assert!(with_docs.text.contains(
            "- Main documentation: /d/README.md\n- More documentation: /d/docs (guides/, reference/, internals/)\n- Example extensions: /d/examples\n"
        ));
        assert!(with_docs.text.contains("the interface (guides/tui.md), how Tau is built (internals/architecture.md)"));
    }
}
