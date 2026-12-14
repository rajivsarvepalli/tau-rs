//! Where Markdown resources (skills, prompt templates, system-prompt files, themes) are looked
//! for, and the small helpers they share.
//!
//! User-level directories come first and project-level ones last, so a project can override a
//! user resource of the same name. Project directories are only searched when the project is
//! trusted.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::paths::TauPaths;

/// A resource could not be loaded or used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ResourceError(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// Something worth telling the user about resource discovery that did not stop it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceDiagnostic {
    /// `skill`, `prompt`, `context`, `system-prompt`, `theme`, `extension`.
    pub kind: &'static str,
    pub name: Option<String>,
    pub path: Option<PathBuf>,
    pub message: String,
    pub severity: Severity,
}

impl ResourceDiagnostic {
    pub fn new(kind: &'static str, severity: Severity, message: impl Into<String>) -> Self {
        Self { kind, name: None, path: None, message: message.into(), severity }
    }

    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn at(mut self, path: impl Into<PathBuf>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// One readable line.
    pub fn format(&self) -> String {
        let mut label = format!("{} {}", self.severity.as_str(), self.kind);
        if let Some(name) = &self.name {
            label.push(' ');
            label.push_str(name);
        }
        match &self.path {
            Some(path) => format!("{label}: {} ({})", self.message, path.display()),
            None => format!("{label}: {}", self.message),
        }
    }
}

/// The directories resources are loaded from for one working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourcePaths {
    pub paths: TauPaths,
    pub cwd: PathBuf,
    /// Whether project-level resources may be loaded: the project is trusted.
    pub project_enabled: bool,
    /// Directories a mounted harness adds to the search, last of all: highest precedence. A
    /// harness is chosen for the run, so it outranks what a project or a person happens to have
    /// under the same name. Only skills are searched here; a harness has no prompt templates or
    /// themes to contribute.
    pub extra: Vec<PathBuf>,
}

fn dedupe(directories: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = Vec::new();
    for directory in directories {
        if !seen.contains(&directory) {
            seen.push(directory);
        }
    }
    seen
}

impl ResourcePaths {
    pub fn new(paths: TauPaths, cwd: impl Into<PathBuf>, project_enabled: bool) -> Self {
        Self { paths, cwd: cwd.into(), project_enabled, extra: Vec::new() }
    }

    /// Add the highest-precedence layer, from a mounted harness.
    pub fn with_extra(mut self, extra: impl IntoIterator<Item = PathBuf>) -> Self {
        self.extra = extra.into_iter().collect();
        self
    }

    fn layered(&self, name: &str, with_agents: bool) -> Vec<PathBuf> {
        let mut directories = vec![self.paths.home.join(name)];
        if with_agents {
            directories.push(self.paths.agents_home.join(name));
        }
        if self.project_enabled {
            directories.push(self.paths.project_tau_dir(&self.cwd).join(name));
            if with_agents {
                directories.push(self.paths.project_agents_dir(&self.cwd).join(name));
            }
        }
        dedupe(directories)
    }

    /// Skill directories, lowest precedence first.
    pub fn skills_dirs(&self) -> Vec<PathBuf> {
        let mut directories = self.layered("skills", true);
        directories.extend(self.extra.iter().cloned());
        dedupe(directories)
    }

    /// Prompt template directories, lowest precedence first.
    pub fn prompts_dirs(&self) -> Vec<PathBuf> {
        self.layered("prompts", true)
    }

    /// Theme directories, lowest precedence first. Themes are Tau's own, so `.agents` is not searched.
    pub fn themes_dirs(&self) -> Vec<PathBuf> {
        self.layered("themes", false)
    }
}

