//! Project scope resolution from a workspace directory path.
//!
//! Resolves to the canonical Git repository root when inside a Git worktree,
//! falling back to the canonical workspace directory otherwise. Only
//! `PREFERENCES` memories are stored globally (`scope_path = NULL`); all other
//! categories are isolated by this path.

use std::path::Path;

pub fn resolve_scope_path(workspace: &Path) -> anyhow::Result<String> {
    let canonical = std::fs::canonicalize(workspace)?;

    let root = gix::discover(&canonical)
        .ok()
        .and_then(|repo| repo.workdir().map(Path::to_path_buf))
        .and_then(|dir| std::fs::canonicalize(dir).ok())
        .unwrap_or(canonical);

    Ok(root.to_string_lossy().into_owned())
}
