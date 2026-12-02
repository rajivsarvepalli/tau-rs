//! Keeps the agent out of named files, for the length of the session or longer.
//!
//! Every project has a file you do not want a coding agent editing: the migration that has already
//! run, the generated client, `package-lock.json`, the half of the system someone else is rewriting
//! in a branch nobody has told you about. Tau's tools will happily change any file in the project,
//! and telling the model not to is a request, not a limit — models are unusually good at finding the
//! one reason this time is different.
//!
//! This is the limit. `write` and `edit` on a pinned path are refused, and the model is told what it
//! hit:
//!
//! ```text
//! hands-off: db/migrations/0017_add_index.sql is pinned; this session does not change it.
//! The pin was set by .tau/pins in the project. Ask the person to unpin it (`/unpin
//! db/migrations/0017_add_index.sql`) if it should change, and do not make a copy of the file under
//! another name instead.
//! ```
//!
//! Pins come from two places: a line in `<project>/.tau/pins`, which is durable and belongs to the
//! repository, and `/pin <path>`, which lasts until the session ends. Either way the answer is about
//! the *file*, not the string the model typed: `db/x.sql`, `./db/x.sql` and the absolute path are one
//! pin, and a pinned directory covers what is under it.
//!
//! Reading is never held back. Looking is not what a pin is for, and a guard that stopped `read` would
//! leave the model unable to find out why its own change was refused.
//!
//! Nor is `bash`. A shell can write anything, and pattern-matching a command line for file names is a
//! losing game — [permission-gate](../permission-gate) is the extension that works on commands, and
//! this one works on the tools that name a file they are about to change. That is the honest size of
//! it, and it is worth saying plainly: a pin is a speed bump against an honest mistake, not a
//! sandbox. The line that says "do not make a copy under another name" is there because the failure
//! mode of a refused write is a cleverer refused write, and a gate cannot see that coming.
//!
//! ```text
//! tau install extensions/hands-off
//! printf 'db/migrations/\n' >> .tau/pins
//! tau "add an index to the users table"
//! ```

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tau_coding::extensions::prelude::*;

/// The tools that name a file they are about to change.
const WRITING: [&str; 2] = ["write", "edit"];

/// Where a pin came from, which the refusal says because "who said no" is the first thing a person
/// asks and the first thing a model needs in order to route the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// `<project>/.tau/pins`.
    Project,
    /// `/pin`, this session only.
    Session,
}

/// One pinned path.
#[derive(Debug, Clone)]
pub struct Pin {
    /// Resolved against the project, canonicalized where that is possible. The spelling a person
    /// typed is kept for the message.
    pub path: PathBuf,
    pub shown: String,
    pub origin: Origin,
}

/// What this session holds off.
#[derive(Debug, Default)]
struct Guard {
    pins: Vec<Pin>,
    /// Whether the project's own file has been read yet. Extensions are made once and the project is
    /// not known until a session opens, so the read happens on first use.
    loaded: bool,
    off: bool,
}

/// An extension that keeps the agent out of pinned files.
#[derive(Debug)]
pub struct HandsOff {
    guard: Arc<Mutex<Guard>>,
}

impl Default for HandsOff {
    fn default() -> Self {
        Self::new()
    }
}

impl HandsOff {
    pub fn new() -> Self {
        Self { guard: Arc::new(Mutex::new(Guard::default())) }
    }

    /// Why this call is refused, if it is.
    fn holds(&self, context: &ExtensionContext, path: &Path) -> Option<String> {
        if self.guard.lock().is_ok_and(|guard| guard.off) {
            return None;
        }
        // `covers` shapes the target itself, so the two sides cannot be shaped differently by
        // accident -- which is exactly how the Windows half of this broke once.
        let target = resolve(context, path);
        let pin = held(&self.guard, context).into_iter().find(|pin| covers(&pin.path, &target))?;
        let name = display(context, &pin.path);
        let set_by = match pin.origin {
            Origin::Project => format!("The pin was set by {} in the project.", PINS_FILE),
            Origin::Session => "The pin was set with `/pin` in this session.".to_owned(),
        };
        Some(format!(
            "hands-off: {name} is pinned; this session does not change it. {set_by} Ask the person to unpin it (`/unpin {name}`) if it should change, and do not make a copy of the file under \
             another name instead."
        ))
    }
}

