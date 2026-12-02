//! Prompt templates: reusable prompts invoked by name, `/name arguments`.
//!
//! A template is a Markdown file in a prompts directory; its file name is its command name.
//! Arguments are substituted shell-style: `$1`, `$2`, `$@`, `$ARGUMENTS`, `${1:-default}`,
//! `${@:2}` and `${@:2:3}`, plus `{{ arguments }}`. A template that names no argument gets the
//! arguments appended after a blank line.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::resources::{ResourceDiagnostic, ResourcePaths, Severity, derive_description, parse_markdown_resource, sorted_entries};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptTemplate {
    /// The file name without `.md`.
    pub name: String,
    pub path: PathBuf,
    /// The body, without front matter.
    pub content: String,
    pub description: Option<String>,
}

fn load_directory(directory: &Path, reserved: &[&str], diagnostics: &mut Vec<ResourceDiagnostic>) -> Vec<PromptTemplate> {
    let mut templates = Vec::new();
    for path in sorted_entries(directory) {
        if !path.is_file() || !path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("md")) {
            continue;
        }
        let name = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
        let normalized = name.to_lowercase();
        if reserved.iter().any(|reserved| *reserved == normalized) {
            let kind = if crate::commands::find_builtin(&normalized).is_some() { "built-in" } else { "extension" };
            diagnostics.push(
                ResourceDiagnostic::new("prompt", Severity::Warning, format!("the name is taken by the {kind} /{normalized} command; template ignored"))
                    .named(name)
                    .at(path),
            );
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(raw) => {
                let (metadata, content) = parse_markdown_resource(&raw);
                let description = metadata.get("description").filter(|value| !value.is_empty()).cloned().or_else(|| derive_description(&content));
                templates.push(PromptTemplate { name, path, content, description });
            }
            Err(error) => {
                diagnostics.push(ResourceDiagnostic::new("prompt", Severity::Error, format!("could not read prompt template: {error}")).named(name).at(path))
            }
        }
    }
    templates
}

/// Load prompt templates from every prompts directory. A later directory overrides an earlier
/// one by name. Templates named like a built-in or extension command (`reserved`) are skipped.
pub fn load_prompt_templates(paths: &ResourcePaths, reserved: &[&str]) -> (Vec<PromptTemplate>, Vec<ResourceDiagnostic>) {
    let mut diagnostics = Vec::new();
    let mut by_name: BTreeMap<String, PromptTemplate> = BTreeMap::new();
    for directory in paths.prompts_dirs() {
        for template in load_directory(&directory, reserved, &mut diagnostics) {
            let key = template.name.to_lowercase();
            if let Some(previous) = by_name.get(&key) {
                diagnostics.push(
                    ResourceDiagnostic::new("prompt", Severity::Warning, format!("overrides lower-precedence resource at {}", previous.path.display()))
                        .named(template.name.clone())
                        .at(template.path.clone()),
                );
            }
            by_name.insert(key, template);
        }
    }
    (by_name.into_values().collect(), diagnostics)
}

/// Split invocation arguments on whitespace; single or double quotes keep spaces together.
pub fn parse_arguments(text: &str) -> Vec<String> {
    let mut arguments = Vec::new();
    let mut current = String::new();
    let mut in_argument = false;
    let mut quote: Option<char> = None;
    for ch in text.chars() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => current.push(ch),
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                in_argument = true;
            }
            None if ch.is_whitespace() => {
                if in_argument {
                    arguments.push(std::mem::take(&mut current));
                    in_argument = false;
                }
            }
            None => {
                current.push(ch);
                in_argument = true;
            }
        }
    }
    if in_argument {
        arguments.push(current);
    }
    arguments
}

fn positional(arguments: &[String], number: &str) -> Option<String> {
    let index: usize = number.parse().ok()?;
    Some(index.checked_sub(1).and_then(|index| arguments.get(index)).cloned().unwrap_or_default())
}

/// The value of the text inside `${...}`, or `None` when it is not an argument form.
fn braced(inner: &str, arguments: &[String]) -> Option<String> {
    let all = || arguments.join(" ");
    if let Some((target, default)) = inner.split_once(":-") {
        let value = match target {
            "@" | "ARGUMENTS" => all(),
            number => positional(arguments, number)?,
        };
        return Some(if value.is_empty() { default.to_owned() } else { value });
    }
    let slice = inner.strip_prefix("@:")?;
    let (start, length) = match slice.split_once(':') {
        Some((start, length)) => (start, Some(length.parse::<usize>().ok()?)),
        None => (slice, None),
    };
    let start = start.parse::<usize>().ok()?.saturating_sub(1).min(arguments.len());
    let end = length.map_or(arguments.len(), |length| (start + length).min(arguments.len()));
    Some(arguments[start..end].join(" "))
}

