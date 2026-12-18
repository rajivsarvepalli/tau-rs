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

/// The path as one word of a shell command.
///
/// Three of `read`'s refusals name a command to run instead, and a path with a space in it turned
/// that advice into two arguments: `sed -n '1p' a file.txt` reads a file called `a` and then a file
/// called `file.txt`. The model follows the suggestion, the command fails, and what was meant to be
/// a way forward is a wrong turn with a message about it.
///
/// A path made of characters a shell does not treat specially is left exactly as it was, because
/// that is nearly every path and the message is read a lot.
pub(crate) fn shell_word(path: &str) -> String {
    let plain = |byte: u8| matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'_' | b'-' | b'/' | b'+' | b'@' | b'%' | b'=');
    if !path.is_empty() && path.bytes().all(plain) {
        return path.to_owned();
    }
    // POSIX quoting. A single quote inside the word closes it, escapes itself, and reopens it --
    // the one spelling that works in every shell this tool runs under.
    format!("'{}'", path.replace('\'', r#"'\''"#))
}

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
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let locks = FILE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    Arc::clone(locks.entry(key).or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_that_a_shell_would_split_is_quoted() {
        // The common case, unchanged: the message stays as short as it was.
        assert_eq!(shell_word("src/main.rs"), "src/main.rs");
        assert_eq!(shell_word("docs/reference/tools.md"), "docs/reference/tools.md");
        assert_eq!(shell_word("-dash.txt"), "-dash.txt");
        // The case that was broken.
        assert_eq!(shell_word("a file.txt"), "'a file.txt'");
        assert_eq!(shell_word("report (final).md"), "'report (final).md'");
        assert_eq!(shell_word("tabs\there"), r"'tabs<TAB>here'".replace("<TAB>", "\t"));
        assert_eq!(shell_word("$HOME/x"), r"'$HOME/x'");
        assert_eq!(shell_word(""), "''");
        // A single quote inside: close, escape, reopen.
        assert_eq!(shell_word("it's.txt"), r#"'it'\''s.txt'"#);
        // Not a shell word, but not a shell problem either.
        assert_eq!(shell_word("日本語/ファイル"), "'日本語/ファイル'");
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