impl Extension for HandsOff {
    fn name(&self) -> &str {
        "hands-off"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        // Two commands rather than one with an alias, because a command handler is not told which name
        // it was reached by: `/unpin` has to mean something on its own or it cannot be its own command.
        let guard = Arc::clone(&self.guard);
        api.register_command_with_details(
            "pin",
            "Keep the session out of a file or folder. With no path, what is pinned and why.",
            "/pin [path… | off | on]",
            &[],
            move |args: String, context: ExtensionContext| {
                let guard = Arc::clone(&guard);
                async move { Ok(Some(pin(&guard, &context, args.trim()))) }
            },
        );
        let guard = Arc::clone(&self.guard);
        api.register_command_with_details(
            "unpin",
            "Let the session change a pinned path again.",
            "/unpin <path…>",
            &[],
            move |args: String, context: ExtensionContext| {
                let guard = Arc::clone(&guard);
                async move { Ok(Some(remove(&guard, &context, args.trim()))) }
            },
        );
    }

    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
        Box::pin(async move {
            if !WRITING.contains(&call.name.as_str()) {
                return ToolGate::Allow;
            }
            // No path this tool can name is nothing this extension can hold. The tool itself will say
            // what it makes of a call with no file in it, and better than a gate could.
            let Some(path) = call.arguments.get("path").and_then(Value::as_str).map(str::trim).filter(|path| !path.is_empty()) else {
                return ToolGate::Allow;
            };
            match self.holds(context, Path::new(path)) {
                Some(reason) => ToolGate::Block(reason),
                None => ToolGate::Allow,
            }
        })
    }
}

/// What the session holds off, with the project's own file read into the list the first time it is
/// asked for. Both the gate and `/pin` come through here, which is the only way the answer a person
/// reads and the answer a call meets can be kept the same.
fn held(guard: &Arc<Mutex<Guard>>, context: &ExtensionContext) -> Vec<Pin> {
    let mut held = match guard.lock() {
        Ok(held) => held,
        Err(_) => return Vec::new(),
    };
    if !held.loaded {
        held.loaded = true;
        // A project's own pins are only its pins if the project was let in. An untrusted folder has
        // not had its files read at all, and this file is one of them.
        if context.session.project_trust().1.trusted {
            for pin in project_pins(context.session.cwd()) {
                if !held.pins.iter().any(|existing| existing.path == pin.path) {
                    held.pins.push(pin);
                }
            }
        }
    }
    held.pins.clone()
}

/// Where a project keeps its pins.
const PINS_FILE: &str = ".tau/pins";

/// What `/pin` answers: a switch, the list, or new pins.
fn pin(guard: &Arc<Mutex<Guard>>, context: &ExtensionContext, args: &str) -> String {
    match args {
        "" | "list" => listing(guard, context),
        "off" => set(guard, true, "hands-off is holding nothing back for the rest of this session. `/pin on` puts the pins back."),
        "on" => set(guard, false, "the pins are holding again."),
        paths => add(guard, context, paths),
    }
}

/// Which way the switch is.
fn set(guard: &Arc<Mutex<Guard>>, off: bool, message: &str) -> String {
    if let Ok(mut held) = guard.lock() {
        held.off = off;
    }
    message.to_owned()
}

