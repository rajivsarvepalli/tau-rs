//! The components a harness is made of, and the directory that holds them.
//!
//! Tau already has every one of these: a system prompt, standing rules, notes that outlive a
//! session, skills, helper scripts, subagents, middleware. What it did not have is a name for the
//! *set* and one place to keep it. A harness directory is that: one folder, eight kinds of file,
//! everything the model is given besides its own weights.
//!
//! ```text
//! system-prompt.md           role and procedure      in context on every request
//! guardrails.md              standing rules          in context on every request
//! memory.md                  durable facts           in context on every request
//! tool-guidance.md           how to use the tools    in context on every request
//! skills/<name>/SKILL.md     a reusable workflow     read when the model opens it
//! subagents/<name>/AGENT.md  a delegated agent       runs in a context of its own
//! scripts/<name>             a deterministic helper  run on demand through bash
//! plugin/<name>.md           middleware              names an extension in the loop
//! ```
//!
//! Do not confuse the two senses of the word in this codebase. [`tau_agent::AgentHarness`] is the
//! loop runner: messages, tools, events. A [`Harness`] here is the scaffolding *around* that —
//! what a person edits when they want the agent to work differently. The first is code, the second
//! is files, and only the second can be copied, diffed and handed to another run.
//!
//! A harness is inert until it is mounted; see [`Mount`](super::Mount).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::resources::{ResourceDiagnostic, Severity, derive_description, parse_markdown_resource, sorted_entries};

/// The file that names a lever inside an on-demand directory. It documents the component kind rather
/// than being one, so the scanner skips it instead of reporting it: a `README.md` under `scripts/` is not a
/// runnable helper, and calling it one would put a line for it in every prompt.
pub const PLACEHOLDER: &str = "README.md";

/// What a component is, as a person reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ComponentKind {
    /// `system-prompt.md`: role and procedure.
    SystemPrompt,
    /// `guardrails.md`: the standing rules the agent does not get to skip.
    Guardrails,
    /// `memory.md`: durable facts, kept short because they are paid for on every request.
    Memory,
    /// `tool-guidance.md`: how the tools are to be used in this work.
    ToolGuidance,
    /// `skills/<name>/SKILL.md`: a procedure with a recognizable trigger.
    Skill,
    /// `subagents/<name>/AGENT.md`: a bounded delegation with an input larger than its answer.
    Subagent,
    /// `scripts/<name>`: a deterministic helper the agent runs instead of doing it by hand.
    Script,
    /// `plugin/<name>.md`: middleware — the declaration of an extension to run in the tool loop.
    Plugin,
}

/// How a component reaches the model, and so what it costs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activation {
    /// In context on every request, whether or not it is relevant to the task.
    AlwaysOn,
    /// Nothing until the model opens it. The system prompt carries one line naming it.
    OnDemand,
    /// Runs in a context of its own and returns text; the parent pays for the answer only.
    OwnContext,
    /// Nothing until the agent runs it. The file is on disk, not in the prompt.
    OnRequest,
    /// Registered for every request of the run and acting inside the tool loop, where it cannot
    /// be ignored the way a paragraph of prose can.
    InLoop,
}

impl Activation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AlwaysOn => "always on",
            Self::OnDemand => "on demand",
            Self::OwnContext => "its own context",
            Self::OnRequest => "on request",
            Self::InLoop => "in the loop",
        }
    }

    /// Whether this component's text is in context on every request of a run.
    pub fn costs_context(self) -> bool {
        matches!(self, Self::AlwaysOn)
    }
}

