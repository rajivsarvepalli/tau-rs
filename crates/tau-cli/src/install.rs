//! `tau install`: build a tau that has an extension compiled in.
//!
//! Extensions are Rust crates, so adding one means building a binary. Tau keeps a small
//! generated crate under `~/.tau/extensions/host` whose `main` passes the installed
//! extensions to [`crate::main_with`], builds it with cargo, and puts the result at
//! `~/.tau/bin/tau`. The stock `tau` starts that binary when it exists, so the command you
//! type stays the same.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;

use serde_json::{Value, json};
use tau_coding::Extension;
use tau_coding::fsutil::{plain_path, write_private_atomic};
use tau_coding::paths::TauPaths;
use tau_coding::system_prompt::DocsPaths;

use crate::output::say;

/// Set to keep the stock binary from starting the installed build.
const NO_HANDOVER_ENV: &str = "TAU_NO_HANDOVER";
/// The first argument of an installed build that the stock binary started, so that it is not
/// started a second time. It is an argument and not a variable because the environment is
/// inherited: a `tau` that the agent runs in its shell is handed over like any other.
pub(crate) const HANDED_OVER: &str = "--handed-over";
/// The Tau source tree to build against, when it is not where this binary was built.
const SOURCE_ENV: &str = "TAU_SOURCE";
const TAU_CRATES: [&str; 4] = ["tau-ai", "tau-agent", "tau-coding", "tau-cli"];

/// An extension crate that is part of the installed build.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Installed {
    /// The crate's package name.
    name: String,
    /// What was given to `tau install`.
    source: String,
    /// The directory of the crate.
    path: PathBuf,
}

#[derive(Debug, Default)]
struct Registry {
    extensions: Vec<Installed>,
    /// Entries the reader could not make an extension of, kept as they were read so the next write
    /// puts them back. One record missing a field must not cost a person the record of everything
    /// else they installed.
    unknown: Vec<Value>,
    /// The Tau version the installed build was made with.
    built_for: Option<String>,
    /// There is a registry file and it cannot be read or parsed at all. This is not "nothing is
    /// installed", and writing over it would make whatever this command adds the only extension the
    /// person ever had.
    unreadable: Option<String>,
}

impl Registry {
    /// What to say about the record itself, which is a different thing from what is in it.
    fn problem(&self) -> Option<&str> {
        self.unreadable.as_deref()
    }

    /// The error for a record that is there and unusable. Asked before any work is done, rather
    /// than at the write that would undo it: `tau install` clones and runs a release build, and
    /// finding out afterwards wastes all of it to save nothing.
    fn unusable(&self) -> Option<String> {
        Some(format!("{} Nothing was changed: mend that file, or move it aside and install again.", self.problem()?))
    }
}

fn registry_file(paths: &TauPaths) -> PathBuf {
    paths.extensions_dir().join("installed.json")
}

fn installed_binary(paths: &TauPaths) -> PathBuf {
    paths.home.join("bin").join(if cfg!(windows) { "tau.exe" } else { "tau" })
}

fn read_registry(paths: &TauPaths) -> Registry {
    let file = registry_file(paths);
    let unreadable = |why: String| Registry { unreadable: Some(why), ..Default::default() };
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Registry::default(),
        Err(error) => return unreadable(format!("could not read {}: {error}", file.display())),
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => return unreadable(format!("{} is not readable JSON: {error}", file.display())),
    };
    let text_of = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    // A list that is not a list is not an empty list either.
    if let Some(entries) = value.get("extensions").filter(|entries| !entries.is_null() && !entries.is_array()) {
        return unreadable(format!("{} names extensions as {entries}", file.display()));
    }
    let mut unknown = Vec::new();
    let extensions: Vec<Installed> = value["extensions"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|item| {
                    let fields = |item: &Value| {
                        Some(Installed { name: text_of(item, "name")?, source: text_of(item, "source")?, path: PathBuf::from(text_of(item, "path")?) })
                    };
                    fields(item).or_else(|| {
                        unknown.push(item.clone());
                        None
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Registry { extensions, unknown, built_for: text_of(&value, "builtFor"), unreadable: None }
}

/// Why the record of installed extensions cannot be used, if it cannot. `tau doctor` asks this, so
/// the person hears about a damaged record before a `tau install` has to refuse to write over it.
pub fn registry_problem(paths: &TauPaths) -> Option<String> {
    read_registry(paths).problem().map(str::to_owned)
}

fn write_registry(paths: &TauPaths, registry: &Registry) -> Result<(), String> {
    if let Some(error) = registry.unusable() {
        return Err(error);
    }
    let extensions: Vec<Value> = registry
        .extensions
        .iter()
        .map(|item| json!({"name": item.name, "source": item.source, "path": item.path}))
        .chain(registry.unknown.iter().cloned())
        .collect();
    let text = serde_json::to_string_pretty(&json!({"extensions": extensions, "builtFor": registry.built_for})).unwrap_or_default();
    write_private_atomic(&registry_file(paths), format!("{text}\n").as_bytes())
        .map_err(|error| format!("could not write {}: {error}", registry_file(paths).display()))
}

/// Start the installed build in place of this one, when there is one that matches.
///
/// Returns `None` to carry on in this process: there is no installed build, this *is* it,
/// or it was built for another version.
pub fn hand_over_to_installed_build(_extensions: &[Arc<dyn Extension>]) -> Option<ExitCode> {
    if std::env::var_os(NO_HANDOVER_ENV).is_some() || std::env::args_os().nth(1).is_some_and(|first| first == HANDED_OVER) {
        return None;
    }
    let paths = TauPaths::from_env().ok()?;
    let installed = plain_path(&installed_binary(&paths).canonicalize().ok()?);
    if plain_path(&std::env::current_exe().ok()?.canonicalize().ok()?) == installed {
        return None;
    }
    let registry = read_registry(&paths);
    if registry.extensions.is_empty() {
        return None;
    }
    if registry.built_for.as_deref() != Some(env!("CARGO_PKG_VERSION")) {
        eprintln!(
            "tau: the installed extensions were built for tau {}; this is {}. Run `tau install` to rebuild them. Continuing without them.",
            registry.built_for.as_deref().unwrap_or("an unknown version"),
            env!("CARGO_PKG_VERSION")
        );
        return None;
    }
    let mut command = Command::new(&installed);
    command.arg(HANDED_OVER).args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // On success this never returns: the installed build takes over the process.
        let error = command.exec();
        eprintln!("tau: could not start {}: {error}. Continuing without extensions.", installed.display());
        None
    }
    #[cfg(not(unix))]
    {
        match command.status() {
            Ok(status) => Some(ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1))),
            Err(error) => {
                eprintln!("tau: could not start {}: {error}. Continuing without extensions.", installed.display());
                None
            }
        }
    }
}

