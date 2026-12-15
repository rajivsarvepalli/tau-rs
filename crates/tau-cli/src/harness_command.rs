//! `tau harness`: look at a harness directory, check it, compare two of them, start one.
//!
//! A harness is files, so this reads them the way `tau sessions` reads session files: no model, no
//! session, no network. Everything answerable here is answerable from the directory, and the
//! answers are the ones worth having before pointing `--harness` at it.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tau_coding::Extension;
use tau_coding::harness::{ExecutionRecord, Harness, RunConfig, Task, Workspace, execute, is_harness_like};
use tau_coding::paths::TauPaths;
use tau_coding::resources::{ResourceDiagnostic, Severity};
use tau_coding::session::SessionOptions;

use crate::output::{say, say_aside};
use crate::subcommands::print_table;

/// What `tau harness` does, in the order the words are accepted.
const ACTIONS: [&str; 5] = ["components", "validate", "diff", "run", "init"];

/// Every flag `run` takes, so the positional shuffling below does not have to name them again.
#[derive(Debug, Default)]
pub(crate) struct Options {
    pub out: Option<PathBuf>,
    pub label: Option<String>,
    pub model: Option<String>,
    pub max_turns: Option<u32>,
    pub timeout: Option<u64>,
}

pub(crate) async fn run(
    paths: &TauPaths,
    extensions: &[Arc<dyn Extension>],
    action: Option<&str>,
    directory: Option<PathBuf>,
    other: Option<PathBuf>,
    options: Options,
    json: bool,
) -> Result<ExitCode, String> {
    // Three optional positionals, read left to right, so `tau harness A B` lands as action=A.
    // A first word that is a directory is read as the directory it names, and a second one says
    // what the comparison is: standing in front of two harnesses, nobody types `diff`.
    let (action, directory, other) = match action {
        Some(word) if !ACTIONS.contains(&word) => {
            let path = Path::new(word);
            if !path.is_dir() {
                return Err(match tau_coding::closest(word, &ACTIONS, 1).first() {
                    Some(suggestion) => format!("`tau harness {word}` is not a thing `tau harness` does. Did you mean `tau harness {suggestion}`?"),
                    None => format!("`tau harness {word}` is not a thing `tau harness` does. It does: {}.", ACTIONS.join(", ")),
                });
            }
            match (directory, other) {
                (Some(second), None) => ("diff", Some(path.to_path_buf()), Some(second)),
                (None, None) => ("components", Some(path.to_path_buf()), None),
                _ => return Err(format!("`tau harness {word}` takes one directory, or two to compare.")),
            }
        }
        Some(word) => (word, directory, other),
        // Positionals fill left to right, so there is nothing to read but the default directory.
        None => ("components", directory, other),
    };
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let root = directory.unwrap_or_else(|| default_root(&cwd));
    match action {
        "init" => init(root, json),
        "run" => task_run(paths, extensions, &root, other, options, json).await,
        _ => {
            let harness = Harness::open(&root).map_err(|error| format!("{error}; `tau harness init` writes a skeleton"))?;
            match action {
                "validate" => validate(&harness, json),
                "diff" => {
                    let Some(other) = other else { return Err("tau harness diff needs two directories: `tau harness diff A B`".to_owned()) };
                    diff(&harness, &Harness::open(other).map_err(|error| error.to_string())?, json)
                }
                _ => components(&harness, json),
            }
        }
    }
}