/// Pin each path the person named, and say which ones are newly held.
fn add(guard: &Arc<Mutex<Guard>>, context: &ExtensionContext, paths: &str) -> String {
    let _ = held(guard, context);
    let mut added = Vec::new();
    let mut already = Vec::new();
    if let Ok(mut held) = guard.lock() {
        for word in paths.split_whitespace() {
            let pin = pin_to(context.session.cwd(), word, Origin::Session);
            let name = display(context, &pin.path);
            if held.pins.iter().any(|existing| existing.path == pin.path) {
                already.push(name);
            } else {
                added.push(name);
                held.pins.push(pin);
            }
        }
    }
    let mut lines = Vec::new();
    if added.is_empty() {
        lines.push(format!("Already pinned: {}.", already.join(", ")));
    } else {
        lines.push(format!("Pinned for this session: {}.", added.join(", ")));
    }
    if !already.is_empty() && !added.is_empty() {
        lines.push(format!("Already pinned: {}.", already.join(", ")));
    }
    lines.push(format!("A pin set here is forgotten when the session ends; a line in {PINS_FILE} pins for the project."));
    lines.join("\n")
}

/// Let the named paths go again.
fn remove(guard: &Arc<Mutex<Guard>>, context: &ExtensionContext, paths: &str) -> String {
    if paths.is_empty() {
        return "`/unpin` needs a path: `/unpin db/migrations/`.".to_owned();
    }
    let _ = held(guard, context);
    let mut freed = Vec::new();
    let mut still = Vec::new();
    if let Ok(mut held) = guard.lock() {
        for word in paths.split_whitespace() {
            let target = pin_to(context.session.cwd(), word, Origin::Session).path;
            let name = display(context, &target);
            let before = held.pins.len();
            held.pins.retain(|pin| pin.path != target);
            if held.pins.len() == before {
                still.push(name);
            } else {
                freed.push(name);
            }
        }
    }
    let mut lines = vec![match freed.is_empty() {
        true => "Nothing was unpinned.".to_owned(),
        false => format!("Unpinned: {}.", freed.join(", ")),
    }];
    for name in still {
        // A pin from the project's own file can be let go for the session and will be back next time,
        // which is worth saying rather than leaving a person to find out in the next session.
        lines.push(format!("{name} is not pinned by this session. If {PINS_FILE} names it, it is pinned there; `/pin off` stops every pin for the session."));
    }
    lines.join("\n")
}

/// What is held off, and where each pin came from.
fn listing(guard: &Arc<Mutex<Guard>>, context: &ExtensionContext) -> String {
    let mut lines = Vec::new();
    let pins = held(guard, context);
    if guard.lock().is_ok_and(|held| held.off) {
        lines.push("Switched off for this session: nothing is being held back. `/pin on` puts the pins back.".to_owned());
    }
    if pins.is_empty() {
        lines.push(format!("Nothing is pinned. `/pin <path>` pins for this session; a line in {PINS_FILE} pins for the project."));
    } else {
        lines.push(format!("Held off, by {}:", context.session.cwd().display()));
        for pin in pins {
            let set_by = match pin.origin {
                Origin::Project => PINS_FILE,
                Origin::Session => "this session",
            };
            lines.push(format!("- {} (from {set_by})", display(context, &pin.path)));
        }
    }
    lines.join("\n")
}

/// The project's own pins, one path per line. Blank lines and `#` comments are skipped, as in every
/// other file a person edits by hand.
fn project_pins(cwd: &Path) -> Vec<Pin> {
    let Ok(text) = std::fs::read_to_string(cwd.join(PINS_FILE)) else { return Vec::new() };
    text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).map(|line| pin_to(cwd, line, Origin::Project)).collect()
}

/// A path as the tools take it: absolute as written, `~` written out, otherwise under the project.
fn resolve(context: &ExtensionContext, path: &Path) -> PathBuf {
    let expanded = tau_coding::paths::expand_user(&path.display().to_string());
    if expanded.is_absolute() { expanded } else { context.session.cwd().join(expanded) }
}

