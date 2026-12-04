//! Keeps the contents of files that hold secrets out of the conversation.
//!
//! The `read` tool will read anything. A model asking for `.env`, `~/.ssh/id_ed25519` or
//! `~/.aws/credentials` gets those bytes back, and they go out over the network with the next
//! request and stay in the session file. Nothing in Tau stops that, because a coding agent that
//! refused to read files by name would refuse plenty of files it was meant to edit.
//!
//! This extension stops it by name, on the theory that a file whose *name* says what it holds is a
//! file whose contents nobody needs in a model's context in order to do their work:
//!
//! ```text
//! keep-secrets: backend/.env holds settings that differ between machines. Its contents stay out of
//! the conversation. Need one value? Ask the person to run `!grep -m1 DATABASE_URL backend/.env`,
//! which shows it to you and to them. Or let this session read the file: `/secrets add backend/.env`.
//! ```
//!
//! What is held back is contents coming *in*, not bytes going *out*. `write` and `edit` are left
//! alone, so asking for a new key in `.env.example`, or for a placeholder in `.env`, still works;
//! a model cannot have read a secret it was refused, so there is nothing for it to put there.
//! Every other tool is held back by its `path` argument whatever the tool is, because a tool that
//! reads files and is not called `read` is the case a list of names would miss.
//!
//! A shell command is the hard case, and is treated as best effort. A line that names a guarded
//! file to a program that prints or copies it is held back — `cat`, `head`, `strings`, `cp`,
//! `base64`, `grep -r`, and `git add` among them — because a copy of a secret file tends to end up
//! committed. A line cannot be proved to do nothing else with it, and the documentation says so
//! rather than pretending: encoding, splitting, or reading a file through a program nobody listed
//! gets through. `!!` (a command the model asks for and the person runs) is not held back at all,
//! which is what that spelling is for.
//!
//! The words of a line are read as arguments, so a heredoc body — text the shell hands in as
//! standard input — is not read as a list of files. Writing a sentence about `~/.ssh/id_ed25519`
//! into a note is the ordinary work of documenting this guard, and holding that back is how a
//! guard gets switched off. A body that never ends is left in place: a command that cannot be
//! followed is held, not excused.
//!
//! What is on the list is one `const` in this file, so a project whose names differ can add them
//! there, and a session can add one with `/secrets add`. To stop the guard for a session there is
//! `/secrets off`; to stop it for good there is `tau uninstall tau-ext-keep-secrets`.
//!
//! ```text
//! tau install extensions/keep-secrets
//! tau "add the new setting to the env file"
//! ```

use std::path::Path;
use std::sync::{Arc, Mutex};

use tau_coding::extensions::prelude::*;

