//! Mounting a harness: what the files become in a session.
//!
//! A harness directory is inert. Mounting it is what turns each component into the thing the
//! runtime reads: the prompt it replaces, the sections it adds, the skill directory it puts on the
//! search path, the extensions it asks for. Everything here is a mapping onto machinery Tau already
//! has, which is the point — a mounted harness is not a second way to run a session, it is Tau's
//! own prompt, skills and extensions with their source pointed at a directory.

use std::path::{Path, PathBuf};

use tau_agent::AgentTool;

use crate::resources::{ResourceDiagnostic, Severity};
use crate::system_prompt::PromptSection;

use super::components::{ComponentKind, Harness, HarnessError, PluginDeclaration, SubagentDefinition, shown};

/// The tools known to read a mounted harness's `subagents/` definitions. An extension that
/// delegates and reads them through [`CodingSession::mounted_harness`](crate::CodingSession) should
/// add its tool's name here, or the harness will say its definitions are unreachable.
pub const DELEGATING_TOOLS: [&str; 3] = ["subagent", "task", "tasks"];

/// What a harness contributes to one session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mount {
    /// The harness that was read. A proposal edits this directory and diffs against it.
    pub harness: Harness,
    /// `system-prompt.md`, and where it came from: it replaces Tau's prompt and any `SYSTEM.md`.
    pub system_prompt: Option<(String, String)>,
    /// Guardrails, memory, tool guidance and the script list, in that order.
    pub sections: Vec<PromptSection>,
    /// What `plugin/*.md` asks for.
    pub plugins: Vec<PluginDeclaration>,
    /// What `subagents/*.md` defines, for an extension that can delegate to them.
    pub subagents: Vec<SubagentDefinition>,
    /// What was wrong with the harness, from its own [`Harness::validate`] rules.
    pub diagnostics: Vec<ResourceDiagnostic>,
}

/// What a run can mount: the tools it has, and the extensions compiled into it. A harness can name
/// either, and a name that resolves to nothing is a hole in the harness rather than a harness.
#[derive(Debug, Clone, Copy, Default)]
pub struct Availability<'a> {
    pub tools: &'a [AgentTool],
    pub extensions: &'a [&'a str],
}

impl Mount {
    /// Read the harness at `root`, and work out what it would contribute. Validation problems
    /// become diagnostics rather than errors: a harness with a warning still runs, and the person
    /// sees the warning in `/resources` rather than being refused the session.
    pub fn load(root: &Path) -> Result<Self, HarnessError> {
        let harness = Harness::open(root)?;
        let diagnostics = harness.validate();
        let system_prompt = harness.system_prompt().map(|text| (text, format!("{}/system-prompt.md", shown(harness.root()))));
        let mut sections = Vec::new();
        for (kind, title) in [(ComponentKind::Guardrails, "Guardrails"), (ComponentKind::Memory, "Memory"), (ComponentKind::ToolGuidance, "Tool guidance")] {
            let Some(body) = harness.singleton(kind) else { continue };
            let path = harness.of_kind(kind).into_iter().next().map(|component| component.path.clone()).unwrap_or_default();
            sections.push(PromptSection { title: Some(title.to_owned()), body, source: format!("{}/{}", shown(harness.root()), path) });
        }
        if let Some(body) = script_index(&harness) {
            sections.push(PromptSection { title: Some("Scripts".to_owned()), body, source: format!("{}/scripts", shown(harness.root())) });
        }
        Ok(Mount { harness, system_prompt, sections, plugins: Vec::new(), subagents: Vec::new(), diagnostics })
    }

    /// The extra skill directories to search, highest precedence last. A mounted harness's skills
    /// win over a user's of the same name, the way a project's win over a user's.
    pub fn skills_dirs(&self) -> Vec<PathBuf> {
        let directory = self.harness.root().join("skills");
        (!self.harness.of_kind(ComponentKind::Skill).is_empty() && directory.is_dir()).then_some(directory).into_iter().collect()
    }

    /// The scripts of the harness, in directory order, for an agent that has `bash`.
    pub fn scripts(&self) -> Vec<(String, PathBuf)> {
        self.harness
            .of_kind(ComponentKind::Script)
            .into_iter()
            .map(|component| (component.name.clone().unwrap_or_default(), self.harness.root().join(&component.path)))
            .collect()
    }

    /// What the harness asks for that this run does not have. Reported rather than silently
    /// ignored: a harness that mounts three guardrails and one plugin is not the harness its author
    /// wrote, and the difference is invisible from the prompt.
    pub fn check(&mut self, available: Availability<'_>) {
        for declaration in self.harness.plugins() {
            let Some(extension) = &declaration.extension else { continue };
            if !available.extensions.iter().any(|name| name == extension) {
                self.diagnostics.push(
                    ResourceDiagnostic::new(
                        "harness",
                        Severity::Warning,
                        format!(
                            "{} asks for the extension `{extension}`, which is not in this build; `tau install` it or take the plugin out of the harness",
                            declaration.path
                        ),
                    )
                    .at(self.harness.root().join(&declaration.path)),
                );
            }
        }
        self.plugins = self.harness.plugins();
        self.subagents = self.harness.subagents();
        if self.subagents.is_empty() {
            return;
        }
        // A definition is only reachable through something that can delegate. Tau's own tools do
        // not; the `subagents` example extension does, and registers the tool that would read them.
        let delegated = available.tools.iter().any(|tool| DELEGATING_TOOLS.contains(&tool.name.as_str()));
        if !delegated {
            self.diagnostics.push(ResourceDiagnostic::new(
                "harness",
                Severity::Warning,
                format!(
                    "{} subagent definition(s) are mounted and nothing in this run can delegate to them: the `subagents` extension registers the tool that reads them",
                    self.subagents.len()
                ),
            )
            .at(self.harness.root().join("subagents")));
        }
    }

    /// A short description of the mount, for `/resources` and for a run record.
    pub fn describe(&self) -> String {
        let cost = self.harness.cost();
        format!("{} — {}", shown(self.harness.root()), cost.format())
    }
}

/// The always-on list of the harness's deterministic helpers: name, and the one line the file
/// says about itself. A harness with no scripts adds nothing to the prompt.
fn script_index(harness: &Harness) -> Option<String> {
    let scripts = harness.of_kind(ComponentKind::Script);
    if scripts.is_empty() {
        return None;
    }
    let root = shown(harness.root());
    let lines: Vec<String> = scripts
        .iter()
        .map(|component| {
            let name = component.name.clone().unwrap_or_default();
            let path = format!("{root}/scripts/{name}");
            match &component.description {
                Some(summary) => format!("- `scripts/{name}`: {summary} (`{path}`)"),
                None => format!("- `scripts/{name}` (`{path}`)"),
            }
        })
        .collect();
    Some(format!(
        "Run these with `bash` instead of doing the work by hand. They are part of the harness, so they are as trustworthy as the prompt:\n{}",
        lines.join("\n")
    ))
}

#[cfg(test)]
mod tests;
