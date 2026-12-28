//! The command line.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// How a run talks to the outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    /// Print only the final answer.
    Text,
    /// Print every session event as one JSON line.
    Json,
    /// Print the answer as it streams; tool calls go to standard error.
    Transcript,
    /// Take commands as JSON lines on standard input and write events to standard output.
    Rpc,
}

/// What one row of `tau usage` stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum UsageGroup {
    /// One row per provider and model that answered.
    Model,
    /// One row per local calendar date, oldest first.
    Day,
    /// One row per project directory.
    Project,
}

#[derive(Debug, Parser)]
#[command(
    name = "tau",
    version,
    disable_version_flag = true,
    about = "A small, readable terminal coding agent.",
    long_about = "Tau is a terminal coding agent. Run it with no arguments for the interactive interface, \
                  or with -p and a prompt to get an answer and exit.",
    args_conflicts_with_subcommands = true,
    after_help = "Examples:\n  tau                              start the interactive interface\n  tau \"fix the failing test\"        start it with a first prompt\n  tau -p \"what does this repo do\"   answer once and exit\n  git diff | tau -p \"review this\"   read more input from a pipe\n  tau -c                           continue the last session of this directory\n  tau sessions                     list sessions"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
    #[command(flatten)]
    pub run: RunArgs,
    /// Print the version.
    #[arg(short = 'v', visible_short_alias = 'V', long, action = clap::ArgAction::Version)]
    version: Option<bool>,
}

#[derive(Debug, Clone, Default, Args)]
pub struct RunArgs {
    /// The prompt. Without one, the interactive interface starts empty.
    pub prompt: Vec<String>,

    /// Answer the prompt and exit instead of opening the interactive interface.
    #[arg(short, long)]
    pub print: bool,

    /// Run without the interface, with this output format.
    #[arg(long, value_enum, value_name = "MODE")]
    pub mode: Option<Mode>,

    /// Continue the most recent session of this directory.
    #[arg(short = 'c', long = "continue")]
    pub continue_session: bool,

    /// Resume a session by id, unique id prefix, or path to its file.
    #[arg(short = 'r', long = "resume", visible_alias = "session", value_name = "SESSION")]
    pub resume: Option<String>,

    /// Do not save this session.
    #[arg(long)]
    pub no_session: bool,

    /// Start a new session. That is what happens anyway; the option is for scripts that say so.
    #[arg(long, conflicts_with_all = ["continue_session", "resume"])]
    pub new_session: bool,

    /// The id for the new session, for a script that needs to know it. It is an error if a
    /// session with this id exists.
    #[arg(long, value_name = "ID", conflicts_with_all = ["continue_session", "resume", "no_session"], value_hint = clap::ValueHint::Other)]
    pub session_id: Option<String>,

    /// Export a session and exit: the same as `tau export`. A path after it is where to write.
    #[arg(long, value_name = "SESSION", conflicts_with_all = ["continue_session", "resume", "print", "mode"])]
    pub export: Option<String>,

    /// The provider to use.
    #[arg(long, value_name = "NAME", value_hint = clap::ValueHint::Other)]
    pub provider: Option<String>,

    /// The model to use: a model id, or provider/model.
    #[arg(short, long, value_name = "MODEL", value_hint = clap::ValueHint::Other)]
    pub model: Option<String>,

    /// The thinking level for this run: off, minimal, low, medium, high, xhigh or max.
    #[arg(short, long, value_name = "LEVEL", value_hint = clap::ValueHint::Other)]
    pub thinking: Option<String>,

    /// The working directory for the session and its tools.
    #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
    pub cwd: Option<PathBuf>,

    /// Replace the system prompt with this text, or with the contents of this file.
    #[arg(long, value_name = "TEXT_OR_PATH")]
    pub system_prompt: Option<String>,

    /// Add this text, or the contents of this file, to the system prompt. Repeatable.
    #[arg(long, value_name = "TEXT_OR_PATH")]
    pub append_system_prompt: Vec<String>,

    /// Mount this harness directory for the run: its prompt, guardrails, memory, tool guidance,
    /// skills, scripts and plugin declarations. See docs/guides/harness-components.md.
    #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
    pub harness: Option<PathBuf>,

    /// Only allow these tools (comma separated), for example read,bash.
    #[arg(long, value_delimiter = ',', value_name = "NAMES", value_hint = clap::ValueHint::Other)]
    pub tools: Option<Vec<String>>,

    /// Give the agent no tools.
    #[arg(long, conflicts_with = "tools")]
    pub no_tools: bool,

    /// Do not load skills.
    #[arg(long)]
    pub no_skills: bool,

