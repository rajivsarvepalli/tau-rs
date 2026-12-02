//! Project instructions: `AGENTS.md` files folded into the system prompt.
//!
//! Tau reads the user-level files first, then every `AGENTS.md` from the project root down to
//! the working directory, then the project's `.tau` and `.agents` copies. A directory that has
//! no `AGENTS.md` may provide `CLAUDE.md` instead.

use std::path::{Path, PathBuf};

use crate::resources::{ResourceDiagnostic, ResourcePaths, Severity};

/// File names looked for in each directory; the first that exists is used.
const INSTRUCTION_FILE_NAMES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];
/// Files that mark a project root when the directory is not inside a Git repository.
const PROJECT_MARKERS: [&str; 7] = ["Cargo.toml", "package.json", "pyproject.toml", "go.mod", "setup.py", "uv.lock", ".hg"];

/// One instruction file and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextFile {
    pub path: PathBuf,
    pub content: String,
}

/// The root of the project `cwd` belongs to: the nearest directory holding `.git`, else the
/// nearest holding another project marker, else `cwd` itself.
pub fn find_project_root(cwd: &Path) -> PathBuf {
    if let Some(root) = cwd.ancestors().find(|directory| directory.join(".git").exists()) {
        return root.to_path_buf();
    }
    cwd.ancestors().find(|directory| PROJECT_MARKERS.iter().any(|marker| directory.join(marker).exists())).unwrap_or(cwd).to_path_buf()
}

fn instruction_file(directory: &Path) -> Option<PathBuf> {
    INSTRUCTION_FILE_NAMES.iter().map(|name| directory.join(name)).find(|path| path.is_file())
}

/// Discover the instruction files for a working directory, broadest first.
pub fn discover_context_files(paths: &ResourcePaths) -> (Vec<ContextFile>, Vec<ResourceDiagnostic>) {
    let mut candidates: Vec<PathBuf> = Vec::new();
    candidates.extend(instruction_file(&paths.paths.home));
    candidates.extend(instruction_file(&paths.paths.agents_home));
    if paths.project_enabled {
        let cwd = paths.cwd.canonicalize().unwrap_or_else(|_| paths.cwd.clone());
        let root = find_project_root(&cwd);
        let mut chain: Vec<&Path> = cwd.ancestors().take_while(|directory| directory.starts_with(&root)).collect();
        chain.reverse();
        for directory in chain {
            candidates.extend(instruction_file(directory));
        }
        candidates.extend(instruction_file(&paths.paths.project_tau_dir(&cwd)));
        candidates.extend(instruction_file(&paths.paths.project_agents_dir(&cwd)));
    }

    let mut seen: Vec<PathBuf> = Vec::new();
    let mut files = Vec::new();
    let mut diagnostics = Vec::new();
    for path in candidates {
        let resolved = path.canonicalize().unwrap_or_else(|_| path.clone());
        if seen.contains(&resolved) {
            continue;
        }
        seen.push(resolved.clone());
        match std::fs::read_to_string(&resolved) {
            Ok(content) => files.push(ContextFile { path: resolved, content }),
            Err(error) => diagnostics.push(ResourceDiagnostic::new("context", Severity::Warning, format!("could not read context file: {error}")).at(resolved)),
        }
    }
    (files, diagnostics)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::TauPaths;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn files_run_from_user_level_through_the_repository_down_to_the_working_directory() {
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let home = root_path.join("home/.tau");
        let agents = root_path.join("home/.agents");
        let repo = root_path.join("repo");
        let cwd = repo.join("packages/app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        write(&home.join("AGENTS.md"), "user");
        write(&root_path.join("AGENTS.md"), "above the repository: not read");
        write(&repo.join("AGENTS.md"), "repo");
        write(&repo.join("packages/package.json"), "{}");
        write(&repo.join("packages/CLAUDE.md"), "packages");
        write(&cwd.join("AGENTS.md"), "app");
        write(&cwd.join("CLAUDE.md"), "ignored: AGENTS.md wins in the same directory");
        write(&cwd.join(".tau/AGENTS.md"), "app tau");

        let paths = ResourcePaths::new(TauPaths::new(&home, &agents), &cwd, true);
        let (files, diagnostics) = discover_context_files(&paths);
        let contents: Vec<&str> = files.iter().map(|file| file.content.as_str()).collect();
        assert_eq!(contents, ["user", "repo", "packages", "app", "app tau"]);
        assert!(diagnostics.is_empty());
        assert_eq!(find_project_root(&cwd), repo, "the Git root wins over a nearer package.json");

        let untrusted = ResourcePaths::new(TauPaths::new(&home, &agents), &cwd, false);
        let (files, _) = discover_context_files(&untrusted);
        assert_eq!(files.len(), 1, "an untrusted project contributes nothing");
    }

    #[test]
    fn without_git_the_nearest_marker_is_the_root() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().canonicalize().unwrap().join("p");
        write(&project.join("Cargo.toml"), "");
        std::fs::create_dir_all(project.join("src/deep")).unwrap();
        assert_eq!(find_project_root(&project.join("src/deep")), project);
        let bare = root.path().canonicalize().unwrap().join("bare");
        std::fs::create_dir_all(&bare).unwrap();
        assert_eq!(find_project_root(&bare), bare);
    }
}