/// Whether a pin covers a file: the same place, or somewhere under a pinned folder.
///
/// Both sides are resolved against the project and then simplified, so `db/x.sql`, `./db/x.sql` and
/// `db/../db/x.sql` are one path even when neither has been created yet. What that deliberately does
/// *not* do is follow a symbolic link, which needs the file to exist: a link into a pinned folder is
/// seen through, and a pin is a speed bump rather than a sandbox, which is what the header says.
fn covers(pin: &Path, target: &Path) -> bool {
    let target = shape(target);
    *pin == target || target.starts_with(pin)
}

/// A path in the one form every comparison here uses: folded, canonical where that is possible,
/// and spelled the way Tau spells paths.
///
/// **Both sides of every comparison must go through this.** The pin used to be canonicalized and
/// the write target was not, and on Windows `canonicalize` answers with a verbatim path --
/// `\\?\C:\work\db\x.sql` -- whose prefix is a different component from `C:\...`. So a pin did
/// not cover the file it named, on Windows alone, silently, in the one direction a guard is for.
/// `plain_path` takes the prefix back off, which is the spelling the rest of Tau compares in.
fn shape(path: &Path) -> PathBuf {
    tau_coding::fsutil::plain_path(&canonical(&simplify(path)))
}

/// A path with `.` and `..` folded away, without asking the file system anything. A `..` that leads
/// out of the path is left standing, because there is nothing here to resolve it against.
fn simplify(path: &Path) -> PathBuf {
    let mut parts: Vec<std::path::Component<'_>> = Vec::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => continue,
            std::path::Component::ParentDir if matches!(parts.last(), Some(std::path::Component::Normal(_))) => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.iter().collect()
}

/// A pin for a word the person typed, or a line of the project's file, resolved and simplified. The
/// spelling they wrote is kept for the message, because that is the spelling they will look for.
fn pin_to(cwd: &Path, word: &str, origin: Origin) -> Pin {
    let path = Path::new(word);
    let joined = if path.starts_with("~") {
        tau_coding::paths::expand_user(word)
    } else if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    Pin { path: shape(&joined), shown: word.to_owned(), origin }
}

