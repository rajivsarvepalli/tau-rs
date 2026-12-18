//! The built-in coding tools: `read`, `write`, `edit` and `bash`.
//!
//! Each tool is an ordinary [`AgentTool`]: a JSON Schema and an async function over a
//! [`ToolEnv`]. They are the only part of Tau that touches the user's files and shell.

pub mod bash;
pub mod edit;
pub mod image;
pub mod read;
pub mod truncate;
pub mod write;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tau_agent::AgentTool;

use crate::paths::expand_user;

/// Whether the active model can see images.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageSupport {
    Unknown,
    Supported,
    Unsupported,
}

/// What the tools work against. Shared by the tools of one session and updated by it, so a
/// model switch changes how `read` treats images without rebuilding the tools.
#[derive(Debug, Clone)]
pub struct ToolEnv {
    /// Relative paths are resolved against this directory; `bash` runs in it.
    pub cwd: PathBuf,
    /// Shell text run before every command, for example to load aliases.
    pub shell_command_prefix: Option<String>,
    image_support: Arc<AtomicU8>,
}

impl ToolEnv {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self { cwd: cwd.into(), shell_command_prefix: None, image_support: Arc::new(AtomicU8::new(0)) }
    }

    pub fn with_shell_command_prefix(mut self, prefix: Option<String>) -> Self {
        self.shell_command_prefix = prefix.map(|prefix| prefix.trim().to_owned()).filter(|prefix| !prefix.is_empty());
        self
    }

    pub fn image_support(&self) -> ImageSupport {
        match self.image_support.load(Ordering::SeqCst) {
            1 => ImageSupport::Supported,
            2 => ImageSupport::Unsupported,
            _ => ImageSupport::Unknown,
        }
    }

    pub fn set_image_support(&self, support: ImageSupport) {
        let value = match support {
            ImageSupport::Unknown => 0,
            ImageSupport::Supported => 1,
            ImageSupport::Unsupported => 2,
        };
        self.image_support.store(value, Ordering::SeqCst);
    }

    /// Resolve a path argument: `~` is expanded and relative paths are joined to `cwd`.
    pub fn resolve(&self, path: &str) -> PathBuf {
        // Models sometimes copy the `@` of a file reference into the path.
        let path = path.strip_prefix('@').unwrap_or(path);
        let expanded = expand_user(path);
        if expanded.is_absolute() { expanded } else { self.cwd.join(expanded) }
    }
}

/// The default tools, in the order `read`, `write`, `edit`, `bash`.
/// The names of the tools every session has, before any extension adds one.
///
/// Something that starts a *second* session — a subagent answering one question in its own context
/// — has to say what that child may use, and the answer is these four: extensions are not loaded
/// into a child, so a tool from one cannot be handed over, and a child that could grant itself
/// tools would not be the bounded thing anyone asked for.
pub fn built_in_tool_names() -> Vec<&'static str> {
    vec!["read", "write", "edit", "bash"]
}

pub fn coding_tools(env: &ToolEnv) -> Vec<AgentTool> {
    vec![read::read_tool(env.clone()), write::write_tool(env.clone()), edit::edit_tool(env.clone()), bash::bash_tool(env.clone())]
}

type FileLocks = Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>;

static FILE_LOCKS: OnceLock<FileLocks> = OnceLock::new();

/// The lock that serializes `write` and `edit` calls on one file within this process.
pub(crate) fn file_lock(path: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let locks = FILE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(locks.entry(lock_key(path)).or_default())
}