    /// Do not read AGENTS.md instruction files.
    #[arg(long)]
    pub no_context_files: bool,

    /// Run without extensions.
    #[arg(long)]
    pub no_extensions: bool,

    /// Leave one named extension out of this run, by the name `tau extensions` shows. Repeat it
    /// for more than one. The name has to match an extension of this build or Tau says so.
    #[arg(long = "without-extension", value_name = "NAME", value_hint = clap::ValueHint::Other)]
    pub without_extension: Vec<String>,

    /// Use only these extensions, by the name `tau extensions` shows; repeat for more than one. It
    /// narrows what this build has and can never add to it, and a name that matches nothing is
    /// reported rather than honoured quietly.
    #[arg(long = "only-extension", value_name = "NAME", value_hint = clap::ValueHint::Other)]
    pub only_extension: Vec<String>,

    /// Trust this project's own instructions, skills and prompts for this run.
    #[arg(short = 'a', long, conflicts_with = "no_approve")]
    pub approve: bool,

    /// Do not load this project's own instructions, skills and prompts for this run.
    #[arg(long)]
    pub no_approve: bool,

    /// Stop the agent after this many model requests in one run.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_turns: Option<u32>,

    /// Stop a run that is taking too long, after this many seconds. Print mode only: what the
    /// agent had done when the time ran out is saved, and the status is 124, the one `timeout(1)`
    /// gives a command that outlived its limit.
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout: Option<u64>,

    /// Where to write the answer instead of printing it. Print mode only. The file is created;
    /// one that already exists is left alone, so say `--force` to replace it.
    #[arg(short = 'o', long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Let `--output` replace a file that is already there.
    #[arg(long)]
    pub force: bool,

    /// Summarize older conversation once the context is above this many tokens, for this run.
    #[arg(long, value_name = "TOKENS")]
    pub auto_compact_threshold: Option<u64>,

    /// Do not summarize older conversation during this run, however full the context gets. The
    /// interface says so in `/session`, and a run that fills up stops rather than quietly losing
    /// detail; `/compact` still works when you decide what to keep.
    #[arg(long, conflicts_with = "auto_compact_threshold")]
    pub no_auto_compact: bool,

    /// Use the network for model requests only: providers are not asked about their models.
    #[arg(long)]
    pub offline: bool,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List saved sessions.
    Sessions {
        /// Every project, not just this directory.
        #[arg(long)]
        all: bool,
        /// Archived sessions of this directory.
        #[arg(long, conflicts_with = "all")]
        archived: bool,
        /// Only sessions where every word appears in one thing said: a message, a bookmark, the
        /// name. Reads the sessions, so it is slower than listing them.
        #[arg(long, value_name = "WORDS", value_hint = clap::ValueHint::Other)]
        query: Option<String>,
        /// Only sessions whose file last changed more than this many whole days ago. At least 1.
        #[arg(long, value_name = "DAYS")]
        older_than: Option<i64>,
        #[arg(long)]
        json: bool,
    },
    /// Add up what the saved sessions spent: tokens and cost by model, day or project.
    Usage {
        /// Every project, not just this directory.
        #[arg(long)]
        all: bool,
        /// The archived sessions of this directory.
        #[arg(long, conflicts_with = "all")]
        archived: bool,
        /// Only answers from the last whole days. At least 1.
        #[arg(long, value_name = "DAYS")]
        days: Option<i64>,
        /// One row per model, per local day, or per project.
        #[arg(long, value_name = "WHAT", default_value = "model")]
        by: UsageGroup,
        #[arg(long)]
        json: bool,
    },
    /// Hide a session of this directory from the lists without deleting it.
    Archive {
        /// A session id or unique id prefix.
        session: String,
    },
    /// Bring an archived session of this directory back.
    Unarchive {
        /// A session id or unique id prefix.
        session: String,
    },
    /// Delete a session's file for good. Archiving hides one; this removes it.
    Delete {
        /// A session id, unique id prefix, or path to a session file. Left out with
        /// `--older-than`, which chooses the sessions itself.
        session: Option<String>,
        /// Every session of this directory whose file last changed more than this many whole days
        /// ago. Without `--yes` these are listed and nothing is deleted.
        #[arg(long, value_name = "DAYS")]
        older_than: Option<i64>,
        /// Delete without being asked. Required when there is no terminal to ask in.
        #[arg(long)]
        yes: bool,
        /// Look among the archived sessions of this directory as well.
        #[arg(long)]
        archived: bool,
    },

