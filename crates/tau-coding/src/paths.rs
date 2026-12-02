//! Where Tau keeps its files.
//!
//! User-level data lives in the Tau home (`~/.tau`, or `TAU_HOME`). Project-level resources
//! live in `.tau` and `.agents` inside the project. Nothing else in the crate builds these
//! paths by hand.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tau_ai::convert::hex;

const MAX_SLUG_CHARS: usize = 72;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("TAU_HOME must be an absolute path after '~' expansion (got {0})")]
    RelativeHome(String),
    #[error("could not find a home directory; set HOME or TAU_HOME")]
    NoHome,
}

/// The current user's home directory, as the Python version finds it, so that both have
/// the same Tau home and give a project's directory the same name: `HOME` (`USERPROFILE` on
/// Windows), and when that is not set, what the system says it is.
pub fn user_home() -> Option<PathBuf> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    home_from(std::env::var_os(variable), std::env::home_dir)
}

/// [`user_home`] for a value of the variable. On Unix a `HOME` that is set to nothing is the
/// root directory, which is what Python's `Path.home()` makes of it.
fn home_from(variable: Option<std::ffi::OsString>, system: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    match variable {
        Some(value) if !value.is_empty() => Some(PathBuf::from(value)),
        Some(_) if cfg!(unix) => Some(PathBuf::from("/")),
        _ => system().filter(|home| !home.as_os_str().is_empty()),
    }
}

/// A resolved Windows path without the `\\?\` prefix the system puts in front of it. The
/// Python version names a project's directory after the plain path, and so does this one.
fn without_verbatim_prefix(path: &str) -> String {
    match path.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => rest.to_owned(),
        },
        None => path.to_owned(),
    }
}

/// Expand a leading `~` or `~/`.
pub fn expand_user(path: &str) -> PathBuf {
    if path == "~" {
        return user_home().unwrap_or_else(|| PathBuf::from(path));
    }
    match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        Some(rest) => user_home().map(|home| home.join(rest)).unwrap_or_else(|| PathBuf::from(path)),
        None => PathBuf::from(path),
    }
}

/// Resolved Tau locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TauPaths {
    /// The Tau home: config, credentials, sessions, user resources.
    pub home: PathBuf,
    /// The user-level `.agents` directory shared with other agents.
    pub agents_home: PathBuf,
}

impl TauPaths {
    /// The paths for this process: `TAU_HOME` if set, else `~/.tau`.
    pub fn from_env() -> Result<Self, PathError> {
        let user = user_home();
        let home = match std::env::var("TAU_HOME").ok().filter(|value| !value.is_empty()) {
            Some(value) => {
                let path = expand_user(&value);
                if !path.is_absolute() {
                    return Err(PathError::RelativeHome(value));
                }
                path
            }
            None => user.clone().ok_or(PathError::NoHome)?.join(".tau"),
        };
        let agents_home = user.map(|user| user.join(".agents")).unwrap_or_else(|| home.join(".agents"));
        Ok(Self { home, agents_home })
    }

    /// Explicit paths, for tests and embedding applications.
    pub fn new(home: impl Into<PathBuf>, agents_home: impl Into<PathBuf>) -> Self {
        Self { home: home.into(), agents_home: agents_home.into() }
    }