impl ComponentKind {
    /// Every kind, in the order a harness is read and mounted.
    pub fn all() -> [ComponentKind; 8] {
        [
            ComponentKind::SystemPrompt,
            ComponentKind::Guardrails,
            ComponentKind::Memory,
            ComponentKind::ToolGuidance,
            ComponentKind::Skill,
            ComponentKind::Subagent,
            ComponentKind::Script,
            ComponentKind::Plugin,
        ]
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::SystemPrompt => "system prompt",
            Self::Guardrails => "guardrails",
            Self::Memory => "memory",
            Self::ToolGuidance => "tool guidance",
            Self::Skill => "skill",
            Self::Subagent => "subagent",
            Self::Script => "script",
            Self::Plugin => "plugin",
        }
    }

    /// The single file this kind is, when it is one file in the harness root.
    pub fn file_name(self) -> Option<&'static str> {
        self.file_names().first().copied()
    }

    /// Every name this component is read from, **Tau's own spelling first**.
    ///
    /// The extra spellings are the paper's (Table 5), so that a harness tree written for OpenCode — or
    /// produced by the paper's own released artifacts — mounts here instead of looking empty. This is an
    /// acceptance, not a rename: Tau writes and displays its own name, and a tree is never rewritten under
    /// its owner. `Memory` keeps the odd capitalisation it has upstream rather than lowercasing it,
    /// because the lookup below is case-insensitive anyway and the difference matters to a person
    /// comparing the two trees by eye.
    pub fn file_names(self) -> &'static [&'static str] {
        match self {
            Self::SystemPrompt => &["system-prompt.md", "systemprompt.md"],
            Self::Guardrails => &["guardrails.md"],
            Self::Memory => &["memory.md", "LongTermMEMORY.md"],
            // `tool_descriptions/tool_guidance.md` is nested: the upstream tree keeps tool text in a
            // directory of its own, and one path per component is not worth breaking four names for.
            Self::ToolGuidance => &["tool-guidance.md", "tool_descriptions/tool_guidance.md"],
            _ => &[],
        }
    }

    /// The kind's name as a heading a person reads, since `guardrails` is already plural and
    /// `system-prompt` is not.
    pub fn plural(self) -> &'static str {
        match self {
            Self::SystemPrompt => "system-prompt.md",
            Self::Guardrails => "guardrails.md",
            Self::Memory => "memory.md",
            Self::ToolGuidance => "tool-guidance.md",
            Self::Skill => "skills/",
            Self::Subagent => "subagents/",
            Self::Script => "scripts/",
            Self::Plugin => "plugin/",
        }
    }

    /// A line for the placeholder that names this lever: what goes in the directory, and what it costs.
    pub fn placeholder_hint(self) -> &'static str {
        match self {
            Self::Skill => {
                "A skill is `<name>/SKILL.md` with a `description:` the agent matches on: a procedure with a recognizable trigger, read only when it is needed."
            }
            Self::Subagent => {
                "A subagent is `<name>/AGENT.md` with a `description:`: a bounded delegation that runs in a context of its own and returns only its answer."
            }
            Self::Script => {
                "A script is any file here, run through `bash`. A deterministic operation belongs in a script instead of being reasoned through token by token."
            }
            Self::Plugin => {
                "A plugin is `<name>.md` naming an `extension:` that is compiled into this build of Tau. Middleware is the one lever the model cannot skim past."
            }
            Self::SystemPrompt => "The role and procedure, in context on every request.",
            Self::Guardrails => "Standing rules that hold whatever the task is, in context on every request.",
            Self::Memory => "Durable facts about this work, one line each, in context on every request.",
            Self::ToolGuidance => "When and how to use the tools in this work, in context on every request.",
        }
    }

    /// Every directory this kind may live in, Tau's own first. `sub_agents/` is the upstream spelling of
    /// `subagents/`; both are read, one is written. The four always-on files live at the root and have no
    /// directory, which is why this returns an empty slice rather than an option: the scan loops over it.
    pub fn directory_names(self) -> &'static [&'static str] {
        match self {
            Self::SystemPrompt | Self::Guardrails | Self::Memory | Self::ToolGuidance => &[],
            Self::Skill => &["skills"],
            Self::Subagent => &["subagents", "sub_agents"],
            Self::Script => &["scripts"],
            Self::Plugin => &["plugin", "plugins"],
        }
    }

    /// The directory this kind lives in, when it is a directory of them.
    pub fn directory(self) -> Option<&'static str> {
        match self {
            Self::Skill => Some("skills"),
            Self::Subagent => Some("subagents"),
            Self::Script => Some("scripts"),
            Self::Plugin => Some("plugin"),
            _ => None,
        }
    }

    pub fn activation(self) -> Activation {
        match self {
            Self::SystemPrompt | Self::Guardrails | Self::Memory | Self::ToolGuidance => Activation::AlwaysOn,
            Self::Skill => Activation::OnDemand,
            Self::Subagent => Activation::OwnContext,
            Self::Script => Activation::OnRequest,
            Self::Plugin => Activation::InLoop,
        }
    }

    /// The kind that owns a path relative to the harness root, or `None` for a file that is not
    /// itself a component: a helper script inside a skill directory, or a file no component reads.
    pub fn owning(relative: &str) -> Option<ComponentKind> {
        for kind in [Self::SystemPrompt, Self::Guardrails, Self::Memory, Self::ToolGuidance] {
            if kind.file_name().is_some_and(|name| name.eq_ignore_ascii_case(relative)) {
                return Some(kind);
            }
        }
        let (directory, rest) = relative.split_once('/')?;
        let kind = match directory {
            "skills" => Self::Skill,
            "subagents" => Self::Subagent,
            "scripts" => Self::Script,
            "plugin" => Self::Plugin,
            _ => return None,
        };
        match kind {
            // A skill's own helpers belong to it, but the component is its `SKILL.md`.
            Self::Skill | Self::Subagent => (rest == "SKILL.md" || rest == "AGENT.md").then_some(kind),
            Self::Script | Self::Plugin => Some(kind),
            _ => None,
        }
    }
}

/// One component of a harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    pub kind: ComponentKind,
    /// `None` for the four components that are one named file in the root.
    pub name: Option<String>,
    /// Relative to the harness root, with `/` separators on every platform.
    pub path: String,
    pub activation: Activation,
    /// The size of the file on disk. Always-on components are what every request pays.
    pub bytes: u64,
    /// Front matter `description:`, or the first line of the body where a description is what a
    /// reader of the list needs.
    pub description: Option<String>,
}

impl Component {
    pub fn is_always_on(&self) -> bool {
        self.activation.costs_context()
    }

    /// What to show a person who is deciding whether this is worth its cost.
    pub fn describe(&self) -> String {
        let name = self.name.clone().unwrap_or_else(|| self.kind.as_str().to_owned());
        match &self.description {
            Some(description) => format!("{name} ({}): {description}", self.kind.as_str()),
            None => format!("{name} ({})", self.kind.as_str()),
        }
    }
}