    /// Name a saved session, from outside it.
    Rename {
        /// A session id, unique id prefix, or path to a session file.
        session: String,
        /// The new name. More than one word is taken as the name, so it needs no quotes.
        #[arg(required = true, num_args = 1.., value_name = "NAME", value_hint = clap::ValueHint::Other)]
        name: Vec<String>,
    },
    /// Export a session to HTML, Markdown or JSONL.
    Export {
        /// A session id, unique id prefix, or path to a session file.
        session: String,
        /// Where to write the export. Defaults to a file in the current directory.
        #[arg(value_hint = clap::ValueHint::FilePath)]
        destination: Option<PathBuf>,
        /// html, md or jsonl. Guessed from the output path when not given.
        #[arg(long, value_name = "FORMAT", value_hint = clap::ValueHint::Other)]
        format: Option<String>,
        /// Where to write the export: the same as the second argument.
        #[arg(short, long, value_name = "PATH", conflicts_with = "destination", value_hint = clap::ValueHint::FilePath)]
        output: Option<PathBuf>,
        /// Embed the complete JSONL in HTML. Off by default, unlike upstream's HTML export.
        #[arg(long)]
        include_jsonl: bool,
    },
    /// List models.
    Models {
        /// Only this provider.
        #[arg(long, value_name = "NAME", value_hint = clap::ValueHint::Other)]
        provider: Option<String>,
        /// Include providers that have no credentials.
        #[arg(long)]
        all: bool,
        /// Ask an OpenAI-compatible server what its models can do, and print what to write down.
        #[arg(long, requires = "provider")]
        probe: bool,
        #[arg(long)]
        json: bool,
    },
    /// Refresh model lists without changing the installed program.
    Update {
        /// Refresh the cached public model lists.
        #[arg(long)]
        models: bool,
        /// Disable the network: a refresh is refused.
        #[arg(long)]
        offline: bool,
    },
    /// Discover and manage models on an independently run llama.cpp server.
    Local {
        /// status, refresh, setup, search, load, unload, download, or cancel-download.
        #[arg(value_hint = clap::ValueHint::Other)]
        action: Option<String>,
        /// An exact model ID, Hugging Face repository reference, or search query.
        #[arg(value_hint = clap::ValueHint::Other, num_args = 1..)]
        target: Vec<String>,
        /// Confirm this exact router operation without a prompt.
        #[arg(short, long)]
        yes: bool,
        /// Read only cached information.
        #[arg(long)]
        offline: bool,
    },
    /// List providers and whether they are ready to use.
    Providers {
        #[arg(long)]
        json: bool,
    },
    /// Connect a provider with an account login or an API key, or add a local server.
    Login {
        /// The provider. Without it, Tau lists the choices.
        #[arg(value_hint = clap::ValueHint::Other)]
        provider: Option<String>,
        /// Save an API key even when the provider also has an account login.
        #[arg(long)]
        api_key: bool,
        /// Add a new OpenAI-compatible provider served at this URL (with a name as the argument).
        #[arg(long, value_name = "URL", requires = "provider", value_hint = clap::ValueHint::Url)]
        url: Option<String>,
        /// A model to list under a newly added provider. Repeat for more than one.
        #[arg(long = "model", value_name = "ID", value_hint = clap::ValueHint::Other)]
        models: Vec<String>,
        /// Thinking levels a newly added server accepts (blank or omitted for none).
        #[arg(long, value_name = "LEVELS", requires = "url", value_hint = clap::ValueHint::Other)]
        thinking: Option<String>,
        /// How a newly added server takes the level (openai, qwen, deepseek, ...); implies --thinking.
        #[arg(long, value_name = "FORMAT", requires = "thinking", value_hint = clap::ValueHint::Other)]
        thinking_format: Option<String>,
    },
    /// Remove the saved credentials of a provider.
    Logout {
        #[arg(value_hint = clap::ValueHint::Other)]
        provider: String,
    },
    /// Show or change whether a project's own files are loaded.
    Trust {
        /// yes, no or forget. Without it, the current decision is shown.
        decision: Option<String>,
        /// The project directory. Defaults to the current directory.
        #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
        cwd: Option<PathBuf>,
    },
    /// Check the installation: paths, configuration, credentials.
    Doctor,
    /// Build a tau that includes an extension crate. Without a source, rebuild.
    Install {
        /// A directory with an extension crate, or a Git repository: its address,
        /// git:host/owner/repo or github.com/owner/repo, with @tag, @branch or @commit to pin it.
        source: Option<String>,
        /// Replace an extension that is already installed under the same name.
        #[arg(long)]
        force: bool,
    },
    /// Remove an installed extension and rebuild.
    Uninstall {
        #[arg(value_hint = clap::ValueHint::Other)]
        name: String,
    },
    /// List installed extensions.
    Extensions {
        #[arg(long)]
        json: bool,
    },
    /// Inspect, check, or compare a harness directory, or run a task under one.
    Harness {
        /// components, validate, diff, run, improve, or init. Defaults to components. A first word
        /// that is a directory is read as that directory, so `tau harness A B` compares two.
        #[arg(value_hint = clap::ValueHint::Other)]
        action: Option<String>,
        /// What the action reads: a harness directory, or for `run` and `improve` the task
        /// directory. Defaults
        /// to `harness` in the current directory, or to the current directory itself when that
        /// already holds components.
        #[arg(value_hint = clap::ValueHint::DirPath)]
        directory: Option<PathBuf>,
        /// The second directory: the harness to compare against for `diff`, the harness to run or
        /// improve for `run` and `improve`.
        #[arg(value_hint = clap::ValueHint::DirPath)]
        other: Option<PathBuf>,
        /// Where a run puts its workspaces, each holding its material, its session file and its
        /// `execution.json`. Defaults to `runs` inside the task directory.
        #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
        out: Option<PathBuf>,
        /// What to call this run, which is the name of its workspace directory. Defaults to the
        /// harness directory's name.
        #[arg(long, value_name = "NAME", value_hint = clap::ValueHint::Other)]
        label: Option<String>,
        /// The model to run with, as `provider/model`. Without it, the model your settings name.
        #[arg(long, value_name = "MODEL", value_hint = clap::ValueHint::Other)]
        model: Option<String>,
        /// Stop the run after this many model requests, the way `--max-turns` bounds a session.
        #[arg(long, value_name = "TURNS")]
        max_turns: Option<u32>,
        /// Stop the run after this many whole seconds, the way `--timeout` does in print mode.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
        /// The model the proposing and composing sessions use, as `provider/model`. Without it they
        /// use `--model`, or the model your settings name: the same model that runs the task is the
        /// one that improves the harness for it.
        #[arg(long, value_name = "MODEL", value_hint = clap::ValueHint::Other)]
        editor_model: Option<String>,
        /// Most model requests an editor session may make. Defaults to 24.
        #[arg(long, value_name = "TURNS")]
        editor_turns: Option<u32>,
        /// Wall-clock limit on one editor session, in whole seconds. Defaults to 900.
        #[arg(long, value_name = "SECONDS")]
        editor_timeout: Option<u64>,
        /// For `improve`: how many steps to run, each one starting from the successor of the step
        /// before it. Defaults to 1. A series stops early when a step changes nothing.
        #[arg(long, value_name = "ROUNDS")]
        rounds: Option<usize>,
        /// For `improve`: how many sessions per axis propose a harness in each step. Defaults to 1.
        /// These run side by side, so a step with `--parallel 3` proposes six and probes as many as
        /// changed something.
        #[arg(long, value_name = "PROPOSALS")]
        parallel: Option<usize>,
        /// For `improve`: keep going after a step that changed nothing. Costs four more runs of the
        /// task per round to find out the same thing again.
        #[arg(long)]
        keep_going: bool,
        /// For `improve`: the improvement library to read before proposing and write back after. Give
        /// the same directory to every task whose steps should teach each other; leave it out to keep
        /// a step inside its own task. `tau harness library` reads and edits one.
        #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
        library: Option<PathBuf>,
        /// For `improve`: how many library entries a step is shown. Defaults to 6. Each one is
        /// context the editor sessions pay for.
        #[arg(long, value_name = "ENTRIES")]
        library_entries: Option<usize>,
        /// For `improve`: after the successor has run, hold one more session over the step and write
        /// what it taught into the library. This is the part that makes the next task's step start
        /// out knowing more; it costs one editor session.
        #[arg(long)]
        learn: bool,
        /// For `improve`: do not keep the successor in the library as this task's adopted harness. The
        /// library is a library of harnesses, so keeping it is the default and needs `--library`; this
        /// only turns it off, for a run whose tree you would not want a later task copying.
        #[arg(long)]
        no_adopt: bool,
        /// For `improve` with more than one round: after the rounds, choose the delivered answer with a
        /// session that sees the artifacts and none of the harnesses. One more session, and worth it when
        /// the rounds differ in shape rather than in the facts the carry-forward rule can check.
        #[arg(long)]
        select: bool,
        #[arg(long)]
        json: bool,
    },
    /// Print the completion script for one shell, on standard output.
    Completions {
        /// The shell to write the script for.
        shell: clap_complete::aot::Shell,
    },
}
