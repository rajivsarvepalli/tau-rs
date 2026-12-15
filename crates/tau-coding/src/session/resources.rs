//! What a session loads around the agent: tools, skills, prompt templates, project
//! instructions, and the system prompt built from them.

use std::collections::BTreeMap;
use std::path::Path;

use tau_agent::AgentTool;

use super::{CodingSession, SessionError, SessionOptions};
use crate::commands::reserved_command_names;
use crate::context_files::{ContextFile, discover_context_files};
use crate::events::{SessionEvent, SessionStartReason};
use crate::extensions::{Registrations, register_extensions};
use crate::harness::{Availability, Mount};
use crate::prompt_templates::{PromptTemplate, load_prompt_templates};
use crate::resources::{ResourceDiagnostic, ResourceError, ResourcePaths, Severity};
use crate::skills::{Skill, load_skills};
use crate::system_prompt::{PromptSection, SystemPrompt, SystemPromptOptions, build_system_prompt, today};
use crate::tools::{ToolEnv, coding_tools};
use crate::trust::{TrustOptions, format_trust_diagnostic, resolve_trust};

/// The resources loaded for a session.
#[derive(Debug, Clone, Default)]
pub struct SessionResources {
    pub skills: Vec<Skill>,
    pub prompt_templates: Vec<PromptTemplate>,
    /// Project instruction files, broadest first.
    pub context_files: Vec<ContextFile>,
    /// A replacement for Tau's system prompt, and where it comes from.
    pub custom_prompt: Option<(String, String)>,
    /// Text added after the system prompt, in order.
    pub append_sections: Vec<PromptSection>,
    /// The harness mounted for this session, and what it contributed.
    pub mounted: Option<Mount>,
    pub diagnostics: Vec<ResourceDiagnostic>,
}

fn read_prompt_file(path: &Path, diagnostics: &mut Vec<ResourceDiagnostic>) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Some(text.trim().to_owned()).filter(|text| !text.is_empty()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            let message = format!("could not read the system prompt file: {error}");
            diagnostics.push(ResourceDiagnostic::new("system-prompt", Severity::Warning, message).at(path));
            None
        }
    }
}

/// Load skills, prompt templates, instruction files and system prompt files. Project-level
/// ones are read only when the project is trusted.
pub(crate) fn load_resources(
    options: &SessionOptions,
    cwd: &Path,
    project_enabled: bool,
    registrations: &Registrations,
    tools: &[AgentTool],
) -> Result<SessionResources, ResourceError> {
    let mut resources = SessionResources::default();
    // The harness is read first, because it decides where skills are looked for and what the
    // prompt is built from. A harness that cannot be read stops the session from opening: a run
    // under a harness nobody mounted is not the run that was asked for.
    let mounted = mount_harness(options, &mut resources, tools, registrations)?;
    let paths =
        ResourcePaths::new(options.paths.clone(), cwd, project_enabled).with_extra(mounted.as_ref().into_iter().flat_map(|mount: &Mount| mount.skills_dirs()));
    resources.mounted = mounted;
    if options.skills_enabled {
        let (skills, diagnostics) = load_skills(&paths);
        resources.skills = skills;
        resources.diagnostics.extend(diagnostics);
    } else if let Some(mount) = &resources.mounted {
        let carried = mount.harness.of_kind(crate::harness::ComponentKind::Skill).len();
        if carried > 0 {
            resources.diagnostics.push(ResourceDiagnostic::new(
                "harness",
                Severity::Warning,
                format!("the mounted harness carries {carried} skill(s) and skills are turned off for this run, so none of them load"),
            ));
        }
    }
    let mut reserved = reserved_command_names();
    reserved.extend(registrations.commands.iter().flat_map(|command| command.names()));
    let (templates, diagnostics) = load_prompt_templates(&paths, &reserved);
    resources.prompt_templates = templates;
    resources.diagnostics.extend(diagnostics);
    if options.context_files_enabled {
        let (context_files, diagnostics) = discover_context_files(&paths);
        resources.context_files = context_files;
        resources.diagnostics.extend(diagnostics);
    }

    // SYSTEM.md replaces the prompt: the project's wins over the user's. APPEND_SYSTEM.md
    // adds to it: the user's first, then the project's.
    let user_dir = options.paths.home.clone();
    let project_dir = project_enabled.then(|| options.paths.project_tau_dir(cwd));
    let replacement_files = project_dir.iter().chain(std::iter::once(&user_dir)).map(|directory| directory.join("SYSTEM.md"));
    let from_harness = resources.mounted.as_ref().and_then(|mount| mount.system_prompt.clone());
    match &options.system_prompt {
        Some(prompt) => {
            resources.custom_prompt = Some((prompt.clone(), "--system-prompt".to_owned()));
            for path in replacement_files.filter(|path| path.is_file()) {
                let note = ResourceDiagnostic::new("system-prompt", Severity::Info, "ignored because a system prompt was given explicitly");
                resources.diagnostics.push(note.at(path));
            }
            if let Some((_, source)) = &from_harness {
                resources
                    .diagnostics
                    .push(ResourceDiagnostic::new("harness", Severity::Info, "system-prompt.md is ignored because --system-prompt was given").at(source));
            }
        }
        None => {
            // A mounted harness owns the prompt: what its `system-prompt.md` says is the run's
            // role and procedure, in front of `SYSTEM.md`. A harness with no prompt file leaves
            // Tau's own arrangement alone, which is what mounting a partial harness means.
            match from_harness {
                Some(prompt) => {
                    resources.custom_prompt = Some(prompt);
                    for path in replacement_files.filter(|path| path.is_file()) {
                        let note = ResourceDiagnostic::new("system-prompt", Severity::Info, "ignored because a mounted harness replaces the prompt").at(path);
                        resources.diagnostics.push(note);
                    }
                }
                None => {
                    for path in replacement_files {
                        if let Some(text) = read_prompt_file(&path, &mut resources.diagnostics) {
                            resources.custom_prompt = Some((text, path.display().to_string()));
                            break;
                        }
                    }
                }
            }
        }
    }
    // The harness's standing text goes in front of what a person appends: guardrails are the
    // harness speaking, and `APPEND_SYSTEM.md` is the person adding to it.
    if let Some(mount) = &resources.mounted {
        for section in &mount.sections {
            resources.append_sections.push(section.clone());
        }
    }
    for directory in std::iter::once(&user_dir).chain(project_dir.iter()) {
        let path = directory.join("APPEND_SYSTEM.md");
        if let Some(body) = read_prompt_file(&path, &mut resources.diagnostics) {
            resources.append_sections.push(PromptSection { title: None, body, source: path.display().to_string() });
        }
    }
    if let Some(body) = options.append_system_prompt.as_deref().map(str::trim).filter(|body| !body.is_empty()) {
        resources.append_sections.push(PromptSection { title: None, body: body.to_owned(), source: "--append-system-prompt".to_owned() });
    }
    Ok(resources)
}