/// What a definition under `subagents/` says about itself. Front matter is the metadata the
/// delegation needs; the body is the whole brief the child is given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentDefinition {
    /// The directory name, which is how a caller picks the agent.
    pub name: String,
    pub path: String,
    pub description: Option<String>,
    /// `tools:` in front matter, as written. `None` means the delegation chooses.
    pub tools: Option<Vec<String>>,
    /// `max-turns:` in front matter.
    pub max_turns: Option<u32>,
    /// The body, without front matter.
    pub brief: String,
}

/// What a declaration under `plugin/` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDeclaration {
    pub name: String,
    pub path: String,
    /// `extension:` in front matter: the name of a compiled-in extension to mount.
    pub extension: Option<String>,
    pub description: Option<String>,
}

/// What one harness costs the model, in the only units that are honest before a run: bytes of
/// text that go into every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cost {
    /// Bytes of always-on text: the four root files, and any other always-on component.
    pub always_on_bytes: u64,
    /// How many files that is.
    pub always_on_files: usize,
    /// Components that cost nothing until they are used.
    pub on_demand: usize,
    /// Components that run in a context of their own.
    pub own_context: usize,
    /// Components that run inside the tool loop. They cost prompt text only through the extension
    /// they name, which `tau extensions` reports.
    pub in_loop: usize,
}

impl Cost {
    pub fn format(&self) -> String {
        format!(
            "{} B always on across {} file(s); {} on demand; {} in their own context; {} in the loop",
            self.always_on_bytes, self.always_on_files, self.on_demand, self.own_context, self.in_loop
        )
    }
}

/// A component, or its absence, that a harness cannot be opened with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HarnessError(pub String);

impl HarnessError {
    pub(crate) fn io(path: &Path, error: &std::io::Error) -> Self {
        Self(format!("could not read {}: {error}", shown(path)))
    }
}

/// A file bigger than this is data, not a component someone is meant to read or an agent meant to
/// be given. It is reported and left out of the text a harness is diffed on.
pub const MAX_COMPONENT_BYTES: u64 = 256 * 1024;

/// A harness: one directory, its components, and what was wrong with it when it was read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Harness {
    root: PathBuf,
    components: Vec<Component>,
    /// Every file under the root, by `/`-separated relative path, read once at open. A skill's own
    /// helper belongs here even though the component is its `SKILL.md`, because a diff that missed
    /// it would miss what the skill actually does.
    files: BTreeMap<String, Contents>,
    problems: Vec<ResourceDiagnostic>,
}

/// What one file of a harness holds, as far as the harness machinery is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Contents {
    /// Text: given to the agent, or run by it.
    Text(String),
    /// Not text anyone reads — too big, or not UTF-8. It belongs to the harness, it is copied and
    /// diffed, and it never goes into a prompt.
    Data { bytes: u64 },
}

impl Contents {
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Data { .. } => None,
        }
    }

    pub fn bytes(&self) -> u64 {
        match self {
            Self::Text(text) => text.len() as u64,
            Self::Data { bytes } => *bytes,
        }
    }
}

/// A path the way every record writes one: `/`-separated, so a record copied between platforms still
/// names the same file.
pub fn shown(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// The `/`-separated path of `path` inside `root`, for diffing and for display.
fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).display().to_string().replace('\\', "/")
}

/// A top-level entry of a directory that a person is not meant to look at: `.gitkeep` to hold an
/// empty component directory in a repository, `.DS_Store`, `.git`.
fn hidden(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name.to_string_lossy().starts_with('.'))
}

/// The first meaningful line of a shell or Python script, for a list of helpers: the `#` comment
/// under the shebang, or the first line of a docstring.
fn script_summary(text: &str) -> Option<String> {
    let mut in_docstring = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            if in_docstring {
                break;
            }
            continue;
        }
        if line.starts_with("#!") {
            continue;
        }
        if line.starts_with("#") {
            let comment = line.trim_start_matches('#').trim();
            (!comment.is_empty()).then(|| comment.to_owned())?;
            return Some(comment.to_owned());
        }
        if line.starts_with("\"\"\"") || line.starts_with("'''") {
            let fence = &line[..3];
            let rest = line[3..].trim().trim_matches('"').trim_matches('\'').trim();
            if !rest.is_empty() && !rest.ends_with(fence) {
                return Some(rest.to_owned());
            }
            if !rest.is_empty() {
                return Some(rest.trim_end_matches(fence).trim().to_owned());
            }
            in_docstring = true;
            continue;
        }
        if in_docstring {
            return Some(line.to_owned());
        }
        return Some(line.to_owned());
    }
    None
}