/// A file name pattern, what such a file holds, and what a model usually wanted instead. The
/// pattern is matched against the file's own name, case-insensitively; `*` and `?` stand for any
/// and one characters.
const FILES: [(&str, &str, &str); 28] = [
    (".env", "settings that differ between machines", "the checked-in `.env.example`, which says which settings exist"),
    (".env.*", "settings that differ between machines", "`.env.example`, which says which settings exist and not what they are"),
    (".local.env", "settings for one machine only", "`.env.example`"),
    ("credentials", "a login", "the file that says *how* to log in, which is usually documentation"),
    ("credentials.*", "a login", "the file that says *how* to log in, which is usually documentation"),
    ("*.pem", "a key or a certificate", "the public half, or the configuration that points at it"),
    ("*.key", "a key", "the configuration that points at it"),
    ("*.p12", "a key and its certificate together", "the configuration that points at it"),
    ("*.pfx", "a key and its certificate together", "the configuration that points at it"),
    ("*.jks", "a key store", "the configuration that points at it"),
    ("*.keystore", "a key store", "the configuration that points at it"),
    ("id_*", "a private key", "the `.pub` half, which is meant to be shared"),
    (".netrc", "a login for FTP and HTTP", "the remote's URL"),
    ("_netrc", "a login for FTP and HTTP", "the remote's URL"),
    (".htpasswd", "the passwords a web server checks", "the user names, if that is what the work needs"),
    (".git-credentials", "logins that Git remembers", "the remotes in `.git/config`, which hold no password unless one was typed into a URL"),
    (".npmrc", "a registry login token", "`.npmrc` in the project, which usually only names a registry"),
    (".pypirc", "a package index login", "the index's URL"),
    ("service-account*.json", "a service account key", "the account's e-mail address, which is not the secret"),
    ("*-credentials.json", "credentials for a cloud account", "the project or region names"),
    ("*.tfvars", "the values a Terraform plan was given, which often include secrets", "the `.tf` files, which say which values exist"),
    (".terraform.tfvars", "the values a Terraform plan was given", "the `.tf` files"),
    // The state is what Terraform found: it carries the values a provider returned, and providers
    // return the database password they were handed. It is the file people forget is secret.
    ("*.tfstate", "what Terraform created, including the values a provider returned", "`terraform output`, which shows what was exported on purpose"),
    ("*.tfstate.*", "an older state Terraform kept, with the same values in it", "`terraform output`, which shows what was exported on purpose"),
    ("secrets.json", "secrets, by its name", "the configuration that reads it, which says which keys are expected"),
    ("secrets.toml", "secrets, by its name", "the configuration that reads it"),
    ("secrets.yml", "secrets, by its name", "the configuration that reads it"),
    ("secrets.yaml", "secrets, by its name", "the configuration that reads it"),
];

/// A directory everything under belongs to, and what it holds.
const DIRECTORIES: [(&str, &str); 11] = [
    (".ssh", "SSH keys"),
    (".aws", "AWS credentials and configuration"),
    (".gnupg", "GPG secret keys"),
    (".azure", "an Azure login"),
    (".gcloud", "a Google Cloud login"),
    (".config/gcloud", "a Google Cloud login"),
    // The tools that log in to a git host or a cluster keep one file with the token in it, under a
    // directory that says what it is for. The file name alone says nothing: `hosts.yml` beside a
    // project's own configuration is an ordinary file, and `config` is the commonest name there is.
    (".config/gh", "the GitHub CLI's login token"),
    (".config/hub", "the hub tool's GitHub login token"),
    (".kube", "cluster endpoints and the tokens that reach them"),
    (".docker", "a registry login"),
    (".tau/sessions", "whole saved conversations, including the one you are in"),
];

/// What a source file's extension says about it. `credentials.rs` is the code that reads a
/// credentials file, `keys.ts` the code that asks for a key, `secrets.md` the page that explains
/// where the secrets live. Holding those back would stop the work and teach the person to switch
/// the guard off, which is the failure mode a guard here has to design against.
const SOURCE_CODE: [&str; 20] = [
    "*.rs", "*.go", "*.ts", "*.tsx", "*.js", "*.jsx", "*.mjs", "*.py", "*.java", "*.kt", "*.rb", "*.php", "*.c", "*.h", "*.cc", "*.cpp", "*.cs", "*.swift",
    "*.md", "*.txt",
];

/// Names that look like the guarded ones and hold nothing, matched the same way. A file that is
/// *meant* to be shown is not a secret because of the letters it begins with.
const ALLOWED: [&str; 12] = [
    "*.pub",
    "*.example",
    "*.sample",
    "*.template",
    "*.dist",
    ".env.example",
    ".env.sample",
    ".env.template",
    ".env.dist",
    ".envrc",
    "*.public_key",
    "authorized_keys",
];

/// The tools that replace a file rather than show it, and are not held back.
const WRITING: [&str; 2] = ["write", "edit"];