/// Read the harness the session was told to mount, and say what it contributes.
///
/// Nothing here is optional in the sense of being skipped quietly: `--harness` names a directory,
/// and if it is not one, opening the session fails. What is merely *wrong* with a harness that
/// exists is reported as diagnostics and the run goes ahead, so a person can see the complaint in
/// `/resources` rather than being told to fix the file before working.
fn mount_harness(
    options: &SessionOptions,
    resources: &mut SessionResources,
    tools: &[AgentTool],
    registrations: &Registrations,
) -> Result<Option<Mount>, ResourceError> {
    let Some(root) = options.harness.as_ref() else { return Ok(None) };
    let mut mount = match Mount::load(root) {
        Ok(mount) => mount,
        Err(error) => {
            // The directory may exist and still not be readable; say which, in the error, because
            // this one is the end of the run rather than a line in `/resources`.
            resources.diagnostics.push(ResourceDiagnostic::new("harness", Severity::Error, error.to_string()).at(root.clone()));
            return Err(ResourceError(format!("the harness at {} cannot be mounted: {error}", root.display())));
        }
    };
    // The extensions that survived being turned off, by the names they gave themselves: a name in
    // a plugin declaration that is not among them is not in this run.
    let names: Vec<&str> = registrations.extensions.iter().map(String::as_str).collect();
    mount.check(Availability { tools, extensions: &names });
    resources.diagnostics.extend(mount.diagnostics.iter().cloned());
    Ok(Some(mount))
}

/// The session's tools: the built-in ones (or the host's replacement), then extension tools,
/// which replace a tool of the same name; all of it cut down to the allowed names. An allowed
/// name that is no tool is an error: a run with fewer tools than were asked for, and not a
/// word about it, is what a misspelt name would otherwise give.
pub(crate) fn compose_tools(
    options: &SessionOptions,
    tool_env: &ToolEnv,
    registrations: &Registrations,
) -> Result<(Vec<AgentTool>, BTreeMap<String, String>), String> {
    let mut tools = options.tools.clone().unwrap_or_else(|| coding_tools(tool_env));
    let mut sources = BTreeMap::new();
    for sourced in &registrations.tools {
        match tools.iter_mut().find(|tool| tool.name == sourced.tool.name) {
            Some(existing) => *existing = sourced.tool.clone(),
            None => tools.push(sourced.tool.clone()),
        }
        sources.insert(sourced.tool.name.clone(), sourced.source.clone());
    }
    if let Some(allowed) = &options.allowed_tools {
        let unknown: Vec<&str> = allowed.iter().map(String::as_str).filter(|name| !tools.iter().any(|tool| tool.name == *name)).collect();
        if !unknown.is_empty() {
            let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
            return Err(format!("There is no tool named {}. The tools are: {}.", unknown.join(", "), names.join(", ")));
        }
        tools.retain(|tool| allowed.contains(&tool.name));
        sources.retain(|name, _| allowed.contains(name));
    }
    Ok((tools, sources))
}