/// Run one task under one harness and keep what happened.
///
/// This is the unit the improvement pipeline is built on, exposed on its own: a person can run a
/// task under the harness they have, look at the record, and change the harness because of it. The
/// record says which model and which budget the run went out under, because a comparison of two
/// runs that differed in anything besides their harness measures nothing.
async fn task_run(
    paths: &TauPaths,
    extensions: &[Arc<dyn Extension>],
    task_dir: &Path,
    harness_dir: Option<PathBuf>,
    options: Options,
    json: bool,
) -> Result<ExitCode, String> {
    let task = Task::open(task_dir).map_err(|error| format!("{error}; a task directory holds `task.md`, and optionally `source/`"))?;
    // A task often keeps its own harness beside its own material; that is the one meant when the
    // second directory is left out.
    let harness = match harness_dir {
        Some(directory) => directory,
        None => {
            let alongside = task_dir.join("harness");
            if alongside.is_dir() { alongside } else { default_root(&std::env::current_dir().map_err(|error| error.to_string())?) }
        }
    };
    let opened = Harness::open(&harness).map_err(|error| format!("{error}; `tau harness init` writes a skeleton"))?;
    let out = options.out.clone().unwrap_or_else(|| task_dir.join("runs"));
    let label = options.label.clone().unwrap_or_else(|| opened.label());
    if !opened.components().is_empty() {
        for note in opened.validate().iter().filter(|note| note.severity == Severity::Error) {
            say_aside!("warning: {}", note.message);
        }
    }
    let workspace = Workspace::create(&task, &out, &label).map_err(|error| error.to_string())?;
    let base = base_options(paths, extensions, options.model.as_deref())?;
    let config = RunConfig {
        label: label.clone(),
        timeout: options.timeout.map(Duration::from_secs),
        max_turns: options.max_turns,
        context_files_enabled: false,
        skills_enabled: true,
    };
    let record = execute(&task, &harness, &workspace, &base, &config).await?;
    report(&record, json);
    // A run that did not finish is a result worth a status: `&&` in a script means "this harness
    // ran the task and stopped on its own", which is not the same claim as "the command ran".
    Ok(if record.outcome.finished() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// The options a probe runs with: the person's own configuration, model and extensions, with the
/// scripted provider applied when one is asked for. `execute` points these at the workspace and
/// mounts the harness; nothing else about a run is decided here.
fn base_options(paths: &TauPaths, extensions: &[Arc<dyn Extension>], model: Option<&str>) -> Result<SessionOptions, String> {
    let mut options = SessionOptions::load(paths.clone(), std::env::current_dir().map_err(|error| error.to_string())?).map_err(|error| error.to_string())?;
    options.extensions = extensions.to_vec();
    if let Some(model) = model {
        options.model = Some(model.to_owned());
    }
    crate::apply_scripted_provider(&mut options)?;
    Ok(options)
}

fn report(record: &ExecutionRecord, json: bool) {
    if json {
        say!("{}", serde_json::to_string(record).unwrap_or_else(|_| "{}".to_owned()));
        return;
    }
    for line in record.format().lines() {
        say!("{line}");
    }
    say!("  record   {}", record.workspace);
    say!("  transcript {}", record.transcript);
}

/// Which directory a command with none named works on: `./harness` when this project keeps one,
/// and the current directory when that is itself the harness, because standing in the folder to
/// look at it is as ordinary as standing in the project that has it.
///
/// The order matters. A project with its own top-level `scripts/` directory is harness-shaped to
/// [`is_harness_like`], and a harness the person named by keeping it in `harness/` loses to that
/// shape the other way round: the directory that is actually called `harness` is the one intended.
fn default_root(cwd: &Path) -> PathBuf {
    let nested = cwd.join("harness");
    if nested.is_dir() {
        return nested;
    }
    if is_harness_like(cwd) {
        return cwd.to_path_buf();
    }
    nested
}

fn components(harness: &Harness, json: bool) -> Result<ExitCode, String> {
    let cost = harness.cost();
    if json {
        let components: Vec<_> = harness
            .components()
            .iter()
            .map(|component| {
                json!({
                    "kind": component.kind.as_str(),
                    "name": component.name,
                    "path": component.path,
                    "activation": component.activation.as_str(),
                    "bytes": component.bytes,
                    "description": component.description,
                })
            })
            .collect();
        say!(
            "{}",
            json!({"root": harness.root(), "label": harness.label(), "always_on_bytes": cost.always_on_bytes, "always_on_files": cost.always_on_files, "on_demand": cost.on_demand, "own_context": cost.own_context, "in_loop": cost.in_loop, "components": components, "problems": notes_as_json(harness.problems())})
        );
        return Ok(ExitCode::SUCCESS);
    }
    say!("{}  ({})", shown(harness.root()), harness.label());
    if harness.components().is_empty() {
        say!("  no components: nothing here mounts, so a run pointed at this directory changes nothing.");
    } else {
        let rows: Vec<Vec<String>> = harness
            .components()
            .iter()
            .map(|component| {
                vec![
                    component.kind.as_str().to_owned(),
                    component.name.clone().unwrap_or_else(|| component.path.clone()),
                    component.activation.as_str().to_owned(),
                    format!("{}", component.bytes),
                    component.description.clone().unwrap_or_default(),
                ]
            })
            .collect();
        print_table(&with_header(&rows, &["component", "name", "in context", "bytes", "description"]));
        say!("  {}", cost.format());
    }
    problems(harness.problems());
    Ok(ExitCode::SUCCESS)
}

fn validate(harness: &Harness, json: bool) -> Result<ExitCode, String> {
    // The rules are the harness's own, so that `validate` and a session that mounts the same
    // directory say the same thing about it.
    let notes = harness.validate();
    let errors = notes.iter().filter(|note| note.severity == Severity::Error).count();
    if json {
        say!("{}", json!({"root": harness.root(), "ok": errors == 0, "errors": errors, "notes": notes_as_json(&notes)}));
    } else if notes.is_empty() {
        say!(
            "{} is a harness: {} component(s), {} of them always on, and nothing Tau can find wrong with it.",
            shown(harness.root()),
            harness.components().len(),
            harness.cost().always_on_files
        );
    } else {
        for note in &notes {
            say!("  {}", note.format());
        }
        say!("{} error(s), {} warning(s).", errors, notes.iter().filter(|note| note.severity == Severity::Warning).count());
    }
    // An error is a component that cannot work: a script that is not there, a skill nothing will
    // open. That is worth a status a script can branch on, and a warning is not.
    Ok(if errors == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn diff(base: &Harness, other: &Harness, json: bool) -> Result<ExitCode, String> {
    let changes = base.diff(other);
    if json {
        let rows: Vec<_> = changes
            .changes
            .iter()
            .map(|change| {
                json!({
                    "change": change.kind.as_str(),
                    "path": change.path,
                    "component": change.component.map(|kind| kind.as_str().to_owned()),
                    "before": change.before,
                    "after": change.after,
                    "always_on_delta": change.always_on_delta,
                })
            })
            .collect();
        say!(
            "{}",
            json!({"base": base.root(), "other": other.root(), "always_on_delta": changes.always_on_delta, "touched": changes.touched().iter().map(|kind| kind.as_str()).collect::<Vec<_>>(), "changes": rows})
        );
        return Ok(ExitCode::SUCCESS);
    }
    say!("{} -> {}", base.label(), other.label());
    for line in changes.format().lines() {
        say!("  {line}");
    }
    Ok(ExitCode::SUCCESS)
}

fn init(root: PathBuf, json: bool) -> Result<ExitCode, String> {
    let harness = Harness::init(&root).map_err(|error| error.to_string())?;
    if json {
        say!("{}", json!({"created": harness.root(), "components": harness.components().len()}));
    } else {
        say!("Wrote a skeleton harness to {}.", shown(harness.root()));
        say!("  Four always-on files, and four empty component directories.");
        say!("  Point a run at it: tau --harness {} \"…\"", shown(&root));
        say!(
            "  Then fill it in from what a run actually did wrong. Every word of the first four files is in context on every request, so add the shortest thing that changes behaviour."
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn with_header(rows: &[Vec<String>], header: &[&str]) -> Vec<Vec<String>> {
    let mut all: Vec<Vec<String>> = vec![header.iter().map(|cell| cell.to_string()).collect()];
    all.extend(rows.iter().cloned());
    all
}

fn notes_as_json(notes: &[ResourceDiagnostic]) -> Vec<serde_json::Value> {
    notes.iter().map(|note| json!({"severity": note.severity.as_str(), "message": note.message, "path": note.path})).collect()
}

fn problems(notes: &[ResourceDiagnostic]) {
    for note in notes {
        say!("  {}", note.format());
    }
}

/// Paths are shown with `/` on every platform, as they are everywhere else in Tau's output.
fn shown(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}
