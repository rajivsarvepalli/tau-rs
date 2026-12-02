//! Skills: Markdown instructions for a specific task, one directory each with a `SKILL.md`.
//!
//! The model sees each skill's name, description and location in the system prompt and reads
//! the file when a task matches. A user can also invoke one directly with `/skill:<name>`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::resources::{ResourceDiagnostic, ResourceError, ResourcePaths, Severity, derive_description, parse_markdown_resource, sorted_entries};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// The name of the skill's directory.
    pub name: String,
    /// The `SKILL.md` file.
    pub path: PathBuf,
    /// The body, without front matter.
    pub content: String,
    pub description: Option<String>,
    /// Keep the skill out of the system prompt; it can still be invoked with `/skill:<name>`.
    pub disable_model_invocation: bool,
}

fn load_skill(name: &str, path: &Path) -> std::io::Result<Skill> {
    let raw = std::fs::read_to_string(path)?;
    let (metadata, content) = parse_markdown_resource(&raw);
    let description = metadata.get("description").filter(|value| !value.is_empty()).cloned().or_else(|| derive_description(&content));
    let disable_model_invocation = metadata.get("disable-model-invocation").is_some_and(|value| value.trim().eq_ignore_ascii_case("true"));
    Ok(Skill { name: name.to_owned(), path: path.to_path_buf(), content, description, disable_model_invocation })
}

fn load_directory(directory: &Path, diagnostics: &mut Vec<ResourceDiagnostic>) -> Vec<Skill> {
    let mut skills = Vec::new();
    for entry in sorted_entries(directory) {
        let name = entry.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        if entry.is_dir() {
            let path = entry.join("SKILL.md");
            if !path.is_file() {
                continue;
            }
            match load_skill(&name, &path) {
                Ok(skill) => skills.push(skill),
                Err(error) => {
                    diagnostics.push(ResourceDiagnostic::new("skill", Severity::Error, format!("could not read skill: {error}")).named(name).at(path))
                }
            }
        } else if entry.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("md")) && !name.eq_ignore_ascii_case("AGENTS.md") {
            let stem = entry.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
            let target = directory.join(&stem).join("SKILL.md");
            diagnostics.push(
                ResourceDiagnostic::new(
                    "skill",
                    Severity::Info,
                    format!("a skill is a directory with a SKILL.md file; move this file to {}", target.display()),
                )
                .named(stem)
                .at(entry),
            );
        }
    }
    skills
}

/// Load skills from every skill directory. A later directory overrides an earlier one by name.
pub fn load_skills(paths: &ResourcePaths) -> (Vec<Skill>, Vec<ResourceDiagnostic>) {
    let mut diagnostics = Vec::new();
    let mut by_name: BTreeMap<String, Skill> = BTreeMap::new();
    for directory in paths.skills_dirs() {
        for skill in load_directory(&directory, &mut diagnostics) {
            if let Some(previous) = by_name.get(&skill.name) {
                diagnostics.push(
                    ResourceDiagnostic::new("skill", Severity::Warning, format!("overrides lower-precedence resource at {}", previous.path.display()))
                        .named(skill.name.clone())
                        .at(skill.path.clone()),
                );
            }
            by_name.insert(skill.name.clone(), skill);
        }
    }
    (by_name.into_values().collect(), diagnostics)
}

/// The message a skill invocation becomes.
pub fn format_skill_invocation(skill: &Skill, request: Option<&str>) -> String {
    let directory = skill.path.parent().unwrap_or(Path::new("."));
    let block = format!(
        "<skill name=\"{}\" location=\"{}\">\nReferences are relative to {}.\n\n{}\n</skill>",
        skill.name,
        skill.path.display(),
        directory.display(),
        skill.content.trim()
    );
    match request.map(str::trim).filter(|request| !request.is_empty()) {
        Some(request) => format!("{block}\n\n{request}"),
        None => block,
    }
}