impl Harness {
    /// Read the harness at `root`. A missing directory is an error; an empty one is a harness with
    /// no components, which mounts as nothing.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, HarnessError> {
        let root = root.into();
        if !root.exists() {
            return Err(HarnessError(format!("there is no harness at {}", shown(&root))));
        }
        if !root.is_dir() {
            return Err(HarnessError(format!("{} is not a directory", shown(&root))));
        }
        let mut harness = Harness { root, ..Harness::default() };
        harness.record_tree()?;
        harness.discover()?;
        harness.problems.sort_by(|a, b| a.message.cmp(&b.message));
        Ok(harness)
    }

    /// Write a skeleton harness: the four always-on files with a line each, and the four
    /// directories, held open with a `.gitkeep` so an empty component directory survives a commit.
    pub fn init(root: &Path) -> Result<Self, HarnessError> {
        if root.exists() && root.read_dir().map(|mut entries| entries.next().is_some()).unwrap_or(false) {
            return Err(HarnessError(format!("{} already has files in it; a harness is not written over", shown(root))));
        }
        let stubs = [
            (ComponentKind::SystemPrompt, "You are an agent working in this directory.\n"),
            (ComponentKind::Guardrails, "# Guardrails\n\nNothing here yet: every line of this file is in context on every run.\n"),
            (ComponentKind::Memory, "# Memory\n\nDurable facts about this work, one line each. Facts belong to the task, not to the harness.\n"),
            (ComponentKind::ToolGuidance, "# Tool guidance\n\nHow to use the tools in this work.\n"),
        ];
        for (kind, text) in stubs {
            let path = root.join(kind.file_name().unwrap_or_default());
            Self::write(&path, text)?;
        }
        // D.1: in the paper's stock harness "every on-demand directory contains a placeholder that names
        // the lever; the placeholder is what lets the editor discover a component exists". An empty
        // directory is invisible — a session that lists the tree sees nothing and concludes the lever is
        // not there, so it never reaches for the cheapest components a harness has. So each of the four
        // gets a `README.md` saying what belongs in it and what it costs.
        for kind in [ComponentKind::Skill, ComponentKind::Subagent, ComponentKind::Script, ComponentKind::Plugin] {
            let directory = root.join(kind.directory().unwrap_or_default());
            Self::write(
                &directory.join(PLACEHOLDER),
                &format!(
                    "# {}

{}

Nothing in this directory is a component yet. Nothing here is in context on any run either: this file names the lever, and is not one.
",
                    kind.plural(),
                    kind.placeholder_hint()
                ),
            )?;
        }
        Self::open(root)
    }

    fn write(path: &Path, text: &str) -> Result<(), HarnessError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| HarnessError::io(parent, &error))?;
        }
        std::fs::write(path, text).map_err(|error| HarnessError::io(path, &error))
    }

    fn discover(&mut self) -> Result<(), HarnessError> {
        // Looked up case-insensitively, because the three platforms do not agree on whether the
        // file system cares, and `MEMORY.md` and `memory.md` are the same component.
        let top: BTreeMap<String, PathBuf> = sorted_entries(&self.root)
            .into_iter()
            .filter(|path| !hidden(path))
            .map(|path| (path.file_name().unwrap_or_default().to_string_lossy().to_lowercase(), path))
            .collect();

        for kind in [ComponentKind::SystemPrompt, ComponentKind::Guardrails, ComponentKind::Memory, ComponentKind::ToolGuidance] {
            let wanted = kind.file_name().unwrap_or_default();
            // Aliases are tried in order and the first present wins, so a tree carrying both
            // `system-prompt.md` and `systemprompt.md` is read as one component rather than two — and the
            // duplicate is reported, because two files claiming the same slot is a real question to ask
            // about a harness.
            let mut found: Option<(&'static str, PathBuf)> = None;
            for alias in kind.file_names() {
                let candidate = match top.get(&alias.to_ascii_lowercase()) {
                    Some(path) => Some(path.clone()),
                    // A nested alias (`tool_descriptions/tool_guidance.md`) is not a top-level entry.
                    None if alias.contains('/') => {
                        let path = self.root.join(alias);
                        path.is_file().then_some(path)
                    }
                    None => None,
                };
                if let Some(path) = candidate {
                    match &found {
                        Some((first, _)) => self.problems.push(self.problem(
                            Severity::Warning,
                            format!("a {} is read from `{}` and `{}` both; the first is used and the other ignored", kind.as_str(), first, alias),
                            &path,
                        )),
                        None => found = Some((alias, path)),
                    }
                }
            }
            let Some((alias, path)) = found else { continue };
            if !path.is_file() {
                self.problems.push(self.problem(Severity::Error, format!("{} is a directory; a {} is one file", shown(&path), kind.as_str()), &path));
                continue;
            }
            // Only Tau's own spelling is checked for case: an upstream alias is read as written, and
            // telling someone to rename the file their other tool wrote is not advice.
            if alias == wanted && path.file_name().is_some_and(|name| name.to_string_lossy() != wanted) {
                self.problems.push(self.problem(
                    Severity::Warning,
                    format!("{wanted} is what a harness reads, and this is spelt {}; a run on a case-sensitive file system will not find it", shown(&path)),
                    &path,
                ));
            }
            self.add(kind, None, &path)?;
        }

        for kind in [ComponentKind::Skill, ComponentKind::Subagent, ComponentKind::Script, ComponentKind::Plugin] {
            let Some(spelt) = kind.directory_names().iter().find(|name| top.contains_key(**name)).copied() else { continue };
            let Some(directory) = top.get(spelt) else { continue };
            if !directory.is_dir() {
                self.problems.push(self.problem(Severity::Error, format!("{spelt} is a file; a {} component is a directory", kind.as_str()), directory));
                continue;
            }
            for entry in sorted_entries(directory).into_iter().filter(|path| !hidden(path)) {
                // `README.md` in one of these directories is the lever named on paper (D.1's placeholder),
                // not a component. It has to be a normal visible file — an empty `.gitkeep` is invisible to
                // a session that lists the directory, which is the whole reason the placeholder exists —
                // and it must not become a script, a skill or a validation warning.
                if entry.is_file() && entry.file_name().is_some_and(|name| name.eq_ignore_ascii_case(PLACEHOLDER)) {
                    continue;
                }
                match kind {
                    ComponentKind::Skill | ComponentKind::Subagent => {
                        let name = entry.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        let leaf = if kind == ComponentKind::Skill { "SKILL.md" } else { "AGENT.md" };
                        if !entry.is_dir() {
                            self.problems.push(self.problem(
                                Severity::Warning,
                                format!("a {} is a directory with a {leaf} in it; {} is not read", kind.as_str(), shown(&entry)),
                                &entry,
                            ));
                            continue;
                        }
                        let path = entry.join(leaf);
                        if !path.is_file() {
                            self.problems.push(self.problem(
                                Severity::Warning,
                                format!("{} has no {leaf}, so the {} named {name} does not exist", shown(&entry), kind.as_str()),
                                &entry,
                            ));
                            continue;
                        }
                        self.add(kind, Some(name), &path)?;
                    }
                    _ => {
                        if entry.is_dir() {
                            self.problems.push(self.problem(
                                Severity::Warning,
                                format!("{} is a directory; a {} is a file", shown(&entry), kind.as_str()),
                                &entry,
                            ));
                            continue;
                        }
                        // A script is named as it is invoked, `.sh` and all; a plugin's `.md` is
                        // not part of what it is called, any more than a skill's directory name
                        // carries an extension.
                        let name = match kind {
                            ComponentKind::Plugin => entry.file_stem().unwrap_or_default().to_string_lossy().into_owned(),
                            _ => entry.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                        };
                        if kind == ComponentKind::Plugin && entry.extension().is_none_or(|extension| extension != "md") {
                            // A Markdown declaration and a code file are both plugins as Table 5 means
                            // them; only the first can name an extension to mount. The scanner records it
                            // and `validate` says what Tau can do about it, which is nothing at run time.
                            // This used to be an error here, which mis-called the paper's own C8 format a
                            // mistake in the harness.
                            self.add(kind, Some(name), &entry)?;
                            continue;
                        }
                        self.add(kind, Some(name), &entry)?;
                    }
                }
            }
        }

        // Every name a component may be written under, lowercased, including the first segment of a
        // nested alias: without this, a tree that mounts fine is also covered in warnings about its own
        // spelling, and a warning nobody can act on teaches people to ignore the rest.
        let mut accepted: Vec<String> = ComponentKind::all()
            .into_iter()
            .flat_map(|kind| kind.directory_names().iter().map(|name| name.to_ascii_lowercase()).collect::<Vec<_>>())
            .chain(
                ComponentKind::all()
                    .into_iter()
                    .flat_map(|kind| kind.file_names().iter().map(|name| name.split('/').next().unwrap_or(name).to_ascii_lowercase()).collect::<Vec<_>>()),
            )
            .collect();
        accepted.sort();
        accepted.dedup();
        for (name, path) in &top {
            let known = accepted.iter().any(|wanted| wanted == name);
            if !known {
                self.problems.push(self.problem(
                    Severity::Warning,
                    format!("{} is not one of the eight components a harness has, and nothing mounts it", shown(path)),
                    path,
                ));
            }
        }
        Ok(())
    }

    fn add(&mut self, kind: ComponentKind, name: Option<String>, path: &Path) -> Result<(), HarnessError> {
        let relative = relative(&self.root, path);
        let contents = self.read_file(path, &relative)?;
        let bytes = contents.bytes();
        let text = contents.text().unwrap_or_default().to_owned();
        let description = match kind {
            ComponentKind::Skill | ComponentKind::Subagent | ComponentKind::Plugin => {
                let (metadata, body) = parse_markdown_resource(&text);
                metadata.get("description").filter(|value| !value.is_empty()).cloned().or_else(|| derive_description(&body))
            }
            ComponentKind::Script => script_summary(&text),
            _ => None,
        };
        self.components.push(Component { kind, name, path: relative, activation: kind.activation(), bytes, description });
        Ok(())
    }

    /// Every file under the root, read once. A hidden entry is left alone: it holds an empty
    /// component directory open in a repository, and it is not something the agent is given.
    fn record_tree(&mut self) -> Result<(), HarnessError> {
        fn walk(harness: &mut Harness, directory: &Path) -> Result<(), HarnessError> {
            for entry in sorted_entries(directory) {
                if hidden(&entry) {
                    continue;
                }
                if entry.is_dir() {
                    walk(harness, &entry)?;
                    continue;
                }
                let relative = relative(&harness.root, &entry);
                harness.read_file(&entry, &relative)?;
            }
            Ok(())
        }
        let root = self.root.clone();
        walk(self, &root)
    }

    /// Read one file into the map, and say what could not be read as text.
    fn read_file(&mut self, path: &Path, relative: &str) -> Result<Contents, HarnessError> {
        let bytes = std::fs::metadata(path).map(|meta| meta.len()).map_err(|error| HarnessError::io(path, &error))?;
        let contents = if bytes > MAX_COMPONENT_BYTES {
            self.problems.push(self.problem(
                Severity::Warning,
                format!("a component is text someone reads; this is {} KB and is carried as data, never into a prompt", bytes / 1024),
                path,
            ));
            Contents::Data { bytes }
        } else {
            let raw = std::fs::read(path).map_err(|error| HarnessError::io(path, &error))?;
            match String::from_utf8(raw) {
                Ok(text) => Contents::Text(text),
                Err(_) => {
                    self.problems.push(self.problem(Severity::Warning, "not UTF-8 text, so it cannot be read into a prompt".to_owned(), path));
                    Contents::Data { bytes }
                }
            }
        };
        Ok(self.files.insert(relative.to_owned(), contents).unwrap_or(Contents::Data { bytes }))
    }

    fn problem(&self, severity: Severity, message: String, path: &Path) -> ResourceDiagnostic {
        ResourceDiagnostic::new("harness", severity, message).at(path)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The directory's name, for labelling a run: `base`, `candidate-1`.
    pub fn label(&self) -> String {
        self.root.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| shown(&self.root))
    }

    /// Every component found, in directory order: root files first, then each component directory.
    pub fn components(&self) -> &[Component] {
        &self.components
    }

    pub fn of_kind(&self, kind: ComponentKind) -> Vec<&Component> {
        self.components.iter().filter(|component| component.kind == kind).collect()
    }

    /// The components that are in context on every request.
    pub fn always_on(&self) -> Vec<&Component> {
        self.components.iter().filter(|component| component.is_always_on()).collect()
    }

    pub fn problems(&self) -> &[ResourceDiagnostic] {
        &self.problems
    }

    pub fn cost(&self) -> Cost {
        let mut cost = Cost::default();
        for component in &self.components {
            match component.activation {
                Activation::AlwaysOn => {
                    cost.always_on_bytes += component.bytes;
                    cost.always_on_files += 1;
                }
                Activation::OnDemand => cost.on_demand += 1,
                Activation::OwnContext => cost.own_context += 1,
                Activation::OnRequest => {}
                Activation::InLoop => cost.in_loop += 1,
            }
        }
        cost
    }

    /// The text of a file of the harness, or `None` for one that is data.
    pub fn text(&self, path: &str) -> Option<&str> {
        self.files.get(path).and_then(Contents::text)
    }

    /// Every file under the root, by `/`-separated relative path: what a diff reads and a copy
    /// carries.
    pub fn files(&self) -> &BTreeMap<String, Contents> {
        &self.files
    }

    pub fn singleton(&self, kind: ComponentKind) -> Option<String> {
        let component = self.of_kind(kind).into_iter().next()?;
        self.text(&component.path).map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned)
    }

    pub fn system_prompt(&self) -> Option<String> {
        self.singleton(ComponentKind::SystemPrompt)
    }

    pub fn guardrails(&self) -> Option<String> {
        self.singleton(ComponentKind::Guardrails)
    }

    pub fn memory(&self) -> Option<String> {
        self.singleton(ComponentKind::Memory)
    }
    /// The definitions under `subagents/`, in directory order.
    pub fn subagents(&self) -> Vec<SubagentDefinition> {
        let mut definitions = Vec::new();
        for component in self.of_kind(ComponentKind::Subagent) {
            let Some(text) = self.text(&component.path) else { continue };
            let (metadata, brief) = parse_markdown_resource(text);
            let tools = metadata
                .get("tools")
                .map(|value| value.split([',', ' ']).map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned).collect::<Vec<_>>());
            definitions.push(SubagentDefinition {
                name: component.name.clone().unwrap_or_default(),
                path: component.path.clone(),
                description: component.description.clone(),
                tools: tools.filter(|tools| !tools.is_empty()),
                max_turns: metadata.get("max-turns").and_then(|value| value.trim().parse().ok()),
                brief: brief.trim().to_owned(),
            });
        }
        definitions
    }

    /// The declarations under `plugin/`, in directory order.
    pub fn plugins(&self) -> Vec<PluginDeclaration> {
        self.of_kind(ComponentKind::Plugin)
            .into_iter()
            .map(|component| {
                let text = self.text(&component.path).unwrap_or_default();
                let (metadata, _) = parse_markdown_resource(text);
                PluginDeclaration {
                    name: component.name.clone().unwrap_or_default(),
                    path: component.path.clone(),
                    extension: metadata.get("extension").filter(|value| !value.is_empty()).cloned(),
                    description: component.description.clone(),
                }
            })
            .collect()
    }

    /// Copy the whole directory, component for component, and open the copy. A harness is copied
    /// rather than referenced so a proposal can be edited without touching what it came from.
    pub fn copy_to(&self, destination: &Path) -> Result<Harness, HarnessError> {
        if destination.exists() {
            return Err(HarnessError(format!("{} already exists; a copy is made into a directory that is not there", shown(destination))));
        }
        // The obvious way to keep a candidate is to put it next to what it came from, and the
        // obvious way to lose a whole run is to put it *inside* it: the copy walks the source, and
        // a destination under the source is part of what it walks.
        if destination.starts_with(&self.root) {
            return Err(HarnessError(format!("{} is inside the harness at {}; a copy goes somewhere else", shown(destination), shown(&self.root))));
        }
        copy_tree(&self.root, destination).map_err(|error| HarnessError(format!("could not copy the harness to {}: {error}", shown(destination))))?;
        Harness::open(destination)
    }
    /// What `other` changed against `self`, file by file. The pair is the evidence a composition
    /// is made of: a candidate is only worth its diff.
    pub fn diff(&self, other: &Harness) -> HarnessDiff {
        let mut changes = Vec::new();
        let mut always_on_delta = 0i64;
        let paths: Vec<&String> = {
            let mut paths: Vec<&String> = self.files.keys().chain(other.files.keys()).collect();
            paths.sort();
            paths.dedup();
            paths
        };
        for path in paths.iter().map(|path| path.as_str()) {
            let before = self.files.get(path);
            let after = other.files.get(path);
            if before == after {
                continue;
            }
            let kind = ComponentKind::owning(path);
            let activation = kind.map(|kind| kind.activation()).unwrap_or(Activation::OnDemand);
            // Only text that goes into every request moves the cost, and only when it is text on
            // both sides: a file that turned into data is not a cheaper prompt, it is a broken harness.
            let counted = |contents: Option<&Contents>| contents.and_then(Contents::text).map(str::len).unwrap_or(0) as i64;
            let delta = if activation.costs_context() { counted(after) - counted(before) } else { 0 };
            always_on_delta += delta;
            changes.push(ComponentChange {
                kind: match (before, after) {
                    (None, Some(_)) => ChangeKind::Added,
                    (Some(_), None) => ChangeKind::Removed,
                    _ => ChangeKind::Changed,
                },
                path: path.to_owned(),
                component: kind,
                before: before.map(Contents::bytes),
                after: after.map(Contents::bytes),
                always_on_delta: delta,
            });
        }
        HarnessDiff { changes, always_on_delta }
    }

    /// The rules a harness has to hold to be worth running. These are the checks that decide
    /// whether a proposal survives: a component that cannot be reached is not a smaller harness,
    /// it is a harness with a hole in it.
    pub fn validate(&self) -> Vec<ResourceDiagnostic> {
        let mut notes = Vec::new();
        if self.components.is_empty() {
            // A directory with nothing in it that mounts is not a small harness. It is the wrong
            // directory — a typo, or the project root — and the two readings are worth telling
            // apart, because one says "this is not a harness" and the other says "this was meant to
            // be one and is empty".
            let message = if is_harness_like(&self.root) {
                "has the directories a harness has and no component in any of them: a skill is `skills/<name>/SKILL.md`, a subagent `subagents/<name>/AGENT.md`, a plugin `plugin/<name>.md`, a script any file in `scripts/`"
                    .to_owned()
            } else {
                "has none of the eight components a harness is made of, so a run pointed here changes nothing; `tau harness init` writes a skeleton".to_owned()
            };
            notes.push(self.problem(Severity::Error, message, &self.root));
        }
        let always_on: String = self
            .of_kind(ComponentKind::SystemPrompt)
            .into_iter()
            .chain(self.of_kind(ComponentKind::Guardrails))
            .chain(self.of_kind(ComponentKind::Memory))
            .chain(self.of_kind(ComponentKind::ToolGuidance))
            .filter_map(|component| self.text(&component.path))
            .collect::<Vec<_>>()
            .join("\n");

        for component in self.always_on() {
            let Some(text) = self.text(&component.path) else { continue };
            if text.trim().is_empty() {
                notes.push(self.problem(
                    Severity::Warning,
                    "an empty file is still a component: it costs a slot in the prompt and says nothing".to_owned(),
                    &self.root.join(&component.path),
                ));
            }
            if text.contains("{{") || text.contains("}}") {
                notes.push(self.problem(
                    Severity::Warning,
                    "a double brace is a template placeholder that was never substituted; the agent reads it literally".to_owned(),
                    &self.root.join(&component.path),
                ));
            }
        }

        // Tau advertises every model-invocable skill in the system prompt, so a named trigger is
        // only *required* where the author opted out of that. Those are the skills nothing will
        // ever open.
        let bodies: Vec<(&Component, String)> = self
            .of_kind(ComponentKind::Skill)
            .into_iter()
            .filter_map(|component| self.text(&component.path).map(|text| (component, text.to_owned())))
            .collect();
        for (component, text) in &bodies {
            let (metadata, _) = parse_markdown_resource(text);
            let opted_out = metadata.get("disable-model-invocation").is_some_and(|value| value.trim().eq_ignore_ascii_case("true"));
            let name = component.name.clone().unwrap_or_default();
            if opted_out && !always_on.contains(&name) {
                notes.push(self.problem(
                    Severity::Error,
                    format!("the skill {name} says it is not offered to the model, and no always-on file names it: nothing will ever open it"),
                    &self.root.join(&component.path),
                ));
            }
            if !metadata.contains_key("description") && derive_description(&body_of(text)).is_none() {
                notes.push(self.problem(
                    Severity::Warning,
                    format!("the skill {name} has no description, so the model has one line less than nothing to decide with"),
                    &self.root.join(&component.path),
                ));
            }
            notes.extend(self.dangling_scripts(&format!("the skill {name}"), text, Some(&name)));
        }
        notes.extend(self.dangling_scripts("the always-on text", &always_on, None));

        for declaration in self.plugins() {
            // Table 5's C8 is `plugin/<name>.ts`: code interposed in the tool loop. Tau's extensions are
            // compiled into the binary, so a TypeScript file here cannot be loaded no matter what it
            // contains — and demanding front matter from it ("names no extension") would be a rule about
            // a format that was never meant to carry one. The honest report is that the component is
            // inert here, and the fix is a Tau extension, not a header.
            if !declaration.path.to_ascii_lowercase().ends_with(".md") {
                notes.push(self.problem(
                    Severity::Warning,
                    format!(
                        "{} is middleware in another runtime; Tau loads extensions at build time, so this file changes nothing when the harness mounts",
                        declaration.path
                    ),
                    &self.root.join(&declaration.path),
                ));
                continue;
            }
            if declaration.extension.is_none() {
                notes.push(self.problem(
                    Severity::Error,
                    format!("{} names no extension, so mounting it does nothing", declaration.path),
                    &self.root.join(&declaration.path),
                ));
            }
        }
        for definition in self.subagents() {
            if definition.description.is_none() {
                notes.push(self.problem(
                    Severity::Warning,
                    format!("the subagent {} has no description, so nothing can tell when to delegate to it", definition.name),
                    &self.root.join(&definition.path),
                ));
            }
        }
        notes.extend(self.problems.iter().cloned());
        notes.sort_by_key(|note| (note.path.clone().unwrap_or_default(), note.message.clone()));
        // One missing script named in two files is one problem, not two.
        notes.dedup_by(|a, b| a.path == b.path && a.message == b.message);
        notes
    }

    /// `scripts/<name>` mentioned in `text`, where `<name>` is neither a script of the harness nor
    /// a helper beside the skill that names it (`owner` is that skill's directory).
    fn dangling_scripts(&self, where_: &str, text: &str, owner: Option<&str>) -> Vec<ResourceDiagnostic> {
        let mut notes = Vec::new();
        let mut from = 0;
        while let Some(found) = text[from..].find("scripts/") {
            let start = from + found;
            let tail = &text[start + "scripts/".len()..];
            let name: String = tail.chars().take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')).collect();
            from = start + "scripts/".len() + name.chars().count();
            if name.is_empty() || name.contains('/') {
                continue;
            }
            let harness_path = format!("scripts/{name}");
            let beside = owner.map(|directory| format!("skills/{directory}/scripts/{name}"));
            let exists = self.files.contains_key(&harness_path) || beside.as_deref().is_some_and(|path| self.files.contains_key(path));
            if !exists {
                notes.push(self.problem(
                    Severity::Error,
                    format!("{where_} invokes `scripts/{name}`, which is not in this harness: the agent will be told to run something that is not there"),
                    &self.root.join(&harness_path),
                ));
            }
        }
        notes
    }
}