/// Substitute argument placeholders. Returns the text and whether any placeholder was found.
pub fn substitute_arguments(content: &str, arguments: &[String]) -> (String, bool) {
    let all = arguments.join(" ");
    let mut output = String::with_capacity(content.len());
    let mut used = false;
    let mut rest = content;
    while let Some(position) = rest.find(['$', '{']) {
        output.push_str(&rest[..position]);
        let tail = &rest[position..];
        if let Some(after) = tail.strip_prefix("${") {
            if let Some(end) = after.find('}')
                && let Some(value) = braced(&after[..end], arguments)
            {
                output.push_str(&value);
                used = true;
                rest = &after[end + 1..];
                continue;
            }
        } else if let Some(after) = tail.strip_prefix('$') {
            if let Some(after) = after.strip_prefix("ARGUMENTS").or_else(|| after.strip_prefix('@')) {
                output.push_str(&all);
                used = true;
                rest = after;
                continue;
            }
            let digits = after.len() - after.trim_start_matches(|ch: char| ch.is_ascii_digit()).len();
            if digits > 0 {
                output.push_str(&positional(arguments, &after[..digits]).unwrap_or_default());
                used = true;
                rest = &after[digits..];
                continue;
            }
        } else if let Some(after) = tail.strip_prefix("{{")
            && let Some(end) = after.find("}}")
            && matches!(after[..end].trim(), "arguments" | "args")
        {
            output.push_str(&all);
            used = true;
            rest = &after[end + 2..];
            continue;
        }
        let first = tail.chars().next().map_or(1, char::len_utf8);
        output.push_str(&tail[..first]);
        rest = &tail[first..];
    }
    output.push_str(rest);
    (output, used)
}

/// Expand `/name [arguments]` with a loaded template. Returns `None` when `text` does not name
/// a template, so the caller can treat it as an ordinary prompt.
pub fn expand_prompt_template(text: &str, templates: &[PromptTemplate]) -> Option<String> {
    let text = text.trim();
    let rest = text.strip_prefix('/')?;
    if rest.starts_with('/') || rest.starts_with("skill:") {
        return None;
    }
    let (name, raw_arguments) = match rest.split_once(char::is_whitespace) {
        Some((name, arguments)) => (name, arguments.trim()),
        None => (rest, ""),
    };
    if name.is_empty() {
        return None;
    }
    let template = templates.iter().find(|template| template.name.eq_ignore_ascii_case(name))?;
    let arguments = parse_arguments(raw_arguments);
    let (rendered, used) = substitute_arguments(&template.content, &arguments);
    if !arguments.is_empty() && !used {
        return Some(format!("{}\n\n{raw_arguments}", rendered.trim_end()));
    }
    Some(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::TauPaths;

    fn template(name: &str, content: &str) -> PromptTemplate {
        PromptTemplate { name: name.into(), path: PathBuf::from(format!("/p/{name}.md")), content: content.into(), description: None }
    }

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn arguments_split_on_spaces_and_respect_quotes() {
        assert_eq!(parse_arguments("one \"two words\" 'three more' four"), ["one", "two words", "three more", "four"]);
        assert_eq!(parse_arguments("  \"\"  x"), ["", "x"]);
        assert!(parse_arguments("   ").is_empty());
    }

    #[test]
    fn placeholders_are_substituted_shell_style() {
        let values = arguments(&["api", "v2", "now"]);
        let (text, used) = substitute_arguments("Fix $1 in $2; all: $@ / $ARGUMENTS; missing: [$9]", &values);
        assert_eq!(text, "Fix api in v2; all: api v2 now / api v2 now; missing: []");
        assert!(used);
        let (text, _) = substitute_arguments("${1:-none} ${4:-fallback} ${@:2} ${@:2:1} ${@:-x} {{ args }} {{arguments}}", &values);
        assert_eq!(text, "api fallback v2 now v2 api v2 now api v2 now api v2 now");
        let (text, used) = substitute_arguments("cost is $ 5, ${HOME}, {{ user }} and a {brace}", &values);
        assert_eq!(text, "cost is $ 5, ${HOME}, {{ user }} and a {brace}", "anything that is not an argument form is kept");
        assert!(!used);
        let (text, _) = substitute_arguments("${@:-everything}", &[]);
        assert_eq!(text, "everything");
    }

    #[test]
    fn invocations_expand_by_name_or_fall_through() {
        let templates = [template("Review", "Review $1 carefully."), template("wt", "Create a worktree.\n")];
        assert_eq!(expand_prompt_template("/review src/lib.rs", &templates).as_deref(), Some("Review src/lib.rs carefully."));
        assert_eq!(
            expand_prompt_template("/wt feature-x  from main", &templates).as_deref(),
            Some("Create a worktree.\n\nfeature-x  from main"),
            "a template without placeholders gets the arguments appended"
        );
        assert_eq!(expand_prompt_template("/wt", &templates).as_deref(), Some("Create a worktree.\n"));
        assert_eq!(expand_prompt_template("/unknown thing", &templates), None);
        assert_eq!(expand_prompt_template("/tmp/file.txt", &templates), None);
        assert_eq!(expand_prompt_template("//review x", &templates), None);
        assert_eq!(expand_prompt_template("/skill:review", &templates), None);
        assert_eq!(expand_prompt_template("review", &templates), None);
    }

    #[test]
    fn templates_load_with_overrides_and_reserved_names() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let project = root.path().join("project");
        for (path, text) in [
            (home.join("prompts/review.md"), "---\ndescription: User review\n---\nuser"),
            (home.join("prompts/model.md"), "shadows a command"),
            (home.join("prompts/notes.txt"), "ignored"),
            (project.join(".agents/prompts/review.md"), "# Project review\nproject"),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let paths = ResourcePaths::new(TauPaths::new(&home, root.path().join("agents")), &project, true);
        let (templates, diagnostics) = load_prompt_templates(&paths, &["model", "quit"]);
        assert_eq!(templates.len(), 1);
        assert_eq!(templates[0].description.as_deref(), Some("Project review"));
        let messages: Vec<String> = diagnostics.iter().map(ResourceDiagnostic::format).collect();
        assert!(messages.iter().any(|message| message.contains("taken by the built-in /model command")), "{messages:?}");
        assert!(messages.iter().any(|message| message.contains("overrides lower-precedence resource")), "{messages:?}");
    }
}