/// Expand `/skill:<name> [request]`. Returns `Ok(None)` when `text` is not a skill invocation.
pub fn expand_skill_command(text: &str, skills: &[Skill]) -> Result<Option<String>, ResourceError> {
    let Some(rest) = text.trim().strip_prefix("/skill:") else { return Ok(None) };
    let (name, request) = match rest.split_once(char::is_whitespace) {
        Some((name, request)) => (name, Some(request)),
        None => (rest, None),
    };
    if name.is_empty() {
        return Err(ResourceError("Skill command must include a skill name".to_owned()));
    }
    let skill = skills.iter().find(|skill| skill.name == name).ok_or_else(|| {
        let known: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
        let known = if known.is_empty() { "none loaded".to_owned() } else { known.join(", ") };
        ResourceError(format!("Unknown skill: {name}. Available skills: {known}"))
    })?;
    Ok(Some(format_skill_invocation(skill, request)))
}

/// The parts of an expanded skill invocation, for frontends that show it compactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInvocation {
    pub name: String,
    pub location: String,
    pub request: Option<String>,
}

pub fn parse_skill_invocation(text: &str) -> Option<SkillInvocation> {
    let rest = text.strip_prefix("<skill name=\"")?;
    let (name, rest) = rest.split_once("\" location=\"")?;
    let (location, rest) = rest.split_once("\">\n")?;
    let end = rest.rfind("\n</skill>")?;
    let after = &rest[end + "\n</skill>".len()..];
    let request = match after.strip_prefix("\n\n") {
        Some(request) => Some(request.to_owned()),
        None if after.is_empty() => None,
        None => return None,
    };
    Some(SkillInvocation { name: name.to_owned(), location: location.to_owned(), request })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::TauPaths;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn skills_load_by_directory_and_project_overrides_user() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let project = root.path().join("project");
        write(&home.join("skills/deploy/SKILL.md"), "---\ndescription: User deploy\n---\nuser steps\n");
        write(&home.join("skills/review/SKILL.md"), "# Review a change\nLook closely.\n");
        write(&home.join("skills/loose.md"), "not a skill");
        write(&home.join("skills/empty/notes.txt"), "no SKILL.md here");
        write(&project.join(".tau/skills/deploy/SKILL.md"), "---\ndescription: Project deploy\ndisable-model-invocation: TRUE\n---\nproject steps\n");
        let paths = ResourcePaths::new(TauPaths::new(&home, root.path().join("agents")), &project, true);
        let (skills, diagnostics) = load_skills(&paths);
        let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
        assert_eq!(names, ["deploy", "review"]);
        assert_eq!(skills[0].description.as_deref(), Some("Project deploy"));
        assert!(skills[0].disable_model_invocation);
        assert_eq!(skills[1].description.as_deref(), Some("Review a change"));
        let messages: Vec<String> = diagnostics.iter().map(ResourceDiagnostic::format).collect();
        assert!(messages.iter().any(|message| message.starts_with("info skill loose: a skill is a directory")), "{messages:?}");
        assert!(messages.iter().any(|message| message.starts_with("warning skill deploy: overrides lower-precedence")), "{messages:?}");

        let untrusted = ResourcePaths::new(TauPaths::new(&home, root.path().join("agents")), &project, false);
        assert_eq!(load_skills(&untrusted).0[0].description.as_deref(), Some("User deploy"));
    }

    #[test]
    fn invocations_expand_and_parse_back() {
        let skill = Skill {
            name: "deploy".into(),
            path: PathBuf::from("/s/deploy/SKILL.md"),
            content: "\nRun the script.\n".into(),
            description: None,
            disable_model_invocation: false,
        };
        let skills = [skill];
        let expanded = expand_skill_command("/skill:deploy to staging\nplease", &skills).unwrap().unwrap();
        assert_eq!(
            expanded,
            "<skill name=\"deploy\" location=\"/s/deploy/SKILL.md\">\nReferences are relative to /s/deploy.\n\nRun the script.\n</skill>\n\nto staging\nplease"
        );
        let parsed = parse_skill_invocation(&expanded).unwrap();
        assert_eq!((parsed.name.as_str(), parsed.request.as_deref()), ("deploy", Some("to staging\nplease")));
        assert_eq!(expand_skill_command("/skill:deploy", &skills).unwrap().map(|text| text.ends_with("</skill>")), Some(true));
        assert_eq!(expand_skill_command("plain prompt", &skills).unwrap(), None);
        let error = expand_skill_command("/skill:nope", &skills).unwrap_err();
        assert_eq!(error.0, "Unknown skill: nope. Available skills: deploy");
        assert!(expand_skill_command("/skill:", &skills).is_err());
    }
}