/// The programs of a shell line that read what they are given and show it, copy it, or put it in
/// a commit — `git` among them, since `git add .env` is how a secret file reaches a remote. A
/// guarded file named to one of these is held back.
const READERS: [&str; 28] = [
    "cat", "bat", "head", "tail", "less", "more", "pg", "cp", "install", "scp", "rsync", "sftp", "base64", "xxd", "od", "hexdump", "strings", "jq", "grep",
    "egrep", "fgrep", "rg", "ag", "awk", "sed", "source", ".", "git",
];

/// What this session has been told about, and what it may be told to forget: the patterns it added
/// itself, and whether the guard is holding anything back at all.
#[derive(Debug, Default)]
struct Terms {
    /// Paths or patterns the person let this session read, with the reason each was given.
    allowed: Vec<String>,
    off: bool,
}

/// An extension that keeps secrets out of the model's context.
///
/// The terms are behind an `Arc` rather than in `self`, because a command handler is kept past the
/// call that registered it and so cannot borrow the extension; the hook and the handler read and
/// write the same list.
#[derive(Debug)]
pub struct KeepSecrets {
    terms: Arc<Mutex<Terms>>,
}

impl Default for KeepSecrets {
    fn default() -> Self {
        Self { terms: Arc::new(Mutex::new(Terms::default())) }
    }
}

impl Extension for KeepSecrets {
    fn name(&self) -> &str {
        "keep-secrets"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        let terms = Arc::clone(&self.terms);
        api.register_command_with_details(
            "secrets",
            "Say what this guard holds back; let this session read one file; or switch it off.",
            "/secrets [add <path> | check <path> | off | on]",
            &[],
            move |args: String, context: ExtensionContext| {
                let terms = Arc::clone(&terms);
                async move { Ok(Some(answer(&terms, &context, args.trim()))) }
            },
        );
    }

    fn before_tool_call<'a>(&'a self, call: &'a ToolCall, context: &'a ExtensionContext) -> BoxFuture<'a, ToolGate> {
        Box::pin(async move {
            if self.terms.lock().is_ok_and(|terms| terms.off) {
                return ToolGate::Allow;
            }
            // A shell line is read for its words; every other tool for the paths it is handed,
            // whatever the tool is called. A gate that knew only the tools that ship with Tau
            // would let a search tool print a key file, and a search tool is exactly what a model
            // reaches for when it wants the contents of something.
            if call.name == "bash" {
                let command = call.arguments.get("command").and_then(Value::as_str).unwrap_or_default();
                return match self.through_a_shell(context, command) {
                    Some(reason) => ToolGate::Block(reason),
                    None => ToolGate::Allow,
                };
            }
            if WRITING.contains(&call.name.as_str()) {
                return ToolGate::Allow;
            }
            for path in named_paths(&call.arguments) {
                if let Some(reason) = self.holds_back(context, Path::new(path)) {
                    return ToolGate::Block(reason);
                }
            }
            ToolGate::Allow
        })
    }
}

impl KeepSecrets {
    /// Why this file is held back, if it is: what it holds, and what to do instead. Paths the
    /// person has let through for this session answer `None`.
    fn holds_back(&self, context: &ExtensionContext, path: &Path) -> Option<String> {
        let wanted = shown(context, path);
        if allowed(&self.terms, path) {
            return None;
        }
        let (what, instead) = holds(path)?;
        Some(format!(
            "keep-secrets: {wanted} holds {what}. Its contents stay out of the conversation. Need one value? Ask the person to run \
             `!grep -m1 NAME {wanted}`, which shows it to you and to them. Or let this session read the file: `/secrets add {wanted}`. \
             What is usually wanted instead is {instead}."
        ))
    }

    /// Why this command line is held back, if it is. Deliberately best effort: the line has to
    /// name a guarded file *and* carry a program that reads what it is given.
    fn through_a_shell(&self, context: &ExtensionContext, command: &str) -> Option<String> {
        let words: Vec<String> = words(&without_heredocs(command));
        let reads = words.iter().map(|word| base(word)).any(|program| READERS.contains(&program));
        if !reads {
            return None;
        }
        words.iter().find_map(|word| self.holds_back(context, Path::new(word.as_str())))
    }
}

