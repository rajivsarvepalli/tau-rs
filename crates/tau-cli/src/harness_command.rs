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
const ACTIONS: [&str; 8] = ["components", "validate", "diff", "run", "improve", "adopt", "library", "init"];

/// Every flag `run` takes, so the positional shuffling below does not have to name them again.
#[derive(Debug, Default)]
pub(crate) struct Options {
    pub out: Option<PathBuf>,
    pub label: Option<String>,
    pub model: Option<String>,
    pub max_turns: Option<u32>,
    pub timeout: Option<u64>,
    pub editor_model: Option<String>,
    pub editor_turns: Option<u32>,
    pub editor_timeout: Option<u64>,
    pub rounds: Option<usize>,
    pub parallel: Option<usize>,
    pub keep_going: bool,
    pub library: Option<PathBuf>,
    pub library_entries: Option<usize>,
    pub learn: bool,
    pub no_adopt: bool,
    pub select: bool,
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
        "run" => task_run(paths, extensions, &root, other, &options, json).await,
        "improve" => improve(paths, extensions, &root, other, &options, json).await,
        "adopt" => adopt(&root, &options, json),
        "library" => library(paths, &root, other.as_deref(), json),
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
    options: &Options,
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

/// Move a step's, or a whole series' best, successor harness over the live one.
///
/// This is the only place the improvement machinery writes to a harness it was not given as its
/// working copy, so it validates first and leaves the replaced harness beside the live one.
fn adopt(run_dir: &Path, options: &Options, json: bool) -> Result<ExitCode, String> {
    use tau_coding::harness::{SeriesRecord, StepRecord};

    if run_dir.join("series.json").is_file() && !run_dir.join("step.json").is_file() {
        // A series directory holds the rounds; what is worth adopting is the last one carried
        // forward, and what it replaces is what the first round started from.
        let series = SeriesRecord::read(run_dir).map_err(|error| error.to_string())?;
        let replaced = series.rounds.first().map(|round| PathBuf::from(&round.base_harness)).unwrap_or_else(|| PathBuf::from(&series.started_from));
        return replace(&PathBuf::from(&series.best_harness), &replaced, &format!("round-{}", series.best_round.unwrap_or(0)), options, json);
    }
    let record_path = run_dir.join("step.json");
    let text = std::fs::read_to_string(&record_path).map_err(|_| format!("{} holds no step: `tau harness improve` writes one there", shown(run_dir)))?;
    let record: StepRecord = serde_json::from_str(&text).map_err(|error| format!("{}: {error}", shown(&record_path)))?;
    replace(&record.successor_harness(), &PathBuf::from(&record.base_harness), &record.run_dir, options, json)
}

/// Put `successor` where `base` is, keeping `base` under a name that says which step replaced it.
/// With `--out`, the successor is written there instead and nothing is moved aside.
fn replace(successor: &Path, base: &Path, label: &str, options: &Options, json: bool) -> Result<ExitCode, String> {
    let opened = Harness::open(successor).map_err(|error| error.to_string())?;
    let problems: Vec<String> = opened.validate().into_iter().filter(|note| note.severity == Severity::Error).map(|note| note.format()).collect();
    if !problems.is_empty() {
        return Err(format!("the successor at {} does not validate, so it is not being adopted:\n{}", shown(successor), problems.join("\n")));
    }
    let (target, kept) = match &options.out {
        Some(into) => {
            if into.is_dir() {
                std::fs::remove_dir_all(into).map_err(|error| format!("cannot clear {}: {error}", shown(into)))?;
            }
            opened.copy_to(into).map_err(|error| error.to_string())?;
            (into.clone(), None)
        }
        None => {
            if base == successor {
                return Err("the step recorded the successor as its own base, which cannot be replaced by itself".to_owned());
            }
            if !base.exists() {
                return Err(format!("there is no harness at {} to replace", shown(base)));
            }
            let step_name = Path::new(label).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| "step".to_owned());
            let aside = base.with_extension(format!("before-{step_name}"));
            std::fs::rename(base, &aside).map_err(|error| format!("cannot move {} aside: {error}", shown(base)))?;
            if let Err(error) = opened.copy_to(base) {
                let _ = std::fs::rename(&aside, base);
                return Err(error.to_string());
            }
            (base.to_path_buf(), Some(aside))
        }
    };
    let message = match &kept {
        Some(aside) => format!("{} is now {}; the harness it replaced is at {}", shown(successor), shown(&target), shown(aside)),
        None => format!("{} is now {}", shown(successor), shown(&target)),
    };
    if json {
        say!("{}", serde_json::json!({ "adopted": target, "replaced": base, "kept": kept.map(|path| shown(&path)) }));
    } else {
        println!("{message}");
    }
    Ok(ExitCode::SUCCESS)
}