/// Whether the directory looks like it was meant to be a harness: it has at least one component.
/// `tau harness validate` says so when a person points at the wrong folder.
pub fn is_harness_like(root: &Path) -> bool {
    let entries = sorted_entries(root);
    !entries.is_empty()
        && (entries.iter().any(|path| {
            path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy().to_lowercase();
                matches!(name.as_str(), "system-prompt.md" | "guardrails.md" | "memory.md" | "tool-guidance.md")
            })
        }) || entries.iter().any(|path| {
            path.is_dir() && matches!(path.file_name().unwrap_or_default().to_string_lossy().as_ref(), "skills" | "subagents" | "scripts" | "plugin")
        }))
}

/// Copy a directory: its files, and its directories including the empty ones a `.gitkeep` holds.
pub(crate) fn copy_tree(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(destination)?;
    for entry in sorted_entries(source) {
        let name = match entry.file_name() {
            Some(name) => name.to_owned(),
            None => continue,
        };
        let target = destination.join(name);
        if entry.is_dir() {
            copy_tree(&entry, &target)?;
        } else {
            std::fs::copy(&entry, &target).map(|_| ())?;
        }
    }
    Ok(())
}

fn body_of(text: &str) -> String {
    let (_, body) = parse_markdown_resource(text);
    body
}