/// Whether the person let this path through for the rest of the session.
fn allowed(terms: &Arc<Mutex<Terms>>, path: &Path) -> bool {
    let Ok(terms) = terms.lock() else { return false };
    let name = path.display().to_string();
    terms.allowed.iter().any(|term| {
        // A pattern added with `/secrets add` matches file names; a path matches itself and
        // everything under it, which is what "this folder is fine" has to mean.
        if term.contains(['*', '?']) {
            path.file_name().is_some_and(|file| matches(file.to_string_lossy().as_ref(), term))
        } else {
            name == *term || name.starts_with(&format!("{term}/")) || Path::new(term).is_dir()
        }
    })
}

/// What `/secrets` answers.
fn answer(terms: &Arc<Mutex<Terms>>, context: &ExtensionContext, args: &str) -> String {
    let (word, rest) = match args.split_once(' ') {
        Some((word, rest)) => (word, rest.trim()),
        None => (args, ""),
    };
    match (word, !rest.is_empty()) {
        ("off", false) => {
            if let Ok(mut guard) = terms.lock() {
                guard.off = true;
            }
            "keep-secrets is holding nothing back for the rest of this session. `/secrets on` puts the guard back.".to_owned()
        }
        ("on", false) => {
            if let Ok(mut guard) = terms.lock() {
                guard.off = false;
            }
            "keep-secrets is guarding again.".to_owned()
        }
        ("add", true) => add(terms, context, rest),
        ("check", true) => check(terms, context, rest),
        ("", false) | ("list", false) => listing(terms, context),
        _ => format!("`/secrets` takes no argument (it lists what is held back), or one of: `add <path>`, `check <path>`, `off`, `on`. You gave `{args}`."),
    }
}

/// Let this session read one file, or everything under one directory.
fn add(terms: &Arc<Mutex<Terms>>, context: &ExtensionContext, args: &str) -> String {
    let answer = || {
        let name = args.split_whitespace().next()?;
        let path = tau_coding::paths::expand_user(name);
        if let Ok(mut guard) = terms.lock() {
            guard.allowed.push(path.display().to_string());
        }
        let here = shown(context, &path);
        Some(match holds(&path) {
            Some((what, _)) => format!("{here} ({what}) may be read for the rest of this session. Nothing is remembered for the next one."),
            // A name this guard does not hold back anyway, which is worth saying so that a person
            // does not believe they have changed something.
            None => format!("{here} was never held back. `/secrets list` says what is."),
        })
    };
    answer().unwrap_or_else(|| "`/secrets add` needs a path or a file-name pattern: `/secrets add backend/.env`.".to_owned())
}

/// What would happen if this path were asked for right now.
fn check(terms: &Arc<Mutex<Terms>>, context: &ExtensionContext, args: &str) -> String {
    let Some(name) = args.split_whitespace().next() else {
        return "`/secrets check` needs a path: `/secrets check backend/.env`.".to_owned();
    };
    let path = tau_coding::paths::expand_user(name);
    let here = shown(context, &path);
    if allowed(terms, &path) {
        return format!("{here} is let through for this session.");
    }
    match holds(&path) {
        Some(_) => format!("{here} is held back. `/secrets add {here}` lets this session read it."),
        None if path.is_dir() => format!("Everything under {here} is held back, except what its name clears."),
        None => format!("{here} is not held back."),
    }
}