/// Read and edit an improvement library: `library [DIR]` lists what is there,
/// `library DIR SLUG` prints one entry, and `library DIR --retire SLUG --reason TEXT` moves it aside.
/// Without a directory, the one `tau harness improve --library` would use.
fn library(paths: &TauPaths, root: &Path, slug: Option<&Path>, json: bool) -> Result<ExitCode, String> {
    use tau_coding::harness::Library;

    let dir = if root.components().count() == 1 && root.display().to_string() == "." { Library::default_for(paths) } else { root.to_path_buf() };
    let library = Library::open(&dir);
    let (found, broken) = library.list();
    match slug {
        Some(name) => {
            let name = name.to_string_lossy().into_owned();
            let entry = library.get(&name).ok_or_else(|| format!("there is no entry `{name}` in {}", shown(&dir)))?;
            if json {
                let mut value = serde_json::json!({
                    "slug": entry.slug,
                    "kind": entry.kind.as_str(),
                    "component": entry.component,
                    "when": entry.when,
                    "applied": entry.applied,
                    "delivered": entry.delivered,
                    "holds": entry.holds(),
                    "body": entry.body,
                    "evidence": entry.evidence,
                    "harness": library.ships_a_tree(&name),
                });
                if library.ships_a_tree(&name) {
                    let tree = library.tree_dir(&name);
                    let files: Vec<String> = tau_coding::harness::Harness::open(tree.clone())
                        .map(|harness| harness.components().iter().map(|component| component.path.clone()).collect())
                        .unwrap_or_default();
                    value["harnessFiles"] = serde_json::json!(files);
                    value["harnessPath"] = serde_json::json!(tree.display().to_string());
                }
                say!("{}", serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned()));
            } else {
                print!("{}", entry.render());
                // An adoption is mostly its tree, and a reader of the entry has to be told the files are
                // there and what to call to open one.
                if library.ships_a_tree(&name) {
                    let tree = library.tree_dir(&name);
                    match tau_coding::harness::Harness::open(tree.clone()) {
                        Ok(harness) => {
                            say!("\n`{name}` ships {} component file(s) under {}:", harness.components().len(), shown(&tree));
                            for component in harness.components() {
                                say!("  {:<34} {}", component.path, component.description.as_deref().unwrap_or("(no description)"));
                            }
                        }
                        Err(error) => say_aside!("error: this entry's harness does not open: {error}"),
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        None => {
            if json {
                let rows: Vec<serde_json::Value> = found
                    .iter()
                    .map(|entry| {
                        serde_json::json!({
                            "slug": entry.slug,
                            "kind": entry.kind.as_str(),
                            "component": entry.component,
                            "when": entry.when,
                            "applied": entry.applied,
                            "delivered": entry.delivered,
                            "harness": library.ships_a_tree(&entry.slug),
                        })
                    })
                    .collect();
                say!("{}", serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_owned()));
            } else {
                print!("{}", library.index_text());
                say_aside!("library: {}", shown(&dir));
            }
            if !broken.is_empty() {
                for problem in &broken {
                    say_aside!("error: {problem}");
                }
                return Ok(ExitCode::FAILURE);
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// A task often keeps its own harness beside its own material; that is the one meant when the
/// second directory is left out.
fn harness_for(task_dir: &Path, harness_dir: Option<PathBuf>) -> Result<PathBuf, String> {
    Ok(match harness_dir {
        Some(directory) => directory,
        None => {
            let alongside = task_dir.join("harness");
            if alongside.is_dir() { alongside } else { default_root(&std::env::current_dir().map_err(|error| error.to_string())?) }
        }
    })
}

/// One improvement step, or a series of them, against the task.
async fn improve(
    paths: &TauPaths,
    extensions: &[Arc<dyn Extension>],
    task_dir: &Path,
    harness_dir: Option<PathBuf>,
    options: &Options,
    json: bool,
) -> Result<ExitCode, String> {
    use tau_coding::harness::{EditorConfig, ImproveConfig, SeriesConfig, contrastive_step, improve_series};

    let task = Task::open(task_dir).map_err(|error| format!("{error}; a task directory holds `task.md`, and optionally `source/`"))?;
    let harness = harness_for(task_dir, harness_dir)?;
    let opened = Harness::open(&harness).map_err(|error| error.to_string())?;
    let out = options.out.clone().unwrap_or_else(|| task_dir.join("steps"));
    let base = base_options(paths, extensions, options.model.as_deref())?;
    let rounds = options.rounds.unwrap_or(1).max(1);
    let proposals = options.parallel.unwrap_or(1).max(1);
    let runs_per_round = 2 + 2 * proposals;
    let tail = if options.keep_going || rounds == 1 { "" } else { " A round that changes nothing stops the series." };
    say_aside!(
        "{rounds} round(s) of `{task}` under `{harness}`: {runs} task run(s) per round, {proposals} proposal session(s) per axis and a composer.{tail}",
        task = task.label(),
        harness = opened.label(),
        runs = runs_per_round,
        proposals = proposals
    );
    let config = ImproveConfig {
        run: RunConfig {
            label: "base".to_owned(),
            timeout: options.timeout.map(Duration::from_secs),
            max_turns: options.max_turns,
            context_files_enabled: false,
            skills_enabled: true,
        },
        editor: EditorConfig { max_turns: options.editor_turns, timeout: options.editor_timeout.map(Duration::from_secs) },
        proposals_per_dimension: proposals,
        editor_options: options.editor_model.as_ref().map(|model| SessionOptions { model: Some(model.clone()), ..base.clone() }),
        // A step consults the library only when one was named: an entry is a claim carried across
        // tasks, and reaching for it should be the operator's choice, not the default.
        library: options.library.clone(),
        library_entries: options.library_entries.unwrap_or(6),
        extract: options.learn,
        // Keeping the successor is the point of the library, so it is on whenever there is one — and a
        // series adopts once, at the end, over the harness the task actually ended with.
        adopt: options.library.is_some() && !options.no_adopt,
        // The series stamps a round number on this before each step; a lone step stays `None`,
        // which is the single-step brief rather than round 1 of 1.
        series: None,
    };

    if rounds == 1 {
        let run_dir = out
            .join(format!("step-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|since| since.as_secs()).unwrap_or_default()))
            .to_path_buf();
        let record = contrastive_step(&task, &harness, &run_dir, &base, &config).await?;
        for candidate in &record.candidates {
            let summary = candidate.execution.as_ref().map(ExecutionRecord::format).unwrap_or_else(|| format!("{} changed nothing", candidate.label));
            say_aside!("{summary}");
        }
        if json {
            say!("{}", serde_json::to_string(&record).unwrap_or_else(|_| "{}".to_owned()));
        } else {
            say!("Run: {}", record.run_dir);
            for line in record.successor_diff.iter() {
                say!("  {line}");
            }
            say!("  always-on cost: {:+} B", record.successor_always_on_delta);
            if let Some(slug) = &record.adopted_into {
                say!(
                    "  adopted harness kept in the library as `{slug}` ({}): read it with `tau harness library {} {slug}`",
                    tau_coding::harness::library::HARNESS,
                    options.library.as_ref().map(|path| path.display().to_string()).unwrap_or_default()
                );
            }
            for problem in &record.successor_problems {
                say_aside!("warning: {problem}");
            }
            if !record.decisions.is_empty() {
                say!("Decisions:");
                for decision in &record.decisions {
                    say!("  {} {} — {}", decision.action.as_str(), decision.edit, decision.evidence);
                }
            }
            if !record.other_notes.is_empty() {
                say!("  (stated some other way: {})", record.other_notes.join(" / "));
            }
            if !record.entries_written.is_empty() {
                say!("Learned: {}", record.entries_written.join(", "));
            }
            for problem in &record.entry_problems {
                say_aside!("warning: {problem}");
            }
            say!("Successor: {}", record.successor_harness().display().to_string().replace('\\', "/"));
            say!("{}", record.successor.format());
            say!("Record: {}", run_dir.join("step.md").display().to_string().replace('\\', "/"));
        }
        return Ok(match tau_coding::harness::StepOutcome::of(&record) {
            tau_coding::harness::StepOutcome::Changed | tau_coding::harness::StepOutcome::Unchanged => ExitCode::SUCCESS,
            tau_coding::harness::StepOutcome::Worse => ExitCode::FAILURE,
        });
    }

    let series_dir = out
        .join(format!("series-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|since| since.as_secs()).unwrap_or_default()))
        .to_path_buf();
    let series = SeriesConfig { rounds, improve: config, stop_when_stuck: !options.keep_going, select: options.select, select_seed: None };
    let record = improve_series(&task, &harness, &series_dir, &base, &series).await?;
    for round in &record.rounds {
        say!(
            "Round {}: {} — {} file(s), {:+} B always-on — {}",
            round.round,
            round.outcome,
            round.changed_files.len(),
            round.always_on_delta,
            round.carried_because
        );
        for problem in &round.problems {
            say_aside!("  warning: {problem}");
        }
    }
    if json {
        say!("{}", serde_json::to_string(&record).unwrap_or_else(|_| "{}".to_owned()));
    } else {
        println!("{}", record.markdown());
    }
    Ok(match record.outcome() {
        tau_coding::harness::StepOutcome::Worse => ExitCode::FAILURE,
        _ => ExitCode::SUCCESS,
    })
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