    /// The user's settings. Tau reads this file and never rewrites it.
    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.toml")
    }

    /// What Tau remembers between runs (last model, favorites, caches).
    pub fn state_file(&self) -> PathBuf {
        self.home.join("state.json")
    }

    /// The last complete refresh of public model facts. Never contains credentials.
    pub fn models_cache_file(&self) -> PathBuf {
        self.home.join("public-models.json")
    }

    /// Metadata for the independently run llama.cpp server, never its key.
    pub fn local_models_file(&self) -> PathBuf {
        self.home.join("local-models.json")
    }

    /// Providers added through `tau login` (for example a local OpenAI-compatible server).
    /// Unlike `config.toml`, this file is written by Tau and never holds a key.
    pub fn providers_file(&self) -> PathBuf {
        self.home.join("providers.json")
    }

    pub fn credentials_file(&self) -> PathBuf {
        self.home.join("credentials.json")
    }

    pub fn trust_file(&self) -> PathBuf {
        self.home.join("trust.json")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.home.join("sessions")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.home.join("logs")
    }

    /// Sources of extensions added with `tau install`.
    pub fn extensions_dir(&self) -> PathBuf {
        self.home.join("extensions")
    }

    pub fn user_themes_dir(&self) -> PathBuf {
        self.home.join("themes")
    }

    pub fn project_tau_dir(&self, cwd: &Path) -> PathBuf {
        cwd.join(".tau")
    }

    pub fn project_agents_dir(&self, cwd: &Path) -> PathBuf {
        cwd.join(".agents")
    }

    /// The project's own settings file. Only some tables of it are read; see
    /// [`crate::config::Config::load_project`] -- a project file that appeared to set a global
    /// preference and did nothing would be worse than one that cannot exist.
    pub fn project_config_file(&self, cwd: &Path) -> PathBuf {
        self.project_tau_dir(cwd).join("config.toml")
    }

    /// The directory holding the sessions of one project, for example
    /// `sessions/home-repos-tau-a1b2c3`.
    pub fn project_sessions_dir(&self, cwd: &Path) -> PathBuf {
        let resolved = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let resolved = if cfg!(windows) { PathBuf::from(without_verbatim_prefix(&resolved.to_string_lossy())) } else { resolved };
        self.sessions_dir().join(project_dir_name(&resolved, user_home().as_deref()))
    }
}

/// The name of the directory that holds the sessions of the project at `resolved`.
fn project_dir_name(resolved: &Path, home: Option<&Path>) -> String {
    let digest = hex(&Sha256::digest(resolved.to_string_lossy().as_bytes()));
    let slug = slugify_path(resolved, home);
    let slug = if slug.is_empty() { "project".to_owned() } else { slug };
    format!("{slug}-{}", &digest[..6])
}

