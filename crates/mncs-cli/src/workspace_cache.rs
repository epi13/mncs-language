//! Opt-in placement for a caller-selected checkout. Ordinary run-app calls
//! never discover a repository or invoke Git.
use mncs_embed::cache::CompiledArtifactCache;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn shared_storage(root: &Path) -> Option<PathBuf> {
    // An exported tree nested inside a repository must remain independent.
    if !root.join(".git").exists() {
        return None;
    }
    let result = Command::new("git")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    let path = std::str::from_utf8(&result.stdout)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    let common = Path::new(path);
    if !common.is_absolute() || !common.is_dir() {
        return None;
    }
    let storage = common.join("mncs-native-application-cache");
    if storage.is_symlink() {
        return None;
    }
    fs::create_dir_all(&storage).ok()?;
    // Probe by opening the cache's own lock. Mode bits alone cannot detect
    // a read-only mount or a sandbox denying writes to the common directory.
    let lock = storage.join(".cache.lock");
    if lock.is_symlink() {
        return None;
    }
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock)
        .ok()?;
    Some(storage)
}

pub(super) fn select(root: &Path, executable: &Path) -> CompiledArtifactCache {
    let storage = shared_storage(root).unwrap_or_else(|| root.join(".mncs/cache/toolchains"));
    CompiledArtifactCache::for_toolchain(&storage, executable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mncs_model::sha256_hex;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn checkout_and_toolchain_scopes() {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("mncs-cache-{}-{id}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let git = |args: &[&str]| {
            assert!(Command::new("git")
                .current_dir(&root)
                .args(args)
                .output()
                .unwrap()
                .status
                .success());
        };
        git(&["init", "-b", "main"]);
        git(&[
            "-c",
            "user.name=Cache Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ]);
        git(&["worktree", "add", "-b", "other", "linked"]);
        git(&["init", "other"]);
        let debug = Path::new("/tools/debug/mncs");
        let first = select(&root, debug);
        assert_eq!(first.root(), select(&root.join("linked"), debug).root());
        assert!(first
            .root()
            .starts_with(root.canonicalize().unwrap().join(".git")));
        assert_eq!(
            first.root().file_name().unwrap(),
            &sha256_hex(b"/tools/debug/mncs")[..16]
        );
        assert!(!root.join("linked/.mncs").exists());
        assert_ne!(
            first.root(),
            select(&root, Path::new("/tools/release/mncs")).root()
        );
        assert_ne!(first.root(), select(&root.join("other"), debug).root());
        let exported = root.join("exported");
        fs::create_dir(&exported).unwrap();
        assert!(select(&exported, debug)
            .root()
            .starts_with(exported.join(".mncs/cache/toolchains")));
        let blocked = root.join("blocked");
        git(&["init", "blocked"]);
        fs::write(
            blocked.join(".git/mncs-native-application-cache"),
            b"occupied",
        )
        .unwrap();
        assert!(select(&blocked, debug)
            .root()
            .starts_with(blocked.join(".mncs/cache/toolchains")));
        fs::remove_dir_all(root).unwrap();
    }
}
