//! Fixtures shared by the unit-test modules of this crate.

use std::fs;

/// The directory holding the workspace `Cargo.toml`.
pub(crate) fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

/// Reads a workspace file with its line endings normalised to `\n`.
pub(crate) fn read_workspace_file(relative: &str) -> String {
    fs::read_to_string(workspace_root().join(relative))
        .unwrap_or_else(|err| panic!("read {relative}: {err}"))
        .replace("\r\n", "\n")
}