/// A readable directory name for a project path: the path's parts, lowercased and joined with
/// `-`, with the home directory shortened to `home` and long paths cut from the left.
fn slugify_path(path: &Path, home: Option<&Path>) -> String {
    let relative_to_home = home.and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf));
    let mut parts: Vec<String> = Vec::new();
    let components: Vec<String> = match &relative_to_home {
        Some(relative) => {
            parts.push("home".to_owned());
            relative.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect()
        }
        None => path
            .components()
            .filter(|part| matches!(part, std::path::Component::Normal(_)))
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect(),
    };
    for component in components {
        let mut normalized = String::new();
        let mut gap = false;
        for ch in component.chars() {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                if gap && !normalized.is_empty() {
                    normalized.push('-');
                }
                gap = false;
                normalized.push(ch.to_ascii_lowercase());
            } else {
                gap = true;
            }
        }
        let normalized = normalized.trim_matches(|ch| matches!(ch, '.' | '-' | '_')).to_owned();
        if !normalized.is_empty() {
            parts.push(normalized);
        }
    }
    let slug = parts.join("-");
    if slug.len() <= MAX_SLUG_CHARS {
        return slug;
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut length = 0;
    for part in parts.iter().rev() {
        let next = length + part.len() + usize::from(!kept.is_empty());
        if next > MAX_SLUG_CHARS {
            break;
        }
        kept.push(part);
        length = next;
    }
    if kept.is_empty() {
        return slug[slug.len() - MAX_SLUG_CHARS..].trim_matches('-').to_owned();
    }
    kept.reverse();
    kept.join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_session_directories_are_readable_and_distinct() {
        let paths = TauPaths::new("/tau-home", "/agents");
        let first = paths.project_sessions_dir(Path::new("/srv/Work Space/My_Project"));
        let second = paths.project_sessions_dir(Path::new("/srv/work-space/my_project"));
        let name = first.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("srv-work-space-my_project-"), "{name}");
        assert_eq!(name.len(), "srv-work-space-my_project-".len() + 6);
        assert_ne!(first, second, "the hash keeps different paths apart");
        assert!(first.starts_with("/tau-home/sessions"));
    }

    /// The names the Python version's own `project_session_dir` gives for these paths
    /// (release 0.4.12, run on them as they are: none of them exists).
    ///
    /// The digest is of the path as this platform spells it, and a Windows path is spelled with
    /// backslashes and a drive letter, so the numbers below belong to the platform they were read
    /// on. The *rule* is what is claimed everywhere: a readable slug of the parts, then six hex
    /// characters of the whole. Both are checked here; the numbers only where they were written
    /// down. A `~/.tau` carried between a Windows machine and another is a separate matter, and
    /// `docs/upstream.md` says which parts of it carry over.
    #[test]
    fn project_directories_are_named_as_the_python_version_names_them() {
        let paths = TauPaths::new("/tau-home", "/agents");
        let name = |cwd: &str| paths.project_sessions_dir(Path::new(cwd)).file_name().unwrap().to_string_lossy().into_owned();
        // The rule, on every platform: a slug of the parts and six hex characters.
        for cwd in ["/srv/Work Space/My_Project", "/opt/data/Ünïcode näme/a..b/_c_"] {
            let name = name(cwd);
            let (_, digest) = name.rsplit_once('-').unwrap();
            assert_eq!(digest.len(), 6, "{name}");
            assert!(digest.chars().all(|ch| ch.is_ascii_hexdigit()), "{name}");
            assert!(name.starts_with(|ch: char| ch.is_ascii_lowercase()), "{name}");
        }
        #[cfg(unix)]
        {
            assert_eq!(name("/srv/Work Space/My_Project"), "srv-work-space-my_project-a7684a");
            assert_eq!(name("/opt/data/Ünïcode näme/a..b/_c_"), "opt-data-n-code-n-me-a..b-c-78894e");
            let long = format!("/a/{}/{}/final-part", "x".repeat(40), "y".repeat(40));
            assert_eq!(name(&long), format!("{}-final-part-df7688", "y".repeat(40)));
            assert_eq!(name(&format!("/{}", "z".repeat(100))), format!("{}-adc777", "z".repeat(72)));
            assert_eq!(name("/"), "project-8a5eda", "a path with no readable parts is called project");
        }
        if let Some(home) = user_home() {
            assert!(slugify_path(&home.join("Repos/tau"), Some(&home)).starts_with("home-repos-tau"), "the home directory is called home");
        }
        // With HOME set to nothing, the Python version takes the root directory for home
        // (release 0.4.12, run with HOME= on these paths).
        if cfg!(unix) {
            let root = home_from(Some(std::ffi::OsString::new()), || panic!("the system is not asked"));
            assert_eq!(root.as_deref(), Some(Path::new("/")));
            assert_eq!(home_from(Some("/home/ada".into()), || None), Some(PathBuf::from("/home/ada")));
            assert_eq!(home_from(None, || Some(PathBuf::from("/from/the/system"))), Some(PathBuf::from("/from/the/system")));
            assert_eq!(home_from(None, || Some(PathBuf::new())), None);
            let name = |cwd: &str| project_dir_name(Path::new(cwd), root.as_deref());
            assert_eq!(name("/srv/x"), "home-srv-x-c0fdb7");
            assert_eq!(name("/srv/Work Space/My_Project"), "home-srv-work-space-my_project-a7684a");
            assert_eq!(name("/"), "home-8a5eda");
        }
    }

    #[test]
    fn windows_paths_lose_the_prefix_the_system_adds() {
        assert_eq!(without_verbatim_prefix(r"\\?\C:\Users\me\proj"), r"C:\Users\me\proj");
        assert_eq!(without_verbatim_prefix(r"\\?\UNC\server\share\proj"), r"\\server\share\proj");
        assert_eq!(without_verbatim_prefix(r"C:\Users\me"), r"C:\Users\me");
        assert_eq!(without_verbatim_prefix("/home/me"), "/home/me");
    }

    #[test]
    fn long_paths_keep_their_last_parts() {
        let long = format!("/a/{}/{}/final-part", "x".repeat(40), "y".repeat(40));
        let slug = slugify_path(Path::new(&long), None);
        assert!(slug.len() <= MAX_SLUG_CHARS);
        assert!(slug.ends_with("final-part"), "{slug}");
        assert_eq!(slugify_path(Path::new("/"), None), "");
    }

    #[test]
    fn tilde_expansion() {
        assert_eq!(expand_user("/abs/path"), PathBuf::from("/abs/path"));
        assert_eq!(expand_user("~user/x"), PathBuf::from("~user/x"), "other users' homes are not guessed");
        if let Some(home) = user_home() {
            assert_eq!(expand_user("~/x"), home.join("x"));
            assert_eq!(expand_user("~"), home);
        }
    }
}