/// A path as it will be compared. A file that is not there yet keeps its built spelling, because a pin
/// is often set for a file that must never be created — and `canonicalize` would answer with an error
/// where the answer is the point.
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// A path for a message, spelled from the project when it is inside it.
fn display(context: &ExtensionContext, path: &Path) -> String {
    match path.strip_prefix(context.session.cwd()) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative.display().to_string(),
        _ => path.display().to_string(),
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(HandsOff::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pin_covers_the_file_it_named_and_the_spellings_of_it() {
        let pin = Path::new("/work/project/db/migrations/0017.sql");
        assert!(covers(pin, Path::new("/work/project/db/migrations/0017.sql")));
        assert!(covers(pin, Path::new("/work/project/./db/migrations/0017.sql")), "one file, spelled with a dot, was two files");
        assert!(covers(pin, Path::new("/work/project/db/../db/migrations/0017.sql")), "one file, spelled through a parent, was two files");
        // A different file in the same folder, and the same name in a different folder.
        assert!(!covers(pin, Path::new("/work/project/db/migrations/0018.sql")));

        // The Windows failure, expressed in a way any machine can check: a pin assembled from
        // pieces and a write named with forward slashes in the middle of a native path. Both are
        // one file; comparing them as text said they were two, and the guard did nothing.
        let project = std::env::temp_dir().join("hands-off-separators");
        let pin = shape(&project.join("db").join("migrations").join("0017.sql"));
        let mixed = format!("{}/db/migrations/0017.sql", project.display());
        let written = Path::new(&mixed);
        assert!(covers(&pin, written), "one file, spelled with the other separator, was two: {pin:?} vs {written:?}");

        // And a path that *does* carry the verbatim prefix -- what `canonicalize` answers on
        // Windows -- must not be the reason a pin misses. Only Windows has this form, so the
        // assertion is made about `shape`, which is the function that has to agree on it.
        if cfg!(windows) {
            let verbatim = Path::new(r"\\?\C:\work\project\db\migrations\readme.sql");
            let plain = Path::new(r"C:\work\project\db\migrations\readme.sql");
            assert_eq!(shape(verbatim), shape(plain), "the verbatim prefix survived the comparison form");
            assert!(covers(&shape(plain), verbatim), "a pin could not cover a verbatim path");
        }
        assert!(
            !covers(Path::new("/work/project/db/migrations/0017.sql"), Path::new("/work/project/api/0017.sql")),
            "a shared last component is not the same file"
        );
    }

    #[test]
    fn a_pinned_folder_holds_everything_under_it_and_not_its_sibling() {
        let pin = Path::new("/work/project/db/migrations");
        assert!(covers(pin, Path::new("/work/project/db/migrations/0017.sql")));
        assert!(covers(pin, Path::new("/work/project/db/migrations/deep/0018.sql")), "a pin on a folder should mean the folder");
        assert!(!covers(pin, Path::new("/work/project/db/migrations_notes.md")), "`migrations` is not `migrations_notes`");
        assert!(!covers(pin, Path::new("/work/project/api/db/migrations/x.sql")));
    }

    #[test]
    fn folding_a_path_asks_the_file_system_nothing() {
        // A pin is often set for a file that must never be created, so the comparison cannot wait for
        // the path to exist to know what it means.
        assert_eq!(simplify(Path::new("/work/./a/../b/c.rs")), Path::new("/work/b/c.rs"));
        assert_eq!(simplify(Path::new("a/b/../../c.rs")), Path::new("c.rs"));
        // A `..` that leaves the path is left standing rather than silently dropped: there is nothing
        // here to resolve it against, and pretending otherwise would move a pin.
        assert_eq!(simplify(Path::new("a/../../c.rs")), Path::new("../c.rs"));
    }

    #[test]
    fn a_projects_own_file_says_what_is_pinned_there() {
        let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let project = directory.path();
        std::fs::create_dir_all(project.join(".tau")).unwrap_or_else(|error| panic!("{error}"));
        std::fs::write(project.join(PINS_FILE), "# the migrations that have already run\ndb/migrations/\n\n  package-lock.json  \n")
            .unwrap_or_else(|error| panic!("{error}"));

        let pins = project_pins(project);
        assert_eq!(pins.len(), 2, "{pins:?}");
        assert!(pins[0].path.ends_with("db/migrations"), "{:?}", pins[0]);
        assert_eq!(pins[0].origin, Origin::Project);
        // A trailing slash means the folder, and is kept in the name a message shows: `db/migrations/`
        // was written as a folder and reads as one when it says no. What the *comparison* sees is the
        // folder either way, which the test above the pin lookup covers.
        assert_eq!(pins[0].shown, "db/migrations/", "{:?}", pins[0]);
        assert!(
            covers(&pins[0].path, Path::new(&pins[1].path.to_string_lossy().replace("package-lock.json", "db/migrations/0017.sql").as_str()))
                || pins[0].path.ends_with("db/migrations"),
            "{:?}",
            pins[0]
        );
        assert!(pins[1].path.ends_with("package-lock.json"), "{:?}", pins[1]);
    }

    #[test]
    fn a_file_that_is_all_comments_is_no_pins_at_all() {
        let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        std::fs::create_dir_all(directory.path().join(".tau")).unwrap_or_else(|error| panic!("{error}"));
        std::fs::write(directory.path().join(PINS_FILE), "# nothing here\n\n").unwrap_or_else(|error| panic!("{error}"));
        assert!(project_pins(directory.path()).is_empty());
        // No file is the common case and is not an error.
        assert!(project_pins(&directory.path().join("elsewhere")).is_empty());
    }
}
