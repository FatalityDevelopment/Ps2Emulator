//! Save state files: `--load-state`, the window's F1 (save) and F3 (load)
//! and the REPL's `save` and `load`. A file holds what
//! [`System::save_state`] returns, unchanged.

use std::path::{Path, PathBuf};

use ps2_system::System;

/// The window's save state file when neither `--state` nor `--load-state`
/// names one.
pub(crate) const DEFAULT_PATH: &str = "ps2.state";

/// The file the window's F1 and F3 use.
pub(crate) fn window_path(state: Option<&Path>, load_state: Option<&Path>) -> PathBuf {
    state.or(load_state).map_or_else(|| PathBuf::from(DEFAULT_PATH), Path::to_path_buf)
}

/// Saves the whole machine to `path`, through a temporary file so that a
/// failed write leaves an earlier state whole. Returns what to tell the
/// user.
pub(crate) fn save(system: &mut System, path: &Path) -> Result<String, String> {
    let bytes = system.save_state();
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    std::fs::write(&temporary, &bytes)
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|e| format!("cannot save the state to {}: {e}", path.display()))?;
    Ok(format!("state saved to {} ({} MiB)", path.display(), bytes.len() >> 20))
}

/// Loads the state in `path`; on error the machine is unchanged.
pub(crate) fn load(system: &mut System, path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    system.load_state(&bytes).map_err(|e| format!("cannot load {}: {e}", path.display()))?;
    Ok(format!("state loaded from {}", path.display()))
}
