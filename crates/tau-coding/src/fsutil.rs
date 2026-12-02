//! Small file helpers for the files Tau owns: private, atomic writes and locked updates.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn sibling(path: &Path, prefix: &str, suffix: &str) -> PathBuf {
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!("{prefix}{name}{suffix}"))
}

/// The path as other programs, and other people, expect to see it.
///
/// On Windows `Path::canonicalize` answers with a *verbatim* path: `\\?\C:\Users\you\...`. That
/// form exists for the Win32 file system, which needs it for a name past the old 260-character
/// limit or one that ends in a space or a dot. Everything else finds it strange: `git` refuses to
/// create a directory whose name begins `\\?\`, `cargo` has no use for it, and a message that
/// names a file of Tau's that way is harder to read than the same path written plainly. The
/// prefix is taken off when what is left is a drive path short enough not to need it, and kept
/// when the path may.
pub fn plain_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        // Written as raw strings, because the prefix is backslashes and a path is made of them.
        const VERBATIM: &str = r"\\?\";
        const VERBATIM_UNC: &str = r"\\?\UNC\";
        let text = path.display().to_string();
        // A shared folder is `\\server\share` to everything, and `\\?\UNC\server\share` to a
        // verbatim path.
        if let Some(shared) = text.strip_prefix(VERBATIM_UNC) {
            return PathBuf::from(format!(r"\\{shared}"));
        }
        if let Some(rest) = text.strip_prefix(VERBATIM)
            // Past the old length limit, or with a final dot or space the file system hides, the
            // prefix is what keeps the path meaning the same thing. It stays.
            && rest.len() < 250
            && !rest.ends_with(['.', ' '])
        {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

/// Replace `path` with `contents` in one step, readable by the owner only. A reader sees
/// either the old file or the new one, never a partial write.
pub fn write_private_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = sibling(path, ".", &format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = private(OpenOptions::new().create_new(true).write(true)).open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Holds an exclusive cross-process lock on a file's sibling lock file until dropped.
#[derive(Debug)]
pub struct FileLock {
    file: File,
}

impl FileLock {
    /// Wait for the exclusive lock that guards `path`.
    pub fn acquire(path: &Path) -> std::io::Result<Self> {
        Self::acquire_at(&sibling(path, ".", ".lock"))
    }

    /// Take a lock without waiting when another process is already writing.
    pub(crate) fn try_acquire(path: &Path) -> std::io::Result<Self> {
        let file = Self::open(&sibling(path, ".", ".lock"))?;
        file.try_lock().map_err(std::io::Error::from)?;
        Ok(Self { file })
    }

    /// Wait for the exclusive lock on this lock file: for a file whose lock file has a name
    /// other programs agree on.
    pub fn acquire_at(lock_file: &Path) -> std::io::Result<Self> {
        let file = Self::open(lock_file)?;
        file.lock()?;
        Ok(Self { file })
    }

    /// Open a lock file so that it can be locked on every platform.
    ///
    /// Reading and writing, not appending: on Windows the access a lock asks for is the access
    /// the handle carries, so a handle opened only to append cannot take an exclusive lock, and
    /// one opened only to read cannot take a shared one. `create` does not empty the file --
    /// nothing is written to a lock file, and it is never truncated.
    fn open(lock_file: &Path) -> std::io::Result<File> {
        if let Some(parent) = lock_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        private(OpenOptions::new().create(true).read(true).write(true)).open(lock_file)
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_path_takes_off_only_what_a_path_does_not_need() {
        // On every platform, a path that is not verbatim is left exactly as it was.
        assert_eq!(plain_path(Path::new("/srv/tau/.tau/bin")), PathBuf::from("/srv/tau/.tau/bin"));
        assert_eq!(plain_path(Path::new("relative/with\\backslash")), PathBuf::from("relative/with\\backslash"));
        // On Windows this is what a canonicalize answers with, and what git and cargo are then
        // handed. Raw strings, because the whole test is backslashes.
        #[cfg(windows)]
        {
            assert_eq!(plain_path(Path::new(r"\\?\C:\Users\you\.tau")), PathBuf::from(r"C:\Users\you\.tau"));
            assert_eq!(plain_path(Path::new(r"\\?\UNC\server\share\tau")), PathBuf::from(r"\\server\share\tau"));
            // Past the old length limit, or with a final dot the file system would hide, the
            // prefix is what keeps the path meaning the same thing. It stays on.
            let long = format!(r"\\?\C:\{}", "x".repeat(300));
            assert_eq!(plain_path(Path::new(&long)), PathBuf::from(&long));
            assert_eq!(plain_path(Path::new(r"\\?\C:\dir\file.")), PathBuf::from(r"\\?\C:\dir\file."));
        }
    }

    #[test]
    fn atomic_writes_replace_the_file_privately_and_leave_no_temporaries() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested/state.json");
        write_private_atomic(&path, b"one").unwrap();
        write_private_atomic(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        let names: Vec<String> =
            std::fs::read_dir(path.parent().unwrap()).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["state.json"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _lock = FileLock::acquire(&path).unwrap();
        assert!(path.with_file_name(".state.json.lock").exists());
    }
}
