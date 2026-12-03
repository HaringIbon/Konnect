//! The proof that the connected KiCad holds a board, and the one write it
//! allows past KiCad's editor lock (Pass 28 review H1; re-review R1, R2).
//!
//! Every Konnect write refuses a board while KiCad's sibling lock
//! `~<board>.kicad_pcb.lck` exists. The one exception, approved by the user
//! for this case only, is `restore_checkpoint` reloading a board that the
//! connected KiCad itself holds: the checkpoint is written to the board file
//! and KiCad reloads it at once (`RevertDocument`), or, if the reload fails,
//! the previous bytes are written back.
//!
//! **Narrow by construction (R2).** [`HeldBoard`] has private fields and is
//! built only here, inside [`with_held_board_ipc_classified`], and only after
//! `with_bound_board_ipc_classified` has bound the board: KiCad's
//! `GetOpenDocuments` named exactly one document whose path is this board
//! (`select_requested_board` compares canonical paths). The write
//! ([`HeldBoard::replace_file_past_lock`]) needs a `HeldBoard` and takes no
//! path, so it can only write the file that identity was proven for. The
//! underlying `konnect_sexp::writer::replace_board_held_by_connected_kicad` is
//! public across the crate boundary; the test below fails if any file but
//! this one calls it, or if `replace_file_past_lock` gains a call site
//! outside `restore_checkpoint`.
//!
//! **The file proven, not the name given (R1).** The binding compares the
//! *resolved* path (`comparable_identity`: `canonicalize()`), so the write
//! goes to that resolved path. Written through a symlink, the rename would
//! replace the link with a regular file, leave the real board unwritten,
//! and KiCad would reload its old saved state.
//!
//! **Not proven (re-review R5):** that *only* this KiCad holds the board. A
//! second KiCad that the user forced past KiCad's own "file is locked"
//! prompt keeps its stale board and could save over a restore; that is
//! KiCad's own two-instance hazard, and needs a deliberate lock override.

use anyhow::Context;
use konnect_ipc::gen::kiapi::common::types::DocumentSpecifier;
use std::path::{Path, PathBuf};

/// A board the connected KiCad was just shown to hold: its resolved path,
/// and the document KiCad named for it.
pub(crate) struct HeldBoard {
    path: PathBuf,
    document: DocumentSpecifier,
}

impl HeldBoard {
    /// The resolved board file (no symlink in it) whose identity KiCad's
    /// document matched.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The document KiCad named, for the IPC calls on it.
    pub(crate) fn document(&self) -> DocumentSpecifier {
        self.document.clone()
    }

    /// **The one write past KiCad's editor lock** (see the module docs):
    /// replace this board file with `content` while it still holds
    /// `expected`, under Konnect's advisory lock, readback-checked. The lock
    /// file is never read, moved, deleted or rewritten.
    pub(crate) fn replace_file_past_lock(&self, expected: &str, content: &str) -> anyhow::Result<()> {
        konnect_sexp::writer::replace_board_held_by_connected_kicad(&self.path, expected, content)
            .map_err(|e| anyhow::anyhow!("write {}: {e}", self.path.display()))
    }
}

/// As [`crate::tools::with_bound_board_ipc_classified`], handing `f` a
/// [`HeldBoard`] instead of the bare document. `f` runs only when KiCad
/// bound the board; the path is resolved there, after the binding.
pub(crate) async fn with_held_board_ipc_classified<T, F>(
    ctx: &crate::tools::ToolContext,
    board_path: &Path,
    f: F,
) -> anyhow::Result<Result<crate::tools::BoardBinding<T>, konnect_ipc::IpcFailure>>
where
    T: Send + 'static,
    F: FnOnce(&konnect_ipc::client::KiCadIpcClient, HeldBoard) -> anyhow::Result<T> + Send + 'static,
{
    let requested = board_path.to_path_buf();
    crate::tools::with_bound_board_ipc_classified(ctx, board_path, move |client, document| {
        // The identity the binding compared: the requested path resolved.
        let path = std::fs::canonicalize(&requested).with_context(|| format!("resolve {}", requested.display()))?;
        f(client, HeldBoard { path, document })
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n != "target") {
                    rust_files(&path, out);
                }
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn the_write_past_kicads_lock_has_exactly_its_known_call_sites() {
        // Re-review R2: the writer is public across the crate boundary, so
        // this pins who may call it. A new call site must be argued for (and
        // added here) rather than appear unnoticed.
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut files = Vec::new();
        rust_files(crates, &mut files);
        assert!(files.len() > 50, "the workspace sources were found: {}", files.len());
        // Bare names, not `name(`: an alias (`use … as w`), a function
        // pointer or `name (` would otherwise slip past (final-check Low).
        // Comment lines are skipped so docs may name the functions.
        let writer = concat!("replace_board_held_by_", "connected_kicad");
        let method = concat!("replace_file_past_", "lock");
        let count = |needle: &str| -> Vec<(String, usize)> {
            let mut hits: Vec<(String, usize)> = files
                .iter()
                .filter_map(|f| {
                    let n: usize = std::fs::read_to_string(f)
                        .unwrap_or_default()
                        .lines()
                        .filter(|l| !l.trim_start().starts_with("//"))
                        .map(|l| l.matches(needle).count())
                        .sum();
                    (n > 0).then(|| (f.strip_prefix(crates).unwrap().display().to_string(), n))
                })
                .collect();
            hits.sort();
            hits
        };
        let writer_hits = count(writer);
        assert!(
            writer_hits.iter().all(|(f, _)| f == "konnect-sexp/src/writer.rs" || f == "konnect-core/src/tools/held_board.rs"),
            "only the writer (its definition and tests) and HeldBoard may name it: {writer_hits:?}"
        );
        assert!(writer_hits.iter().any(|(f, n)| f == "konnect-core/src/tools/held_board.rs" && *n == 1), "{writer_hits:?}");
        // HeldBoard's definition, and restore_checkpoint's calls: the
        // checkpoint before RevertDocument, the previous bytes back after a
        // failed reload, and (Pass 33) after a reload that read back
        // differently, KiCad's pre-restore board before the second
        // RevertDocument and the checkpoint back if that reload fails. All
        // inside the one held-board restore, right before or after a reload.
        assert_eq!(
            count(method),
            vec![
                ("konnect-core/src/tools/board_history.rs".to_string(), 4),
                ("konnect-core/src/tools/held_board.rs".to_string(), 1),
            ]
        );
    }
}