/// Parse the simple `key: value` front matter of a Markdown resource.
///
/// Returns the metadata and the body. Only single-line string values are understood; this keeps
/// resources readable by hand and avoids a YAML dependency.
pub fn parse_markdown_resource(text: &str) -> (HashMap<String, String>, String) {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let Some(rest) = normalized.strip_prefix("---\n") else {
        return (HashMap::new(), normalized);
    };
    let Some(end) = rest.find("\n---").or_else(|| rest.starts_with("---").then_some(0)) else {
        return (HashMap::new(), normalized);
    };
    let (front_matter, body) = if rest.starts_with("---") && end == 0 { ("", &rest[3..]) } else { (&rest[..end], &rest[end + 4..]) };
    // The closing fence must end its line.
    let body = match body.strip_prefix('\n') {
        Some(body) => body,
        None if body.is_empty() => body,
        None => return (HashMap::new(), normalized),
    };
    let mut metadata = HashMap::new();
    for line in front_matter.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let value = value.trim().trim_matches(|ch| ch == '"' || ch == '\'');
            metadata.insert(key.trim().to_owned(), value.to_owned());
        }
    }
    (metadata, body.to_owned())
}

/// A one-line description taken from the first non-blank line of a Markdown body.
pub fn derive_description(content: &str) -> Option<String> {
    let line = content.lines().map(str::trim).find(|line| !line.is_empty())?;
    let line = line.trim_start_matches('#').trim();
    (!line.is_empty()).then(|| line.to_owned())
}

/// The entries of a directory sorted by name. A missing or unreadable directory is empty.
pub(crate) fn sorted_entries(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else { return Vec::new() };
    let mut paths: Vec<PathBuf> = entries.filter_map(|entry| entry.ok().map(|entry| entry.path())).collect();
    paths.sort();
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_go_from_user_to_project_and_respect_trust() {
        let paths = TauPaths::new("/home/u/.tau", "/home/u/.agents");
        let trusted = ResourcePaths::new(paths.clone(), "/work/p", true);
        assert_eq!(
            trusted.skills_dirs(),
            ["/home/u/.tau/skills", "/home/u/.agents/skills", "/work/p/.tau/skills", "/work/p/.agents/skills"].map(PathBuf::from)
        );
        assert_eq!(trusted.themes_dirs(), ["/home/u/.tau/themes", "/work/p/.tau/themes"].map(PathBuf::from));
        let untrusted = ResourcePaths::new(paths, "/work/p", false);
        assert_eq!(untrusted.prompts_dirs(), ["/home/u/.tau/prompts", "/home/u/.agents/prompts"].map(PathBuf::from));
    }

    #[test]
    fn front_matter_is_simple_key_value_lines() {
        let (metadata, body) =
            parse_markdown_resource("---\r\ndescription: \"Review a change\"\n# comment\ndisable-model-invocation: true\n---\n# Review\nSteps\n");
        assert_eq!(metadata["description"], "Review a change");
        assert_eq!(metadata["disable-model-invocation"], "true");
        assert_eq!(body, "# Review\nSteps\n");
        let (metadata, body) = parse_markdown_resource("# No front matter\ntext");
        assert!(metadata.is_empty());
        assert_eq!(body, "# No front matter\ntext");
        let (metadata, body) = parse_markdown_resource("---\nunclosed: yes\nbody");
        assert!(metadata.is_empty() && body.starts_with("---\n"));
        let (metadata, body) = parse_markdown_resource("---\n---\nonly body");
        assert!(metadata.is_empty());
        assert_eq!(body, "only body");
    }

    #[test]
    fn descriptions_and_diagnostics() {
        assert_eq!(derive_description("\n\n## Deploy checklist\nmore").as_deref(), Some("Deploy checklist"));
        assert_eq!(derive_description("plain first line").as_deref(), Some("plain first line"));
        assert_eq!(derive_description("  \n"), None);
        let diagnostic = ResourceDiagnostic::new("skill", Severity::Warning, "overrides another").named("deploy").at("/x/SKILL.md");
        assert_eq!(diagnostic.format(), "warning skill deploy: overrides another (/x/SKILL.md)");
    }
}