/// One file's name for the lock: the part of the path that exists on disk, resolved, with the
/// rest of it applied to that.
///
/// `canonicalize` answers for a file that exists. A file about to be created does not, and the
/// fallback was the argument as written -- so `write("notes.md")` and `write("notes/../notes.md")`,
/// which are one file and are often asked for in the same answer, took two locks and ran at the
/// same time. Creating a file is exactly when two calls naming it are likely, which is when the
/// lock that exists to serialize them did not.
///
/// The unresolved part is also folded to lower case. On a file system that ignores case -- the
/// default on macOS, and Windows -- the two spellings *are* one file, and there is nothing to
/// look up yet to say so. A lock held across two files that turn out to be different costs one
/// command waiting; a lock missed on one file costs a write nobody asked for.
fn lock_key(path: &Path) -> PathBuf {
    // `components`, not `parent` and `file_name`: the latter two answer `None` for a path that ends
    // in `..`, which is exactly the spelling this is about.
    let parts: Vec<std::path::Component<'_>> = path.components().collect();
    let mut depth = parts.len();
    let mut key = loop {
        let prefix: PathBuf = parts[..depth].iter().collect();
        match prefix.canonicalize() {
            Ok(resolved) => break resolved,
            Err(_) if depth > 0 => depth -= 1,
            // Nothing in this path is on disk, so there is nothing to resolve it against. This is
            // the answer the fallback always gave.
            Err(_) => return path.to_path_buf(),
        }
    };
    for part in &parts[depth..] {
        use std::path::Component as C;
        match part {
            C::ParentDir => {
                key.pop();
            }
            C::Normal(name) => key.push(name.to_string_lossy().to_lowercase()),
            // `CurDir` says nothing, and a root or a Windows prefix is already in what was
            // resolved; anything else this version of `Component` can hold says nothing either.
            _ => {}
        }
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lock is what makes `write` and `edit` on one file take turns, and it is keyed by path.
    /// Two spellings of one path are one file, and a file that does not exist yet could not be
    /// canonicalized -- which is the case the lock most needs to cover, since two calls that
    /// create the same file are the calls that race.
    #[test]
    fn two_names_for_one_file_are_one_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let key = |name: &str| lock_key(&path.join(name));

        assert_eq!(key("notes.md"), key("sub/../notes.md"), "a directory that is not there yet is no reason for two locks");
        assert_eq!(key("notes.md"), key("./notes.md"));
        // A `..` that lands inside a directory that is not there yet still says which directory:
        // this is the same file as `sub/notes.md`, and not the same as `notes.md`.
        assert_eq!(key("sub/deeper/../notes.md"), key("sub/notes.md"));
        assert_ne!(key("sub/deeper/../notes.md"), key("notes.md"));
        assert_eq!(key("a/b/c.txt"), key("a/./b/c.txt"), "a `.` in the middle resolves to nothing new");

        // Once the file exists the answer is the same one `canonicalize` gives, so the resolution
        // did not change for the case that already worked.
        std::fs::write(path.join("notes.md"), "x").unwrap();
        assert_eq!(key("notes.md"), path.join("notes.md").canonicalize().unwrap());

        // A file system that ignores case makes these one file; there is nothing on disk yet to
        // say so, and a lock shared by two different files costs only a wait.
        assert_eq!(key("Notes.md"), key("notes.md"));
        // Different files keep different locks, which is the other half of the promise.
        assert_ne!(key("one.md"), key("two.md"));
    }

    /// The lock itself, not the key: what the tools promise is that two calls naming one file take
    /// turns, and that is only true if they are handed the same mutex.
    #[test]
    fn two_spellings_of_a_file_that_does_not_exist_yet_are_the_same_mutex() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let plain = file_lock(&path.join("notes.md"));
        assert!(Arc::ptr_eq(&plain, &file_lock(&path.join("sub/../notes.md"))), "both names lock one file");
        assert!(Arc::ptr_eq(&plain, &file_lock(&path.join("./notes.md"))));
        assert!(!Arc::ptr_eq(&plain, &file_lock(&path.join("other.md"))), "a different file keeps its own turn");
    }

    /// A path with nothing on disk in it at all has no ancestor to resolve against. The answer is
    /// not a panic and not every such path sharing one lock.
    #[test]
    fn a_path_with_nothing_on_disk_in_it_still_names_a_lock() {
        let key = lock_key(std::path::Path::new("/no/such/place/at/all/file.txt"));
        assert!(key.to_string_lossy().ends_with("file.txt"), "{key:?}");
        assert_eq!(key, lock_key(std::path::Path::new("/no/such/place/at/all/./file.txt")));
    }

    #[test]
    fn paths_resolve_against_the_working_directory() {
        let env = ToolEnv::new("/work/project");
        assert_eq!(env.resolve("src/main.rs"), PathBuf::from("/work/project/src/main.rs"));
        assert_eq!(env.resolve("/etc/hosts"), PathBuf::from("/etc/hosts"));
        assert_eq!(env.resolve("@README.md"), PathBuf::from("/work/project/README.md"));
        assert_eq!(env.image_support(), ImageSupport::Unknown);
        env.clone().set_image_support(ImageSupport::Unsupported);
        assert_eq!(env.image_support(), ImageSupport::Unsupported, "clones share the setting");
        let names: Vec<String> = coding_tools(&env).into_iter().map(|tool| tool.name).collect();
        assert_eq!(names, ["read", "write", "edit", "bash"]);
        // The list something else trusts to say what a child session may be given is this list.
        assert_eq!(built_in_tool_names(), names, "built_in_tool_names has drifted from coding_tools");
    }
}