/// The root of the Tau source tree the installed build is compiled against.
fn source_root() -> Result<PathBuf, String> {
    let root = match std::env::var_os(SOURCE_ENV) {
        Some(root) => PathBuf::from(root),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
    };
    let root = root
        .canonicalize()
        .map(|root| plain_path(&root))
        .map_err(|_| format!("building extensions needs the Tau source tree, which is not at {}. Set {SOURCE_ENV} to a checkout of Tau.", root.display()))?;
    if !root.join("crates/tau-cli/Cargo.toml").is_file() {
        return Err(format!("{} is not a Tau source tree. Set {SOURCE_ENV} to a checkout of Tau.", root.display()));
    }
    Ok(root)
}

/// Tau's own documentation, when the source tree this binary knows of is still there. The
/// agent is told where it is, so that it can answer questions about Tau.
pub fn documentation() -> Option<DocsPaths> {
    DocsPaths::in_source_tree(&source_root().ok()?)
}

fn cargo_metadata(crate_dir: &Path) -> Result<Value, String> {
    let manifest = crate_dir.join("Cargo.toml");
    if !manifest.is_file() {
        return Err(format!("{} has no Cargo.toml: an extension is a Rust crate", crate_dir.display()));
    }
    let output = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1", "--manifest-path"])
        .arg(&manifest)
        .output()
        .map_err(|error| format!("could not run cargo: {error}. Extensions are built with the Rust toolchain; install it from https://rustup.rs"))?;
    if !output.status.success() {
        return Err(format!("cargo could not read {}:\n{}", manifest.display(), String::from_utf8_lossy(&output.stderr).trim()));
    }
    serde_json::from_slice(&output.stdout).map_err(|error| format!("cargo metadata was not understood: {error}"))
}

/// What the host crate needs to know about an extension crate.
struct ExtensionCrate {
    name: String,
    /// `[patch]` tables the host needs so the extension and Tau share one copy of Tau's
    /// crates: the source the extension names, and the crates it takes from there.
    patches: Vec<(String, Vec<String>)>,
}

fn inspect(crate_dir: &Path, tau_source: &Path) -> Result<ExtensionCrate, String> {
    let metadata = cargo_metadata(crate_dir)?;
    let manifest = plain_path(&crate_dir.join("Cargo.toml").canonicalize().map_err(|error| error.to_string())?);
    let package = metadata["packages"]
        .as_array()
        .and_then(|packages| packages.iter().find(|package| package["manifest_path"].as_str().map(Path::new) == Some(manifest.as_path())))
        .ok_or_else(|| format!("{} does not define a package", manifest.display()))?;
    let name = package["name"].as_str().unwrap_or_default().to_owned();
    let is_library = |target: &Value| target["kind"].as_array().is_some_and(|kinds| kinds.iter().any(|kind| kind == "lib" || kind == "rlib"));
    if !package["targets"].as_array().is_some_and(|targets| targets.iter().any(is_library)) {
        return Err(format!("{name} has no library target. An extension is a library with `pub fn extension() -> Arc<dyn Extension>`"));
    }
    let mut patches: Vec<(String, Vec<String>)> = Vec::new();
    for dependency in package["dependencies"].as_array().into_iter().flatten() {
        let Some(crate_name) = dependency["name"].as_str().filter(|name| TAU_CRATES.contains(name)) else { continue };
        match dependency["source"].as_str() {
            // A path dependency must be this very source tree, or there would be two Taus.
            None => {
                // Cargo's own answer is a plain path; what this compares against was made
                // plainly too. On Windows neither may carry the `\\?\` a canonicalize can give.
                let path = dependency["path"].as_str().map(PathBuf::from).and_then(|path| path.canonicalize().ok()).map(|path| plain_path(&path));
                if path.as_deref() != Some(tau_source.join("crates").join(crate_name).as_path()) {
                    return Err(format!("{name} depends on a copy of {crate_name} outside {}. Point it at this source tree.", tau_source.display()));
                }
            }
            Some(source) => {
                let table = match source.strip_prefix("git+") {
                    Some(url) => url.split(['?', '#']).next().unwrap_or(url).to_owned(),
                    None => "crates-io".to_owned(),
                };
                match patches.iter_mut().find(|(existing, _)| *existing == table) {
                    Some((_, crates)) => crates.push(crate_name.to_owned()),
                    None => patches.push((table, vec![crate_name.to_owned()])),
                }
            }
        }
    }
    Ok(ExtensionCrate { name, patches })
}

/// A path as Cargo wants it in a manifest: in quotes, with a backslash written as one, and on
/// Windows with `/` between the parts. Cargo takes `/` on every platform, and a generated file
/// that reads `C:\\Users\\you\\.tau\\...` is harder to look at than one that does not.
fn toml_string(path: &Path) -> String {
    let text = path.display().to_string();
    #[cfg(windows)]
    let text = text.replace('\\', "/");
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Write the generated crate whose `main` starts Tau with the installed extensions.
fn write_host(host: &Path, tau_source: &Path, extensions: &[(Installed, ExtensionCrate)]) -> Result<(), String> {
    let crate_path = |name: &str| toml_string(&tau_source.join("crates").join(name));
    let mut manifest = String::from(
        "# Generated by `tau install`. It is rewritten on every install.\n[package]\nname = \"tau-host\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n\
         [[bin]]\nname = \"tau\"\npath = \"src/main.rs\"\n\n[dependencies]\n",
    );
    manifest.push_str(&format!("tau-cli = {{ path = {} }}\n", crate_path("tau-cli")));
    for (installed, _) in extensions {
        manifest.push_str(&format!("{} = {{ path = {} }}\n", installed.name, toml_string(&installed.path)));
    }
    let mut tables: Vec<(String, Vec<String>)> = Vec::new();
    for (table, crates) in extensions.iter().flat_map(|(_, inspected)| inspected.patches.iter()) {
        match tables.iter_mut().find(|(existing, _)| existing == table) {
            Some((_, known)) => known.extend(crates.iter().filter(|name| !known.contains(name)).cloned().collect::<Vec<_>>()),
            None => tables.push((table.clone(), crates.clone())),
        }
    }
    for (table, crates) in tables {
        let header = if table == "crates-io" { "[patch.crates-io]".to_owned() } else { format!("[patch.\"{table}\"]") };
        manifest.push_str(&format!("\n{header}\n"));
        for name in crates {
            manifest.push_str(&format!("{name} = {{ path = {} }}\n", crate_path(&name)));
        }
    }
    // Its own workspace, so cargo does not look for one in the directories above.
    manifest.push_str("\n[workspace]\n\n[profile.release]\nstrip = true\n");

    let mut main = String::from(
        "//! Generated by `tau install`. It is rewritten on every install.\n\nfn main() -> std::process::ExitCode {\n    let mut extensions = tau_cli::builtin_extensions();\n",
    );
    for (installed, _) in extensions {
        main.push_str(&format!("    extensions.push({}::extension());\n", installed.name.replace('-', "_")));
    }
    main.push_str("    tau_cli::main_with(extensions)\n}\n");

    let write = |path: PathBuf, text: String| {
        std::fs::create_dir_all(path.parent().unwrap_or(host))
            .and_then(|()| std::fs::write(&path, text))
            .map_err(|error| format!("could not write {}: {error}", path.display()))
    };
    write(host.join("Cargo.toml"), manifest)?;
    write(host.join("src/main.rs"), main)?;
    // Start from the versions Tau itself was built and tested with. Cargo keeps them and
    // adds only what the extensions need on top. Without this the build would take the
    // newest version of everything on the day it runs.
    let lock = tau_source.join("Cargo.lock");
    match std::fs::copy(&lock, host.join("Cargo.lock")) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not copy {}: {error}", lock.display())),
    }
}