pub(crate) fn build_prompt(
    options: &SessionOptions,
    cwd: &Path,
    tools: &[AgentTool],
    resources: &SessionResources,
    registrations: &Registrations,
) -> SystemPrompt {
    build_system_prompt(&SystemPromptOptions {
        cwd,
        tools,
        skills: &resources.skills,
        context_files: &resources.context_files,
        custom_prompt: resources.custom_prompt.as_ref().map(|(text, source)| (text.as_str(), source.as_str())),
        append_sections: &resources.append_sections,
        extension_sections: &registrations.sections,
        extra_guidelines: &registrations.guidelines,
        docs: options.docs.as_ref(),
        current_date: &today(),
    })
}

/// How one kind of resource changed in a reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReloadCount {
    pub before: usize,
    pub after: usize,
    pub changed: bool,
}

impl ReloadCount {
    fn describe(&self) -> String {
        let status = if self.changed { "changed" } else { "unchanged" };
        match self.after as i64 - self.before as i64 {
            0 => format!("{} total ({status})", self.after),
            delta => format!("{} total ({status}, {delta:+})", self.after),
        }
    }
}

/// What `/reload` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadSummary {
    pub skills: ReloadCount,
    pub prompt_templates: ReloadCount,
    pub context_files: ReloadCount,
    pub tools: ReloadCount,
    pub diagnostics: ReloadCount,
    pub system_prompt_changed: bool,
}

impl ReloadSummary {
    pub fn format(&self) -> String {
        [
            "Reloaded skills, prompt templates, project instructions and extensions.".to_owned(),
            format!("- Skills: {}", self.skills.describe()),
            format!("- Prompt templates: {}", self.prompt_templates.describe()),
            format!("- Instruction files: {}", self.context_files.describe()),
            format!("- Tools: {}", self.tools.describe()),
            format!("- Diagnostics: {}", self.diagnostics.describe()),
            format!("- System prompt for the next turn: {}", if self.system_prompt_changed { "rebuilt" } else { "unchanged" }),
            "config.toml is read when Tau starts; restart to apply changes to it.".to_owned(),
        ]
        .join("\n")
    }
}

fn count<T: PartialEq>(before: &[T], after: &[T]) -> ReloadCount {
    ReloadCount { before: before.len(), after: after.len(), changed: before != after }
}

impl CodingSession {
    /// The project instruction files in use.
    pub fn context_files(&self) -> Vec<ContextFile> {
        self.core().resources.context_files.clone()
    }

    /// The harness mounted for this session, if one was: `--harness`, or the host's
    /// `SessionOptions::harness`. The whole directory is returned, not only what mounted cleanly,
    /// so an extension can read the components Tau itself does not read.
    pub fn mounted_harness(&self) -> Option<crate::harness::Harness> {
        self.core().resources.mounted.as_ref().map(|mount| mount.harness.clone())
    }

    /// `/harness`: the mounted harness, or one named in the argument, as a person reads it.
    ///
    /// The same three questions the CLI answers — what is in here, what does it cost, what is wrong
    /// with it — answered without leaving the session, because these are the questions you ask *while*
    /// the agent is working and not afterwards.
    pub fn harness_text(&self, args: &str) -> Result<String, SessionError> {
        use super::commands::harness_report;
        use crate::harness::{Harness, shown};

        let mounted = self.harness_mount();
        let (command, argument) = match args.split_once(' ') {
            Some((word, rest)) => (word.trim(), rest.trim()),
            None => (args.trim(), ""),
        };
        if command == "diff" {
            let other = Harness::open(Path::new(argument)).map_err(|error| SessionError::Invalid(error.to_string()))?;
            let base = mounted
                .as_ref()
                .map(|mount| mount.harness.clone())
                .ok_or_else(|| SessionError::Invalid("there is no harness mounted to compare against; start with `tau --harness DIR`".to_owned()))?;
            let diff = base.diff(&other);
            return Ok(format!("{}\n\nvs {}\n{}", shown(base.root()), shown(other.root()), diff.format()));
        }
        let harness = match (command, argument) {
            ("", "") => mounted
                .map(|mount| mount.harness)
                .ok_or_else(|| SessionError::Invalid("no harness is mounted for this session; name one: `/harness path/to/harness`".to_owned()))?,
            (path, _) => {
                let directory = if argument.is_empty() { path } else { args.trim() };
                Harness::open(Path::new(directory)).map_err(|error| SessionError::Invalid(format!("{error}; `/harness DIR` takes one directory")))?
            }
        };
        Ok(harness_report(&harness))
    }

