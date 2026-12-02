//! Finding the `node` executable. The worker is started with a cleared environment, and a child
//! whose environment was changed looks its program up in the child's `PATH`, which is empty then
//! (libc falls back to `/bin:/usr/bin`). So the engine resolves `node` against its own `PATH`
//! first and starts that absolute path.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// `override_bin` is `VITRAL_NODE_BIN`; `path` is the engine's `PATH`. Without an override, the
/// first executable regular file named `node` in an absolute `PATH` entry wins. Relative entries
/// (including the empty one) are skipped: what they name depends on the working directory.
pub fn resolve_node(override_bin: Option<&Path>, path: Option<&OsStr>) -> Result<PathBuf, String> {
    if let Some(bin) = override_bin {
        return if is_executable(bin) {
            Ok(bin.to_path_buf())
        } else {
            Err(format!(
                "VITRAL_NODE_BIN={} is not an executable file",
                bin.display()
            ))
        };
    }
    path.into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("node"))
        .find(|candidate| is_executable(candidate))
        .ok_or_else(|| {
            "`node` was not found in PATH (install Node.js 22 or newer, or set VITRAL_NODE_BIN to its absolute path)"
                .to_string()
        })
}

/// `resolve_node` against the process's own `PATH`.
pub fn resolve_node_from_env(override_bin: Option<&Path>) -> Result<PathBuf, String> {
    resolve_node(override_bin, std::env::var_os("PATH").as_deref())
}

/// A regular file (symlinks followed) with an execute bit.
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vitral-resolve-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(dir: &Path, file: &str, mode: u32) {
        let p = dir.join(file);
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn the_first_executable_node_on_path_wins() {
        let (a, b, c) = (tmp("a"), tmp("b"), tmp("c"));
        put(&a, "node", 0o644); // not executable: skipped
        put(&b, "node", 0o755);
        put(&c, "node", 0o755);
        std::fs::create_dir(a.join("sub")).unwrap();
        let path = std::env::join_paths([a.as_path(), b.as_path(), c.as_path()]).unwrap();
        assert_eq!(resolve_node(None, Some(&path)).unwrap(), b.join("node"));
        let path = std::env::join_paths([c.as_path(), b.as_path()]).unwrap();
        assert_eq!(resolve_node(None, Some(&path)).unwrap(), c.join("node"));
    }

    #[test]
    fn directories_and_relative_entries_are_not_nodes() {
        let d = tmp("dir");
        std::fs::create_dir(d.join("node")).unwrap();
        let path = std::env::join_paths([d.as_path(), Path::new(""), Path::new("rel")]).unwrap();
        assert!(resolve_node(None, Some(&path)).is_err());
        assert!(resolve_node(None, None).is_err());
    }

    #[test]
    fn the_override_is_used_as_is_or_is_an_error() {
        let d = tmp("override");
        put(&d, "mynode", 0o755);
        put(&d, "plain", 0o644);
        assert_eq!(
            resolve_node(Some(&d.join("mynode")), None).unwrap(),
            d.join("mynode")
        );
        let err = resolve_node(Some(&d.join("plain")), None).unwrap_err();
        assert!(err.contains("VITRAL_NODE_BIN"), "{err}");
        assert!(resolve_node(Some(&d.join("missing")), None).is_err());
    }
}