/// Build the host crate and put the binary in place.
fn build(paths: &TauPaths, registry: &mut Registry) -> Result<(), String> {
    let binary = installed_binary(paths);
    if registry.extensions.is_empty() {
        // Nothing left to add: the stock tau is the whole story again.
        let _ = std::fs::remove_file(&binary);
        registry.built_for = None;
        return write_registry(paths, registry);
    }
    let tau_source = source_root()?;
    // Say which extension is the problem, and how to get rid of it, before anything reads its
    // manifest. A registry entry whose source has been deleted — an example removed from the repository,
    // a machine that pulled a new version — is otherwise a raw `No such file or directory` from deep in
    // `cargo metadata`, and it fails *every* rebuild from then on, not just the one that tripped over
    // it. Nothing is dropped silently: an extension the person installed is a thing they asked the agent
    // to have, and the ones that guard the filesystem must not vanish because a path moved.
    if let Some(stale) = registry.extensions.iter().find(|installed| !installed.path.is_dir()) {
        return Err(format!(
            "{} was installed from {}, which no longer exists. Run `tau uninstall {}` to drop it, or install the replacement and it will take its place.",
            stale.name,
            stale.path.display(),
            stale.name
        ));
    }
    let mut inspected = Vec::new();
    for installed in &registry.extensions {
        inspected.push((installed.clone(), inspect(&installed.path, &tau_source)?));
    }
    let host = paths.extensions_dir().join("host");
    write_host(&host, &tau_source, &inspected)?;
    let target = paths.extensions_dir().join("target");
    eprintln!("Building tau with: {}", registry.extensions.iter().map(|item| item.name.as_str()).collect::<Vec<_>>().join(", "));
    let status = Command::new("cargo")
        .args(["build", "--release", "--manifest-path"])
        .arg(host.join("Cargo.toml"))
        .env("CARGO_TARGET_DIR", &target)
        .stdin(Stdio::null())
        .status()
        .map_err(|error| format!("could not run cargo: {error}"))?;
    if !status.success() {
        return Err("the build failed; the installed tau was left as it was".to_owned());
    }
    let built = target.join("release").join(if cfg!(windows) { "tau.exe" } else { "tau" });
    let staged = binary.with_extension("new");
    let place = || {
        std::fs::create_dir_all(binary.parent().unwrap_or(&paths.home))?;
        std::fs::copy(&built, &staged)?;
        std::fs::rename(&staged, &binary)
    };
    place().map_err(|error| format!("could not install {}: {error}", binary.display()))?;
    registry.built_for = Some(env!("CARGO_PKG_VERSION").to_owned());
    write_registry(paths, registry)?;
    say!("Built {}", binary.display());
    say!("`tau` starts it from now on. To use it directly, put {} on your PATH.", binary.parent().unwrap_or(&paths.home).display());
    Ok(())
}

/// A Git repository to take an extension from, and the tag, branch or commit to use.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GitSource {
    url: String,
    reference: Option<String>,
}

/// How the address of a Git repository starts.
const GIT_ADDRESSES: [&str; 6] = ["https://", "http://", "ssh://", "git://", "file://", "git@"];

/// Read what was given to `tau install` as a Git source. `None` means it is a directory.
///
/// A Git source is an address Git understands, or the short form `git:host/owner/repo`.
/// For GitHub the `git:` may be left out, when there is no directory of that name.
/// `@name` at its end names a tag, a branch or a commit.
fn git_source(source: &str) -> Result<Option<GitSource>, String> {
    let short = source.strip_prefix("git:");
    let given = short.unwrap_or(source);
    let is_address = GIT_ADDRESSES.iter().any(|start| given.starts_with(start));
    let bare_github = source.starts_with("github.com/") && !Path::new(source).exists();
    if short.is_none() && !is_address && !bare_github {
        return Ok(None);
    }
    // An `@` before the last `/` or `:` belongs to the address, as in `git@host:owner/repo`.
    let (address, reference) = match given.rfind('@') {
        Some(at) if given.rfind(['/', ':']).is_some_and(|separator| at > separator) => (&given[..at], Some(&given[at + 1..])),
        _ => (given, None),
    };
    if reference.is_some_and(|reference| reference.is_empty() || reference.starts_with('-') || reference.contains(char::is_whitespace)) {
        return Err(format!("{source}: what follows the @ is not a tag, a branch or a commit"));
    }
    let url = if is_address {
        address.to_owned()
    } else if address.split('/').count() >= 3 && address.split('/').next().is_some_and(|host| host.contains('.')) {
        format!("https://{address}")
    } else {
        return Err(format!("{source} is not a Git source. Write git:host/owner/repo, or the address of the repository"));
    };
    Ok(Some(GitSource { url, reference: reference.map(str::to_owned) }))
}

/// What every git call is given, before its subcommand.
///
/// `core.longpaths` is Git for Windows' own answer to the 260-character limit. A clone folder is
/// `~/.tau/extensions/src/<name>`, and `<name>` is the whole source written with anything a file
/// system dislikes turned into `%` and its code: a long address, plus a pack file's `.keep` beside
/// it, passes the limit on a machine where nothing else is long. Unix git ignores the setting.
const GIT_SETTINGS: [&str; 2] = ["-c", "core.longpaths=true"];

