//! The Git branch of a directory, read from Git's own files. Git itself is not run.

use std::path::Path;

/// What is checked out in the repository `directory` is in: the branch's name, or the start
/// of the commit's id when no branch is. `None` outside a repository.
pub fn branch(directory: &Path) -> Option<String> {
    let data = directory.ancestors().find_map(|ancestor| {
        let dot_git = ancestor.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        // In a worktree or a submodule `.git` is a file that says where the data is.
        let pointer = std::fs::read_to_string(&dot_git).ok()?;
        let target = pointer.lines().find_map(|line| line.strip_prefix("gitdir:"))?.trim();
        Some(ancestor.join(target))
    })?;
    let head = std::fs::read_to_string(data.join("HEAD")).ok()?;
    let head = head.trim();
    match head.strip_prefix("ref:") {
        Some(reference) => Some(reference.trim().strip_prefix("refs/heads/").unwrap_or(reference.trim()).to_owned()),
        None => (head.len() >= 7 && head.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| head[..7].to_owned()),
    }
    .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_branch_is_read_from_the_repository_a_directory_is_in() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        assert_eq!(branch(root), None, "not a repository");

        std::fs::create_dir_all(root.join("repo/.git")).unwrap();
        std::fs::create_dir_all(root.join("repo/src/deep")).unwrap();
        std::fs::write(root.join("repo/.git/HEAD"), "ref: refs/heads/feature/login\n").unwrap();
        assert_eq!(branch(&root.join("repo")).as_deref(), Some("feature/login"));
        assert_eq!(branch(&root.join("repo/src/deep")).as_deref(), Some("feature/login"));

        // No branch is checked out: the commit.
        std::fs::write(root.join("repo/.git/HEAD"), "0123456789abcdef0123456789abcdef01234567\n").unwrap();
        assert_eq!(branch(&root.join("repo")).as_deref(), Some("0123456"));
        std::fs::write(root.join("repo/.git/HEAD"), "garbage\n").unwrap();
        assert_eq!(branch(&root.join("repo")), None);

        // A worktree: `.git` is a file that points at the data.
        std::fs::create_dir_all(root.join("repo/.git/worktrees/side")).unwrap();
        std::fs::write(root.join("repo/.git/worktrees/side/HEAD"), "ref: refs/heads/side\n").unwrap();
        std::fs::create_dir_all(root.join("side")).unwrap();
        std::fs::write(root.join("side/.git"), format!("gitdir: {}\n", root.join("repo/.git/worktrees/side").display())).unwrap();
        assert_eq!(branch(&root.join("side")).as_deref(), Some("side"));
        std::fs::write(root.join("side/.git"), "gitdir: ../repo/.git/worktrees/side\n").unwrap();
        assert_eq!(branch(&root.join("side")).as_deref(), Some("side"), "a relative pointer");
    }
}