/// Whether a file was added, removed, or changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Removed,
    Changed,
}

impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Added => "+",
            Self::Removed => "-",
            Self::Changed => "~",
        }
    }
}

/// One file that differs between two harnesses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentChange {
    pub kind: ChangeKind,
    pub path: String,
    /// `None` for a file inside a component, like a skill's own helper.
    pub component: Option<ComponentKind>,
    pub before: Option<u64>,
    pub after: Option<u64>,
    /// Bytes this change adds to (or takes from) what every request pays for.
    pub always_on_delta: i64,
}

/// The difference between two harnesses.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HarnessDiff {
    pub changes: Vec<ComponentChange>,
    pub always_on_delta: i64,
}

impl HarnessDiff {
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Which of the eight components this edit touched, for a composition that has to say so.
    pub fn touched(&self) -> Vec<ComponentKind> {
        let mut kinds: Vec<ComponentKind> = self.changes.iter().flat_map(|change| change.component).collect();
        kinds.sort();
        kinds.dedup();
        kinds
    }

    /// One line per changed file, with the sign and the size on each side. The cost is a separate
    /// line, because a caller that records the changes wants them without a summary mixed in.
    pub fn lines(&self) -> Vec<String> {
        self.changes
            .iter()
            .map(|change| {
                let component = change.component.map(|kind| kind.as_str()).unwrap_or("part of a component");
                let (before, after) = (change.before.unwrap_or(0), change.after.unwrap_or(0));
                format!("{} {} [{component}] {before} B -> {after} B", change.kind.as_str(), change.path)
            })
            .collect()
    }

    /// The lines, with the change in always-on bytes on the end.
    pub fn format(&self) -> String {
        if self.is_empty() {
            return "identical: no file differs".to_owned();
        }
        let mut lines = self.lines();
        lines.push(format!("always-on cost: {:+} B", self.always_on_delta));
        lines.join("\n")
    }
}

#[cfg(test)]
pub(crate) mod tests;
