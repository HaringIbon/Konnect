use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=KONNECT_BUILD_COMMIT");
    // Pass 33 final check N10: workspace members get the same unit hashes in
    // every clone, so a clone built into this target directory through
    // `CARGO_TARGET_DIR` left its own `.git` paths as this script's rerun
    // list, and builds here then never re-ran it (they reported that clone's
    // commit). A target directory chosen by the environment is part of the
    // fingerprint, so switching between clones that way reruns the script.
    // Give each clone its own target directory all the same.
    println!("cargo:rerun-if-env-changed=CARGO_TARGET_DIR");
    println!("cargo:rerun-if-env-changed=CARGO_BUILD_TARGET_DIR");

    let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("Cargo sets CARGO_MANIFEST_DIR");
    let repo_root = Path::new(&manifest_dir)
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|_| Path::new(&manifest_dir).join("../.."));

    let (commit, source) = match env::var("KONNECT_BUILD_COMMIT")
        .ok()
        .filter(|value| is_commit_id(value))
    {
        Some(commit) => (Some(commit), "build_environment"),
        None => (commit_from_git_files(&repo_root), "git_head"),
    };

    if let Some(commit) = commit {
        println!("cargo:rustc-env=KONNECT_BUILD_COMMIT={commit}");
        println!("cargo:rustc-env=KONNECT_BUILD_COMMIT_SOURCE={source}");
    }
}

/// Read Git's public repository metadata directly so source builds do not
/// depend on a `git` executable being available to Cargo build scripts.
///
/// Pass 33 final check N10: every path this reads is a rerun trigger, but
/// only paths that exist. Cargo treats a missing `rerun-if-changed` path as
/// changed, so the worktree-local ref path (a branch ref lives in the common
/// directory) re-ran this script, and recompiled `konnect-core`, on every
/// build. A ref found only in `packed-refs` also watches its loose directory,
/// where the next commit writes it.
fn commit_from_git_files(repo_root: &Path) -> Option<String> {
    let dot_git = repo_root.join(".git");
    watch(&dot_git);
    let git_dir = resolve_git_dir(repo_root)?;
    let head_path = git_dir.join("HEAD");
    watch(&head_path);
    let head = fs::read_to_string(&head_path).ok()?;
    let head = head.trim();
    if is_commit_id(head) {
        return Some(head.to_string());
    }

    let reference = head.strip_prefix("ref: ")?.trim();
    let common_dir = resolve_common_dir(&git_dir);
    if common_dir != git_dir {
        watch(&git_dir.join("commondir"));
    }
    for root in [&git_dir, &common_dir] {
        let reference_path = root.join(reference);
        if let Ok(value) = fs::read_to_string(&reference_path) {
            let value = value.trim();
            if is_commit_id(value) {
                watch(&reference_path);
                return Some(value.to_string());
            }
        }
    }

    let packed_refs = common_dir.join("packed-refs");
    watch(&packed_refs);
    if let Some(dir) = common_dir.join(reference).parent() {
        watch(dir);
    }
    let packed = fs::read_to_string(packed_refs).ok()?;
    packed.lines().find_map(|line| {
        let (commit, name) = line.split_once(' ')?;
        (name == reference && is_commit_id(commit)).then(|| commit.to_string())
    })
}

/// A rerun trigger for a path that exists (see `commit_from_git_files`).
fn watch(path: &Path) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let dot_git = repo_root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let pointer = fs::read_to_string(dot_git).ok()?;
    let value = pointer.trim().strip_prefix("gitdir: ")?;
    let path = PathBuf::from(value);
    Some(if path.is_absolute() {
        path
    } else {
        repo_root.join(path)
    })
}

fn resolve_common_dir(git_dir: &Path) -> PathBuf {
    let Ok(value) = fs::read_to_string(git_dir.join("commondir")) else {
        return git_dir.to_path_buf();
    };
    let path = PathBuf::from(value.trim());
    if path.is_absolute() {
        path
    } else {
        git_dir.join(path)
    }
}

fn is_commit_id(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}