/// Run git. `shown` says whether its own output goes to the terminal.
///
/// A git that failed and said nothing is the thing that costs an afternoon, so when its output
/// was not shown as it happened it is taken back and put into the message.
fn git(arguments: &[&str], shown: bool) -> Result<(), String> {
    let mut command = Command::new("git");
    command.args(GIT_SETTINGS).args(arguments).stdin(Stdio::null());
    if shown {
        return match command.stdout(Stdio::inherit()).stderr(Stdio::inherit()).status() {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!("git {} failed ({status})", arguments.join(" "))),
            Err(error) => Err(format!("could not run git: {error}")),
        };
    }
    let output = command.output().map_err(|error| format!("could not run git: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let said = |bytes: &Vec<u8>| clean_last_line(&String::from_utf8_lossy(bytes));
    let mut reason = said(&output.stderr);
    if reason.is_empty() {
        reason = said(&output.stdout);
    }
    let code = output.status.code().map(|code| format!(" with code {code}")).unwrap_or_default();
    Err(format!("git {} failed{code}: {reason}", arguments.join(" ")))
}

/// The last thing git wrote, which is the line that carries the reason. Progress is written over
/// carriage returns and ends with a newline, so both are taken as ends of a line here.
fn clean_last_line(text: &str) -> String {
    text.split(['\n', '\r']).rev().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default().to_owned()
}

/// How long the name of a clone folder may be. A folder of its own is what keeps two sources
/// apart, but a name at the limit leaves a file system's own length for everything git puts
/// inside it -- `.git/objects/pack/pack-<40 hex>.keep` is 55 characters on its own -- so this is
/// measured against the path, not just against the 255 a single name may be.
const LONGEST_CLONE_NAME: usize = 110;

/// The name of the folder a source is cloned into. Every character that is not a letter, a
/// digit, `.`, `-` or `_` is written as `%` and its code, so two sources never share a name.
/// A pinned source has a clone of its own, so that pinning one install moves no other.
fn clone_name(source: &GitSource) -> String {
    let written = |text: &str| {
        let mut name = String::new();
        for byte in text.bytes() {
            match byte {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_' => name.push(char::from(byte)),
                other => name.push_str(&format!("%{other:02X}")),
            }
        }
        name
    };
    let url = written(source.url.strip_suffix(".git").unwrap_or(&source.url));
    let name = match &source.reference {
        Some(reference) => format!("{url}@{}", written(reference)),
        None => url,
    };
    if name.len() <= LONGEST_CLONE_NAME {
        return name;
    }
    // A file system takes names up to 255 bytes. A longer one is cut to its end, which
    // names the repository, behind a number worked out from the whole of it.
    let number = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3));
    format!("{number:016x}-{}", &name[name.len() - (LONGEST_CLONE_NAME - 17)..])
}