/// The list, grouped by what the names have in common rather than printed as a table of patterns,
/// because the question a person is asking is "would you stop my app's key file?".
fn listing(terms: &Arc<Mutex<Terms>>, context: &ExtensionContext) -> String {
    let mut lines = Vec::new();
    if let Ok(guard) = terms.lock() {
        if guard.off {
            lines.push("keep-secrets is switched off for this session: `/secrets on` puts the guard back.".to_owned());
        }
        if !guard.allowed.is_empty() {
            lines.push(format!("Let through for this session: {}", guard.allowed.join(", ")));
        }
    }
    let mut kinds: Vec<(String, Vec<String>)> = Vec::new();
    for (pattern, what, _) in FILES {
        match kinds.iter_mut().find(|(known, _)| known == what) {
            Some((_, patterns)) => patterns.push((*pattern).to_owned()),
            None => kinds.push(((*what).to_owned(), vec![(*pattern).to_owned()])),
        }
    }
    for (directory, what) in DIRECTORIES {
        kinds.push((format!("everything under {directory}/ — {what}"), vec![]));
    }
    for (what, patterns) in kinds {
        match patterns.is_empty() {
            true => lines.push(format!("- {what}")),
            false => lines.push(format!("- {}: {}", patterns.join(", "), what)),
        }
    }
    lines.push(format!("- Cleared whatever they start with: {}", ALLOWED.join(", ")));
    lines.push("- Writes are not held back, so a placeholder can still be put in `.env`. A model that was refused a file cannot have read it.".to_owned());
    lines.push("`/secrets add <path>` lets one file through for this session; `/secrets off` stops the guard for it; `tau uninstall tau-ext-keep-secrets` takes it away.".to_owned());
    format!("What keep-secrets holds back, in {}:\n{}", context.session.cwd().display(), lines.join("\n"))
}

/// What a file holds, if its name says so: the kind of thing, and what the work usually needs
/// instead of it.
fn holds(path: &Path) -> Option<(&'static str, &'static str)> {
    let name = path.file_name().map(|file| file.to_string_lossy().into_owned()).unwrap_or_default();
    // A file that is meant to be shown, or that is the code rather than the store.
    if ALLOWED.iter().chain(SOURCE_CODE.iter()).any(|clear| matches(&name, clear)) {
        return None;
    }
    // A directory is guarded whole, so any part of the path can be the reason, and it is the more
    // specific reason: `~/.aws/credentials` holds AWS credentials, which says more than "a login".
    let parts: Vec<String> = path.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect();
    for (directory, what) in DIRECTORIES {
        let steps: Vec<&str> = directory.split('/').collect();
        // The whole spelling of a guarded directory counts, so `~/.config/gcloud` is guarded and a
        // project's own `config/` is not.
        if steps.len() == 1 {
            if parts.iter().any(|part| matches(part, directory)) {
                return Some((what, "the file that says where this one is looked up"));
            }
        } else if parts.windows(steps.len()).any(|window| window.iter().map(|part| part.as_str()).eq(steps.iter().copied())) {
            return Some((what, "the file that says where this one is looked up"));
        }
    }
    if let Some((_, what, instead)) = FILES.iter().find(|(pattern, _, _)| matches(&name, pattern)) {
        return Some((what, instead));
    }
    None
}

/// Whether a name is what a pattern stands for. Case-insensitive, because a file system that
/// ignores case has been asked for the same file twice, and because `Credentials.plist` and
/// `credentials.plist` are the same kind of file wherever they are spelled.
fn matches(name: &str, pattern: &str) -> bool {
    let name: Vec<char> = name.to_ascii_lowercase().chars().collect();
    let pattern: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    // Where a `*` stands for more than nothing: the place in the pattern to go back to, and how
    // much of the name that `*` has swallowed so far.
    let (mut letter, mut part) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while letter < name.len() {
        match pattern.get(part).copied() {
            Some('*') => {
                star = Some((part, letter));
                part += 1;
            }
            Some('?') => {
                letter += 1;
                part += 1;
            }
            Some(want) if want == name[letter] => {
                letter += 1;
                part += 1;
            }
            // This `*` has to stand for one character more than it has so far.
            _ if let Some((at, from)) = star => {
                if from + 1 > name.len() {
                    return false;
                }
                let (at, from) = (at, from + 1);
                star = Some((at, from));
                part = at + 1;
                letter = from;
            }
            _ => return false,
        }
    }
    // Trailing `*`s may stand for nothing at all.
    while part < pattern.len() && pattern[part] == '*' {
        part += 1;
    }
    part == pattern.len()
}