    /// What the mounted harness contributed to the prompt, and what it asked for that this run
    /// does not have. Empty when no harness is mounted.
    pub fn harness_mount(&self) -> Option<crate::harness::Mount> {
        self.core().resources.mounted.clone()
    }

    /// Read skills, prompt templates and instruction files again, register extensions again,
    /// and rebuild the tools and the system prompt.
    ///
    /// Trust is decided again, the way it is when a session opens, except that nobody is
    /// asked: what was decided for this run, else the saved decision, else the default. A
    /// trust file that cannot be read means the project's files are not loaded.
    pub async fn reload(&self) -> Result<ReloadSummary, SessionError> {
        self.require_idle("reloading")?;
        let options = &self.shared.options;
        let cwd = &self.shared.cwd;
        let run_trust = self.core().run_trust;
        // Recomputed rather than stored: an extension's policy is part of what it is, and the
        // extensions of a session do not change. `prompt: None` is deliberate for a reload --
        // `/reload` is not a moment to interrupt a person with a question -- so a policy is the
        // only thing that can tighten this decision, and it can only make it safer.
        let policies = crate::extensions::trust_policies(&options.extensions);
        let trust_options =
            TrustOptions { override_decision: run_trust, default: options.config.default_project_trust, prompt: None, policies: Some(&policies) };
        let trust = resolve_trust(&options.paths, &self.shared.trust_store, cwd, trust_options).await;

        let registrations = register_extensions(&self.shared.extensions, cwd, &options.paths);
        self.bind_registrations(&registrations);
        let mut catalog = options.catalog.clone().with_user_tables(registrations.providers.clone()).map_err(|error| SessionError::Setup(error.0))?;
        let (tools, tool_sources) = compose_tools(options, &self.shared.tool_env, &registrations).map_err(SessionError::Setup)?;
        let resources = load_resources(options, cwd, trust.1.trusted, &registrations, &tools)?;
        let system = build_prompt(options, cwd, &tools, &resources, &registrations);

        let mut diagnostics = options.diagnostics.clone();
        diagnostics.extend(trust.1.diagnostics.iter().map(|message| ResourceDiagnostic::new("project-trust", Severity::Warning, message.clone())));
        if !trust.0.is_empty() {
            let severity = if trust.1.trusted { Severity::Info } else { Severity::Warning };
            diagnostics.push(ResourceDiagnostic::new("project-trust", severity, format_trust_diagnostic(&trust.0, &trust.1)));
        }
        diagnostics.extend(registrations.problems.iter().map(|problem| ResourceDiagnostic::new("extension", Severity::Warning, problem.clone())));

        self.shared.harness.update_config(|config| {
            config.system = system.text.clone();
            config.tools = tools.clone();
        });
        let summary = {
            let mut core = self.core();
            let names = |tools: &[AgentTool]| tools.iter().map(|tool| tool.name.clone()).collect::<Vec<_>>();
            let before_diagnostics = core.diagnostics.len() + core.resources.diagnostics.len();
            let after_diagnostics = diagnostics.len() + resources.diagnostics.len();
            let summary = ReloadSummary {
                skills: count(&core.resources.skills, &resources.skills),
                prompt_templates: count(&core.resources.prompt_templates, &resources.prompt_templates),
                context_files: count(&core.resources.context_files, &resources.context_files),
                tools: count(&names(&core.tools), &names(&tools)),
                diagnostics: ReloadCount { before: before_diagnostics, after: after_diagnostics, changed: before_diagnostics != after_diagnostics },
                system_prompt_changed: core.system.text != system.text,
            };
            if let Some(cache) = &core.public_models {
                crate::catalog_refresh::apply(&mut catalog, cache);
            }
            super::model_inventory::retain_local(&core.catalog, &mut catalog);
            core.catalog = catalog;
            core.registrations = registrations;
            core.tools = tools;
            core.tool_sources = tool_sources;
            core.resources = resources;
            core.system = system;
            core.trust = trust;
            core.diagnostics = diagnostics;
            core.usage_cache = None;
            summary
        };
        self.emit(SessionEvent::SessionStart { reason: SessionStartReason::Reload, session_id: Some(self.session_id()) }).await;
        Ok(summary)
    }
}