/// The address a clone's `origin` remote points to, or `None` if that cannot be read.
fn cloned_from(shown: &str) -> Option<String> {
    let output =
        Command::new("git").args(GIT_SETTINGS).args(["-C", shown, "remote", "get-url", "origin"]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Clone a Git repository of an extension, or bring the clone that is there up to date.
///
/// Two different sources are meant never to share a clone folder (see [`clone_name`]), but a
/// file system that folds case or strips a trailing character, or a name an older build of
/// this scheme wrote differently, can still put one here. Building and running whatever is
/// in it without checking would do that silently for the wrong source.
fn fetch(paths: &TauPaths, source: &GitSource) -> Result<PathBuf, String> {
    // A path handed to `git` is written the way a person would write it: `git` answers
    // `Invalid argument` for a `\\?\` verbatim path on Windows, which is what a canonicalized
    // temporary directory looks like there.
    let directory = plain_path(&paths.extensions_dir().join("src").join(clone_name(source)));
    let shown = directory.display().to_string();
    let cloned = directory.join(".git").is_dir();
    if cloned {
        if let Some(remote) = cloned_from(&shown)
            && remote != source.url
        {
            return Err(format!("{shown} already holds a clone of {remote}, not {}. Move it out of the way and run this again.", source.url));
        }
    } else {
        std::fs::create_dir_all(directory.parent().unwrap_or(&directory)).map_err(|error| error.to_string())?;
    }
    let Some(reference) = &source.reference else {
        return match cloned {
            true => git(&["-C", &shown, "pull", "--ff-only"], true),
            false => git(&["clone", "--depth", "1", "--", &source.url, &shown], true),
        }
        .map(|()| directory);
    };
    // The whole history: a tag or a commit may be anywhere in it. A clone that is there
    // gets the branches as they are now. Its tags are left as they are: a tag that the
    // repository has moved since does not move the pin.
    match cloned {
        true => git(&["-C", &shown, "fetch", "origin"], true)?,
        false => git(&["clone", "--", &source.url, &shown], true)?,
    }
    // A branch is taken as the repository has it now, a tag or a commit by its name.
    let branch = format!("origin/{reference}");
    let target = if git(&["-C", &shown, "rev-parse", "--verify", "--quiet", &format!("{branch}^{{commit}}")], false).is_ok() { &branch } else { reference };
    git(&["-C", &shown, "checkout", "--quiet", "--detach", target], false)
        .map_err(|_| format!("{} has no tag, branch or commit named {reference}", source.url))?;
    Ok(directory)
}

pub fn install(paths: &TauPaths, source: Option<&str>, force: bool) -> Result<ExitCode, String> {
    let mut registry = read_registry(paths);
    if let Some(error) = registry.unusable() {
        return Err(error);
    }
    let Some(source) = source else {
        if registry.extensions.is_empty() {
            return Err("nothing is installed. Give a directory or a Git URL of an extension crate".to_owned());
        }
        build(paths, &mut registry)?;
        return Ok(ExitCode::SUCCESS);
    };
    let path = match git_source(source)? {
        Some(git) => fetch(paths, &git)?,
        None => PathBuf::from(source),
    };
    let path = path.canonicalize().map(|path| plain_path(&path)).map_err(|error| format!("could not open {}: {error}", path.display()))?;
    let name = inspect(&path, &source_root()?)?.name;
    if let Some(existing) = registry.extensions.iter().position(|item| item.name == name) {
        if !force && registry.extensions[existing].path != path {
            return Err(format!("an extension named {name} is already installed from {}. Use --force to replace it", registry.extensions[existing].source));
        }
        registry.extensions.remove(existing);
    }
    let previous = read_registry(paths);
    registry.extensions.push(Installed { name: name.clone(), source: source.to_owned(), path });
    if let Err(error) = build(paths, &mut registry) {
        // A failed build must not leave the list claiming an extension that is not in the binary.
        write_registry(paths, &previous)?;
        return Err(error);
    }
    say!("Installed {name}.");
    Ok(ExitCode::SUCCESS)
}

pub fn uninstall(paths: &TauPaths, name: &str) -> Result<ExitCode, String> {
    let mut registry = read_registry(paths);
    if let Some(error) = registry.unusable() {
        return Err(error);
    }
    let before = registry.extensions.len();
    registry.extensions.retain(|item| item.name != name);
    if registry.extensions.len() == before {
        return Err(format!("no extension named {name} is installed. `tau extensions` lists them"));
    }
    build(paths, &mut registry)?;
    say!("Removed {name}.");
    Ok(ExitCode::SUCCESS)
}

/// One extension's contribution to what the model is sent, in tools and the estimate of their
/// descriptions and argument schemas.
#[derive(Debug)]
struct ToolCost {
    name: String,
    tools: Vec<String>,
    tokens: u64,
}

/// Gather what every extension in this build registers, and add up the tools by who registered
/// them. Registration is what a session does when it opens, so nothing here is a special case
/// invented for the listing; a problem found on the way is reported by the session's own path and
/// is not this command's to hide.
fn tool_costs(registrations: &tau_coding::extensions::Registrations) -> Vec<ToolCost> {
    let mut costs: Vec<ToolCost> = Vec::new();
    for sourced in &registrations.tools {
        if let Some(cost) = costs.iter_mut().find(|cost| cost.name == sourced.source) {
            cost.tools.push(sourced.tool.name.clone());
            cost.tokens += tau_coding::context_window::estimate_tool_tokens(&sourced.tool);
        } else {
            costs.push(ToolCost {
                name: sourced.source.clone(),
                tools: vec![sourced.tool.name.clone()],
                tokens: tau_coding::context_window::estimate_tool_tokens(&sourced.tool),
            });
        }
    }
    costs.sort_by(|left, right| left.name.cmp(&right.name));
    costs
}

/// The system-prompt text extensions add, which no tool carries: guidelines and sections. It is
/// one figure rather than a per-extension breakdown, because guidelines are stored as plain text
/// with no source on them, and a number invented by splitting that list by hand would be a guess
/// wearing a name.
fn prompt_tokens(registrations: &tau_coding::extensions::Registrations) -> u64 {
    use tau_coding::context_window::estimate_text_tokens;
    registrations.guidelines.iter().map(|guideline| estimate_text_tokens(guideline)).sum::<u64>()
        + registrations
            .sections
            .iter()
            .map(|section| estimate_text_tokens(&section.body) + section.title.as_deref().map(estimate_text_tokens).unwrap_or_default())
            .sum::<u64>()
}

/// Tokens, written the way a person reads a cost rather than a count.
fn format_tokens(tokens: u64) -> String {
    if tokens < 1000 { format!("~{tokens} tok") } else { format!("~{:.1}k tok", tokens as f64 / 1000.0) }
}

pub fn list(
    paths: &TauPaths,
    cwd: &Path,
    extensions: &[Arc<dyn Extension>],
    off: &[tau_coding::extensions::Excluded],
    as_json: bool,
) -> Result<ExitCode, String> {
    let registry = read_registry(paths);
    // The names in `off` are what a run would leave out; they are shown apart from the build's
    // list rather than subtracted from it, because `tau extensions` is where a person looks to see
    // what the binary has, and an extension that is off is still in it.
    let running: Vec<&str> = extensions.iter().map(|extension| extension.name()).collect();
    let turned_off: Vec<&str> = off.iter().map(|excluded| excluded.name.as_str()).collect();
    // Registered once: an extension's `register` may set up state of its own, and running it
    // twice to draw two tables would be lying about what a session does.
    let registrations = tau_coding::extensions::collect_registrations(extensions, cwd, paths);
    let costs = tool_costs(&registrations);
    let prompt = prompt_tokens(&registrations);
    if as_json {
        let installed: Vec<Value> = registry.extensions.iter().map(|item| json!({"name": item.name, "source": item.source, "path": item.path})).collect();
        let exclusions: Vec<Value> = off.iter().map(|excluded| json!({"name": excluded.name, "source": excluded.source})).collect();
        let by_extension: Vec<Value> = costs.iter().map(|cost| json!({"name": cost.name, "tools": cost.tools, "estimatedTokens": cost.tokens})).collect();
        let listed = json!({
            "inThisTau": running,
            "off": exclusions,
            "installed": installed,
            "toolCosts": by_extension,
            "promptTokensFromExtensions": prompt,
            "builtFor": registry.built_for,
            "registryProblem": registry.problem(),
        });
        say!("{}", serde_json::to_string_pretty(&listed).unwrap_or_default());
        return Ok(ExitCode::SUCCESS);
    }
    say!("In this tau: {}", if running.is_empty() { "none".to_owned() } else { running.join(", ") });
    if !costs.is_empty() {
        // A tool's description and argument schema go to the model on every request of every
        // session that has the extension, whether or not the model ever calls it. That is the cost
        // of installing one, and until now it was invisible: `tau extensions` named what you had
        // and `/tools` named what each tool did, and neither said what any of it weighed.
        say!("What they cost the model on every request:");
        for cost in &costs {
            let plural = if cost.tools.len() == 1 { "tool" } else { "tools" };
            say!("  {:<14} {} {}, {:<8} {}", cost.name, cost.tools.len(), plural, format_tokens(cost.tokens), cost.tools.join(", "));
        }
        if prompt > 0 {
            say!("  {:<14} {:<13} {}", "prompt text", format_tokens(prompt), "guidelines and sections, every request");
        }
    }
    if !turned_off.is_empty() {
        say!("Left out by your settings: {}", turned_off.join(", "));
        for excluded in off {
            say!("  {}  off in {}", excluded.name, excluded.source);
        }
        say!("  (`off` lists do not uninstall; the extension is still in this tau.)");
    }
    if let Some(why) = registry.problem() {
        say!("The record of installed extensions is there and cannot be used: {why}");
        say!("`tau install` and `tau uninstall` will change nothing until it is mended or moved aside.");
    } else if registry.extensions.is_empty() {
        say!("Installed: none. Add one with `tau install <directory or Git URL>`.");
    } else {
        say!("Installed (built for tau {}):", registry.built_for.as_deref().unwrap_or("?"));
        for item in &registry.extensions {
            say!("  {}  {}", item.name, item.source);
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::extensions::ExtensionApi;

    /// An extension that exists only to have a cost measured.
    struct Costly;

    impl Extension for Costly {
        fn name(&self) -> &str {
            "costly"
        }

        fn register(&self, api: &mut ExtensionApi<'_>) {
            let quiet = |_arguments: tau_ai::JsonObject, _context: tau_agent::ToolContext| async move { Ok(tau_agent::AgentToolResult::text("ok")) };
            api.register_tool(tau_agent::AgentTool::new("one", "the short one", serde_json::json!({}), quiet));
            api.register_tool(tau_agent::AgentTool::new("two", "a long description of what this does. ".repeat(20), serde_json::json!({}), quiet));
            api.add_prompt_guideline("Always call `two` before `one`.");
        }
    }

    #[test]
    fn the_cost_of_an_extension_names_its_tools_and_their_weight() {
        let root = tempfile::tempdir().unwrap();
        let paths = tau_coding::paths::TauPaths::new(root.path().join(".tau"), root.path().join(".agents"));
        let registrations = tau_coding::extensions::collect_registrations(&[Arc::new(Costly)], root.path(), &paths);

        let costs = tool_costs(&registrations);
        assert_eq!(costs.len(), 1, "one extension, one row");
        assert_eq!(costs[0].name, "costly");
        assert_eq!(costs[0].tools, ["one", "two"], "the tools are named so a person can spot the heavy one");
        // The long description is the one with weight in it; a listing that added both up without
        // telling them apart would not help anyone decide what to turn off.
        assert!(costs[0].tokens > 60, "{} tokens for a 900-character description", costs[0].tokens);
        assert!(prompt_tokens(&registrations) > 0, "the guideline is text the model is sent as well");
        assert!(format_tokens(318).starts_with("~318"), "{}", format_tokens(318));
        assert_eq!(format_tokens(1234), "~1.2k tok", "a four-figure cost is read in thousands");
    }

    #[test]
    fn a_source_is_a_directory_or_a_git_repository_with_or_without_a_pin() {
        let read = |source: &str| git_source(source).unwrap().map(|git| (git.url, git.reference));
        let pinned = |url: &str, reference: &str| Some((url.to_owned(), Some(reference.to_owned())));
        let latest = |url: &str| Some((url.to_owned(), None));
        assert_eq!(read("extensions/examples/shapes"), None);
        assert_eq!(read("./a@b"), None, "a directory may have an @ in its name");
        assert_eq!(read("https://example.com/owner/repo.git"), latest("https://example.com/owner/repo.git"));
        assert_eq!(read("https://example.com/owner/repo@v1.2"), pinned("https://example.com/owner/repo", "v1.2"));
        assert_eq!(read("https://user@example.com/owner/repo"), latest("https://user@example.com/owner/repo"));
        assert_eq!(read("git@example.com:owner/repo.git"), latest("git@example.com:owner/repo.git"));
        assert_eq!(read("git@example.com:owner/repo@main"), pinned("git@example.com:owner/repo", "main"));
        assert_eq!(read("git:github.com/owner/repo"), latest("https://github.com/owner/repo"));
        assert_eq!(read("github.com/owner/repo@v2"), pinned("https://github.com/owner/repo", "v2"), "for GitHub the git: may be left out");
        assert_eq!(read("example.com/owner/repo"), None, "any other host without git: is a directory");
        assert_eq!(read("git:example.com/owner/repo@0a1b2c3"), pinned("https://example.com/owner/repo", "0a1b2c3"));
        assert_eq!(read("git:ssh://example.com/owner/repo"), latest("ssh://example.com/owner/repo"));
        for wrong in ["git:", "git:owner/repo", "git:localhost/owner/repo", "https://example.com/owner/repo@", "git:example.com/owner/repo@--help"] {
            assert!(git_source(wrong).is_err(), "{wrong}");
        }
        // An incomplete short form is refused here, with what to write; the Python version
        // takes it and fails when it clones.
        assert!(git_source("github.com/owner").is_err());
        // Nothing that is typed reaches git as an option: an address starts with one of the
        // known beginnings, and a name after the @ never with a dash.
        for hostile in ["--upload-pack=x", "git:--upload-pack=x.y/owner/repo", "git:-o.x/owner/repo@-b", "github.com/-x/--y@--z", "https://example.com/a/b@-c"]
        {
            // What is refused, or taken for a directory, reaches git not at all.
            if let Ok(Some(git)) = git_source(hostile) {
                assert!(GIT_ADDRESSES.iter().any(|start| git.url.starts_with(start)), "{hostile}: {}", git.url);
                assert!(!git.reference.is_some_and(|reference| reference.starts_with('-')), "{hostile}");
            }
        }
    }

    /// A `file://` URL for a path on this machine, with the separators a URL takes. Windows
    /// writes `file:///C:/dir`, everything else `file:///dir`.
    fn file_url(path: &Path) -> String {
        let text = path.display().to_string().replace('\\', "/");
        if text.starts_with('/') { format!("file://{text}") } else { format!("file:///{text}") }
    }

    /// Run git for a test: no hooks, and an identity of its own.
    fn test_git(directory: &Path, arguments: &[&str]) -> String {
        let identity = ["-c", "core.hooksPath=/dev/null", "-c", "user.name=Tau test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false"];
        let output = Command::new("git").arg("-C").arg(directory).args(identity).args(arguments).output().unwrap();
        assert!(output.status.success(), "git {arguments:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    #[test]
    fn a_git_source_is_cloned_updated_and_pinned() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let base = plain_path(&directory.path().canonicalize().unwrap());
        let paths = TauPaths::new(base.join(".tau"), base.join(".agents"));
        let repository = base.join("repository");
        std::fs::create_dir_all(&repository).unwrap();
        test_git(&repository, &["init", "--quiet", "--initial-branch=main"]);
        let commit = |text: &str| {
            std::fs::write(repository.join("version.txt"), text).unwrap();
            test_git(&repository, &["add", "version.txt"]);
            test_git(&repository, &["commit", "--quiet", "-m", text]);
            test_git(&repository, &["rev-parse", "HEAD"])
        };
        let first = commit("one");
        test_git(&repository, &["tag", "v1"]);
        commit("two");
        let url = file_url(&repository);

        // Another repository that, by whatever means, ends up in the same clone folder:
        // the file system folded two different names together, or an older build of this
        // scheme wrote the folder under a name this one also reaches. Either way, it must
        // not be mistaken for a clone of this source and built or run as it.
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        test_git(&elsewhere, &["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(elsewhere.join("version.txt"), "not this one").unwrap();
        test_git(&elsewhere, &["add", "version.txt"]);
        test_git(&elsewhere, &["commit", "--quiet", "-m", "not this one"]);
        let taken = paths.extensions_dir().join("src").join(clone_name(&GitSource { url: url.clone(), reference: None }));
        std::fs::create_dir_all(taken.parent().unwrap()).unwrap();
        test_git(&elsewhere, &["clone", "--quiet", "--", elsewhere.display().to_string().as_str(), taken.display().to_string().as_str()]);
        let error = fetch(&paths, &GitSource { url: url.clone(), reference: None }).unwrap_err();
        assert!(error.contains(&elsewhere.display().to_string()) && error.contains(&url), "{error}");
        assert_eq!(std::fs::read_to_string(taken.join("version.txt")).unwrap(), "not this one", "left as it was");
        std::fs::remove_dir_all(&taken).unwrap();
        let version = |reference: Option<&str>| {
            let clone = fetch(&paths, &GitSource { url: url.clone(), reference: reference.map(str::to_owned) })?;
            Ok::<_, String>((std::fs::read_to_string(clone.join("version.txt")).map_err(|error| error.to_string())?, clone))
        };

        let (latest, clone) = version(None).unwrap();
        assert_eq!(latest, "two");
        let (tagged, pinned_clone) = version(Some("v1")).unwrap();
        assert_eq!(tagged, "one");
        assert_ne!(clone, pinned_clone, "a pinned install has a clone of its own");
        assert_eq!(version(Some(&first)).unwrap().0, "one", "a commit is a pin too");
        assert_eq!(version(Some("main")).unwrap().0, "two");

        // The repository moves on: an install without a pin and one of a branch follow it,
        // one of a tag stays where it is.
        commit("three");
        assert_eq!(version(None).unwrap().0, "three");
        assert_eq!(version(Some("main")).unwrap().0, "three");
        assert_eq!(version(Some("v1")).unwrap().0, "one");
        let error = version(Some("no-such-name")).unwrap_err();
        assert!(error.ends_with("has no tag, branch or commit named no-such-name"), "{error}");

        // The repository moves the tag. The install that was pinned to it does not follow.
        test_git(&repository, &["tag", "--force", "v1"]);
        commit("four");
        assert_eq!(version(Some("v1")).unwrap().0, "one");
        assert_eq!(version(Some("main")).unwrap().0, "four", "a branch still does");
    }

    #[test]
    fn every_source_has_a_clone_folder_of_its_own() {
        let name = |url: &str, reference: Option<&str>| clone_name(&GitSource { url: url.to_owned(), reference: reference.map(str::to_owned) });
        // Two addresses that differ only in where a dash and a slash stand.
        assert_ne!(name("https://github.com/my-org/tool", None), name("https://github.com/my/org-tool", None));
        assert_ne!(name("https://example.com/a/b", Some("v1")), name("https://example.com/a/b@v1", None));
        assert_ne!(name("https://example.com/a/b", Some("v1")), name("https://example.com/a/b", Some("v-1")));
        assert_eq!(name("https://example.com/a/b.git", None), name("https://example.com/a/b", None), "the same repository");
        let folder = name("git@example.com:owner/my_repo.git", Some("release/1.2"));
        assert_eq!(folder, "git%40example.com%3Aowner%2Fmy_repo@release%2F1.2");
        assert!(folder.chars().all(|ch| ch.is_ascii_alphanumeric() || "%.-_@".contains(ch)), "a name every file system takes");
        // A long address still gets a name a file system takes, and one of its own.
        let deep = |start: &str| format!("file:///{start}/{}/repository", "a/very/long/way/down".repeat(12));
        let (one, other) = (name(&deep("first"), Some("v1")), name(&deep("other"), Some("v1")));
        assert!(one.len() == LONGEST_CLONE_NAME && other.len() == LONGEST_CLONE_NAME, "{one}");
        assert_ne!(one, other);
        assert!(one.ends_with("repository@v1"), "{one}");
    }

    #[test]
    fn the_registry_round_trips() {
        let directory = tempfile::tempdir().unwrap();
        let paths = TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        assert!(read_registry(&paths).extensions.is_empty());
        let registry = Registry {
            extensions: vec![Installed { name: "shapes".into(), source: "./shapes".into(), path: PathBuf::from("/x/shapes") }],
            built_for: Some("0.5.0".into()),
            ..Default::default()
        };
        write_registry(&paths, &registry).unwrap();
        let read = read_registry(&paths);
        assert_eq!(read.extensions, registry.extensions);
        assert_eq!(read.built_for.as_deref(), Some("0.5.0"));
    }

    /// The registry file as a truncated write, a bad merge or a newer tau might leave it.
    fn registry_text(paths: &TauPaths, text: &str) {
        std::fs::create_dir_all(paths.extensions_dir()).unwrap();
        std::fs::write(registry_file(paths), text).unwrap();
    }

    fn search() -> Installed {
        Installed { name: "search".into(), source: "./search".into(), path: PathBuf::from("/x/search") }
    }

    #[test]
    fn a_rebuild_says_which_extension_it_cannot_find_and_what_to_do() {
        // An example removed from the repository leaves every `~/.tau` that had it installed pointing
        // at a directory that is gone. Deep in `cargo metadata` that is "No such file or directory",
        // and it fails every rebuild from then on — including the one that would have picked up the fix.
        let directory = tempfile::tempdir().unwrap();
        let paths = TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        let ghost = Installed { name: "tau-ext-recall".into(), source: "extensions/recall".into(), path: directory.path().join("gone").join("recall") };
        // The first entry exists on disk; only the second is the ghost. A check that reported the
        // wrong one would be as confusing as one that reported nothing.
        let kept = Installed { path: directory.path().to_path_buf(), ..search() };
        write_registry(&paths, &Registry { extensions: vec![kept, ghost.clone()], ..Default::default() }).unwrap();

        let error = install(&paths, None, false).unwrap_err();
        assert!(error.contains("tau-ext-recall"), "it has to name the extension, not just fail: {error}");
        assert!(error.contains("no longer exists"), "{error}");
        assert!(error.contains("tau uninstall tau-ext-recall"), "and say how to clear it: {error}");
        // Refusing is the safe half of the answer: an extension the person installed is never dropped
        // quietly, and `keep-secrets` disappearing because some *other* path moved is worse than a
        // rebuild that fails loudly.
        assert_eq!(read_registry(&paths).extensions.len(), 2, "the registry is left as it was, for the person to read");
        assert!(!paths.extensions_dir().join("host").exists(), "no half-written host crate");
    }

    #[test]
    fn a_registry_that_is_not_json_is_not_written_over() {
        // The reader used to answer "nothing is installed" for a file it could not parse, and the
        // next `tau install` wrote that answer to disk: every other extension the person had
        // installed was forgotten, and the rebuild that follows leaves it out of the binary.
        let directory = tempfile::tempdir().unwrap();
        let paths = TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        let truncated = r#"{"extensions": [{"name": "memory""#;
        registry_text(&paths, truncated);

        let read = read_registry(&paths);
        assert!(read.problem().is_some(), "damage is reported, not read as an empty list");
        let error = write_registry(&paths, &read).unwrap_err();
        assert!(error.contains("Nothing was changed"), "{error}");
        assert_eq!(std::fs::read_to_string(registry_file(&paths)).unwrap(), truncated, "the file is as it was");
    }

    #[test]
    fn install_refuses_a_damaged_record_before_it_builds_anything() {
        // `tau install` clones, inspects and runs a release build. Refusing at the write would save
        // the record and waste every one of those, and the message would arrive after several
        // minutes of work the person watched happen.
        let directory = tempfile::tempdir().unwrap();
        let paths = TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        registry_text(&paths, "{ not json at all");
        for result in [install(&paths, Some("./nowhere-that-exists"), false), uninstall(&paths, "anything")] {
            let error = result.unwrap_err();
            assert!(error.contains("Nothing was changed"), "{error}");
            assert!(!error.contains("nowhere-that-exists"), "it stopped at the record, not at the source: {error}");
        }
        assert_eq!(std::fs::read_to_string(registry_file(&paths)).unwrap(), "{ not json at all");
        assert!(!paths.extensions_dir().join("host").exists(), "no host crate was written");
    }

    #[test]
    fn a_registry_that_lists_extensions_as_something_else_is_not_read_as_an_empty_one() {
        let directory = tempfile::tempdir().unwrap();
        let paths = TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        registry_text(&paths, r#"{"extensions": "all of them"}"#);
        let read = read_registry(&paths);
        assert!(read.problem().is_some(), "a list that is not a list is not an empty list");
        assert!(write_registry(&paths, &read).is_err());
        assert_eq!(std::fs::read_to_string(registry_file(&paths)).unwrap(), r#"{"extensions": "all of them"}"#);
    }

    #[test]
    fn an_entry_the_reader_cannot_understand_is_written_back_as_it_was() {
        let directory = tempfile::tempdir().unwrap();
        let paths = TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        registry_text(
            &paths,
            r#"{"extensions":[{"name":"memory","source":"./memory","path":"/x/memory"},{"half":"a record from a newer tau"}],"builtFor":"0.5.0"}"#,
        );
        let mut read = read_registry(&paths);
        assert_eq!(read.extensions.len(), 1, "the entry that makes sense is still there");
        assert_eq!(read.unknown.len(), 1, "the one that does not is kept rather than dropped");
        assert!(read.problem().is_none(), "one odd entry is not a broken file");

        read.extensions.push(search());
        write_registry(&paths, &read).unwrap();
        let again = read_registry(&paths);
        assert_eq!(again.extensions.len(), 2);
        let kept = std::fs::read_to_string(registry_file(&paths)).unwrap();
        assert!(kept.contains("\"half\""), "the entry tau could not read is still in the file: {kept}");
    }

    #[test]
    fn no_registry_file_is_still_nothing_installed_and_writes_fine() {
        // The other half: absence must stay ordinary, or the guard becomes a new way to break a
        // first install.
        let directory = tempfile::tempdir().unwrap();
        let paths = TauPaths::new(directory.path().join(".tau"), directory.path().join(".agents"));
        let read = read_registry(&paths);
        assert!(read.extensions.is_empty() && read.problem().is_none());
        let registry = Registry { extensions: vec![search()], ..Default::default() };
        write_registry(&paths, &registry).unwrap();
        assert_eq!(read_registry(&paths).extensions, vec![search()]);
    }

    #[test]
    fn a_clone_name_leaves_room_for_what_git_puts_inside_it() {
        // The name is only the first part of a path git has to create. A pack file's `.keep`
        // beside it is 55 characters of its own, so the cap is measured against the whole path
        // and not against what one file system name may be.
        let long = format!("https://example.com/{}/repository", "a/very/long/way/down".repeat(12));
        let name = clone_name(&GitSource { url: long, reference: Some("some/tag".to_owned()) });
        assert_eq!(name.len(), LONGEST_CLONE_NAME);
        assert!(name.ends_with("repository@some%2Ftag"), "{name}");
        assert!(name[..16].bytes().all(|byte| byte.is_ascii_hexdigit()), "{name}");
    }

    #[test]
    fn a_git_failure_carries_what_git_said() {
        // "git clone failed" with nothing else is what sent me looking through a CI log for the
        // reason. When the output was not shown as it happened, it comes back with the error.
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let error = git(&["-C", "no-such-directory-anywhere", "status"], false).unwrap_err();
        assert!(error.contains("git -C no-such-directory-anywhere status failed"), "{error}");
        assert!(error.contains("fatal:"), "the reason git gave: {error}");
        // The last line is the one with the reason, and progress written over carriage returns
        // does not become part of it.
        assert_eq!(clean_last_line("one\ntwo\rthree\r\n"), "three");
        assert_eq!(clean_last_line(""), "");
    }

    #[test]
    fn a_manifest_path_is_written_the_way_cargo_reads_it_everywhere() {
        assert_eq!(toml_string(Path::new("/src/tau/crates/tau-cli")), "\"/src/tau/crates/tau-cli\"");
        // On Windows a joined path has backslashes; the manifest has `/` between the parts, and
        // no escape to read past.
        #[cfg(windows)]
        assert_eq!(toml_string(&Path::new("C:\\src").join("crates").join("tau-cli")), "\"C:/src/crates/tau-cli\"");
        // A name with a quote in it stays one name.
        assert_eq!(toml_string(Path::new("/x/\"quoted\"")), "\"/x/\\\"quoted\\\"\"");
    }

    #[test]
    fn the_host_crate_names_tau_and_every_extension() {
        let directory = tempfile::tempdir().unwrap();
        let host = directory.path().join("host");
        let installed = Installed { name: "shapes".into(), source: "x".into(), path: PathBuf::from("/ext/my shapes") };
        let inspected = ExtensionCrate { name: "shapes".into(), patches: vec![("crates-io".into(), vec!["tau-coding".into()])] };
        write_host(&host, Path::new("/src/tau"), &[(installed, inspected)]).unwrap();
        let manifest = std::fs::read_to_string(host.join("Cargo.toml")).unwrap();
        assert!(manifest.contains("tau-cli = { path = \"/src/tau/crates/tau-cli\" }"));
        assert!(manifest.contains("shapes = { path = \"/ext/my shapes\" }"));
        assert!(manifest.contains("[patch.crates-io]\ntau-coding = { path = \"/src/tau/crates/tau-coding\" }"));
        assert!(manifest.contains("\n[workspace]\n"));
        let main = std::fs::read_to_string(host.join("src/main.rs")).unwrap();
        assert!(main.contains("extensions.push(shapes::extension());"));
        assert!(main.contains("tau_cli::main_with(extensions)"));
        assert!(!host.join("Cargo.lock").exists(), "a source tree without a lock file gives none");

        // The build starts from the lock file of the Tau source tree, at every install.
        let source = directory.path().join("tau");
        std::fs::create_dir_all(&source).unwrap();
        for locked in ["# the versions Tau was tested with\n", "# after an update of Tau\n"] {
            std::fs::write(source.join("Cargo.lock"), locked).unwrap();
            write_host(&host, &source, &[]).unwrap();
            assert_eq!(std::fs::read_to_string(host.join("Cargo.lock")).unwrap(), locked);
        }
    }
}