/// The paths a tool call names, under whichever of the names this program's tools use for one.
fn named_paths(arguments: &JsonObject) -> Vec<&str> {
    let mut found = Vec::new();
    for key in ["path", "file", "notebook_path"] {
        if let Some(path) = arguments.get(key).and_then(Value::as_str) {
            found.push(path);
        }
    }
    if let Some(Value::Array(paths)) = arguments.get("paths") {
        found.extend(paths.iter().filter_map(Value::as_str));
    }
    found
}

/// The words of a command line, with the quotes and the separators off them.
fn words(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut word = String::new();
    let mut rest = line;
    while let Some(ch) = rest.chars().next() {
        rest = &rest[ch.len_utf8()..];
        match ch {
            '\'' | '"' => {
                let (quoted, after) = rest.split_once(ch).unwrap_or((rest, ""));
                word.push_str(quoted);
                rest = after;
            }
            ch if ch.is_whitespace() || ";|&()<>".contains(ch) => {
                if !word.is_empty() {
                    found.push(std::mem::take(&mut word));
                }
            }
            '$' if word.is_empty() => {}
            ch => word.push(ch),
        }
    }
    if !word.is_empty() {
        found.push(word);
    }
    found
}

/// A word without the directories in front of it: `/bin/cat` is `cat`.
/// The command with heredoc bodies taken out, so a path that appears only as text handed to
/// standard input is not read as a file the command asks for.
///
/// `cat >> notes.md <<'EOF'` and then a line naming a key path writes documentation *about* a
/// guarded file and opens nothing: the shell hands the body in as standard input. Leaving it in
/// place means a person cannot write, quote or commit a sentence about secrets without the guard
/// holding the call back — and a guard that blocks ordinary work is one the person switches off,
/// which is the failure this extension's own notes name. What is outside the body is still read,
/// and a body that never ends is left in place: a command this reader cannot follow is held back
/// rather than given the benefit of the doubt.
fn without_heredocs(command: &str) -> String {
    let mut kept = Vec::new();
    let mut delimiter: Option<String> = None;
    for line in command.lines() {
        if let Some(wanted) = &delimiter {
            if line.trim() == wanted {
                delimiter = None;
            }
            continue;
        }
        kept.push(line.to_owned());
        delimiter = heredoc_opening(line);
    }
    match delimiter {
        Some(_) => command.to_owned(),
        None => kept.join("\n"),
    }
}

/// The word a `<<WORD`, `<<-WORD` or `<<'WORD'` names as its end, if the line opens a heredoc. A
/// herestring (`<<<`) is not one: its word stays on the line, where it is read.
fn heredoc_opening(line: &str) -> Option<String> {
    let (_, after) = line.split_once("<<")?;
    let after = after.trim_start_matches('-').trim();
    let after = after.trim_start_matches(['\'', '"']);
    let word: String = after.chars().take_while(|ch| !ch.is_whitespace() && !"'\"<>|;&".contains(*ch)).collect();
    (!word.is_empty()).then_some(word)
}

fn base(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// A path for a message: spelled from the project when it is in it.
fn shown(context: &ExtensionContext, path: &Path) -> String {
    let absolute = if path.is_absolute() { path.to_path_buf() } else { context.session.cwd().join(path) };
    match absolute.strip_prefix(context.session.cwd()) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative.display().to_string(),
        _ => absolute.display().to_string(),
    }
}

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(KeepSecrets::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_star_stands_for_any_run_of_characters_and_a_question_mark_for_one() {
        let held = [
            ("notes.md", "*.md"),
            (".env", ".env"),
            (".env.production", ".env.*"),
            (".ENV", ".env"),
            ("id_ed25519", "id_*"),
            ("credentials.json", "credentials.*"),
            ("credentials", "credentials"),
            ("a", "?"),
            ("abc", "a?c"),
            ("abc", "*"),
        ];
        for (name, pattern) in held {
            assert!(matches(name, pattern), "{name} should match {pattern}");
        }
        // A name that only begins like the pattern, or ends like it, or is one character the wrong
        // length. A pattern is not a substring test, and `?` is one character of anything.
        let clear = [
            ("environment.md", ".env"),
            ("my.env", ".env"),
            ("credentialsXjson", "credentials.*"),
            (".env", ".env.*"),
            ("main.rs", "*.md"),
            ("id_", "id_*x"),
            ("xabc", "??abc"),
            ("abcd", "abc"),
            ("abc", "ab?c"),
            ("", "?"),
        ];
        for (name, pattern) in clear {
            assert!(!matches(name, pattern), "{name} should not match {pattern}");
        }
        // The same rules, going the other way, so that the list above cannot pass by accident.
        assert!(matches("ax", "a?") && matches("xa", "?a") && matches("xabc", "?abc") && matches("abc", "a?c"));

        // The empty pattern stands for the empty name and nothing else.
        assert!(matches("", ""));
        assert!(!matches("a", ""));
        assert!(matches("", "*"));
    }

    #[test]
    fn a_name_says_what_the_file_holds_and_a_clear_name_says_nothing() {
        let held = [
            (".env", "settings"),
            ("backend/.env.staging", "settings"),
            ("~/.ssh/id_ed25519", "SSH keys"),
            ("deploy/id_ed25519", "private key"),
            ("tls/server.pem", "certificate"),
            ("service-account-prod.json", "service account key"),
            ("prod.tfvars", "Terraform"),
            ("~/.aws/credentials", "AWS"),
            ("~/.config/gcloud/credentials.db", "Google Cloud"),
            (".git-credentials", "logins that Git remembers"),
            ("secrets.yaml", "secrets, by its name"),
            (".terraform.tfvars", "Terraform"),
            ("~/.config/gh/hosts.yml", "GitHub CLI"),
            ("~/.config/hub", "GitHub login token"),
            ("~/.kube/config", "tokens"),
            ("infra/prod.tfstate", "what Terraform created"),
            ("infra/prod.tfstate.backup", "an older state"),
        ];
        for (path, what) in held {
            let found = holds(Path::new(path)).unwrap_or_else(|| panic!("{path} should be held back"));
            assert!(found.0.contains(what), "{path}: {} should say {what}", found.0);
        }
        // Source code that shares letters with the list, and the files a project checks in on
        // purpose to show how a secret is used.
        // A project's own file whose name appears inside someone else's store, and the manifests
        // that describe a cluster without carrying its tokens.
        for path in [
            "credentials.rs",
            "src/env/mod.rs",
            ".env.example",
            "keys/id_ed25519.pub",
            "secrets.rs",
            "session.rs",
            "config/gcloud.yml",
            "Keys.md",
            "config/hosts.yml",
            "hosts.yml",
            "deploy/kube/app.yaml",
            "infra/main.tf",
            ".config/settings.json",
        ] {
            assert_eq!(holds(Path::new(path)), None, "{path} should not be held back");
        }
    }

    #[test]
    fn a_heredoc_body_is_data_and_not_a_list_of_files_to_read() {
        // This shape cost a tool call while writing documentation about this very extension: the
        // body names guarded paths, and the line opens no file at all.
        let line = "cat >> notes.md <<'EOF'\nThe guard covers ~/.ssh/id_ed25519 and .env.\nEOF\necho done";
        let scanned = words(&without_heredocs(line));
        assert!(!scanned.iter().any(|word| holds(Path::new(word)).is_some()), "{scanned:?} names nothing the shell reads");
        assert!(scanned.contains(&"notes.md".to_owned()) && scanned.contains(&"done".to_owned()), "what is outside the body is still read: {scanned:?}");

        // A tab-indented body (`<<-`) ends where the shell says it ends.
        let indented = "cat <<-INNER\n\t.env\n\tINNER";
        assert!(words(&without_heredocs(indented)).iter().all(|word| holds(Path::new(word)).is_none()), "{}", without_heredocs(indented));

        // The file named on the command line, before any body, is still the file being read.
        let outside = "cat ~/.ssh/id_ed25519 <<'EOF'\nhello\nEOF";
        assert!(words(&without_heredocs(outside)).iter().any(|word| holds(Path::new(word)).is_some()), "{outside} should still be held back");

        // A body that never ends is not a licence to stop looking at the line.
        let unterminated = "cat <<'EOF'\n~/.ssh/id_ed25519";
        assert!(words(&without_heredocs(unterminated)).iter().any(|word| holds(Path::new(word)).is_some()), "an unterminated body stays held");
    }

    #[test]
    fn a_herestring_is_not_a_heredoc_and_a_delimiter_is_read_where_it_is_written() {
        assert_eq!(heredoc_opening(r#"grep x <<< "$HOME/.ssh/id_ed25519""#), None, "a herestring hands in one word, on the line");
        assert_eq!(heredoc_opening("cat <<'EOF'").as_deref(), Some("EOF"));
        assert_eq!(heredoc_opening("cat <<-INNER").as_deref(), Some("INNER"));
        assert_eq!(heredoc_opening("echo 2<<LOG").as_deref(), Some("LOG"));
        assert_eq!(heredoc_opening("cargo test"), None);
    }

    #[test]
    fn a_project_of_its_own_is_not_another_projects_saved_conversations() {
        // `.tau/sessions` is Tau's own store. A project with a `sessions/` folder of its own — a web
        // app's login code, most likely — is not holding other people's conversations.
        assert!(holds(Path::new("/home/me/.tau/sessions/2026-12-02-abcd.jsonl")).is_some(), "Tau's own sessions should be held back");
        for path in ["src/sessions/mod.rs", "app/sessions/store.py", "docs/sessions.md"] {
            assert_eq!(holds(Path::new(path)), None, "{path} is a project's own code");
        }
    }

    #[test]
    fn a_guarded_file_is_found_wherever_in_the_line_it_appears() {
        // The file may be named with its directory, in quotes, as the only argument, or behind an
        // option, and each is the same file.
        for line in [
            "cat .env",
            "cat backend/.env",
            "cat './backend/.env'",
            "head -n 5 ~/.aws/credentials",
            "strings \"id_ed25519\"",
            "cp .env /tmp/keep",
            "git add .env",
            "base64 secrets.json",
        ] {
            let words = words(line);
            let named = words.iter().any(|word| holds(Path::new(word.as_str())).is_some());
            assert!(named, "{line} should name a guarded file among {:?}", words);
        }
        // The words that only look like the guarded ones, and the ones that say nothing about any
        // file at all.
        for line in ["ls -la", "cargo test", "grep -rn TODO src", "git commit -m 'update the env handling'", "echo secrets.md > notes.txt"] {
            let words = words(line);
            assert!(words.iter().all(|word| holds(Path::new(word.as_str())).is_none()), "{line} names no guarded file and should not: {:?}", words);
        }
    }

    #[test]
    fn a_quoted_word_is_one_word_and_a_variable_is_not_a_path() {
        let split = |line: &str| words(line);
        assert_eq!(split("cat -n .env"), ["cat", "-n", ".env"]);
        // Text in quotes stays one word, so a message that mentions a file is not a line naming it.
        assert_eq!(split("git commit -m 'update .env handling'"), ["git", "commit", "-m", "update .env handling"]);
        // A redirect is no word of its own.
        assert_eq!(split("echo x >.env"), ["echo", "x", ".env"]);
        assert_eq!(split("cp $HOME/.env /tmp"), ["cp", "HOME/.env", "/tmp"]);
        assert_eq!(split(""), Vec::<String>::new());
    }
}
