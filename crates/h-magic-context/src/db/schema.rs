//! SQLite schema DDL and migrations for `~/.h/h.db`.

use rusqlite::Connection;

pub(super) const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations (
    version    INTEGER PRIMARY KEY,
    applied_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    session_id            TEXT PRIMARY KEY,
    scope_path            TEXT NOT NULL,
    last_turn_at          TEXT NOT NULL,
    state                 TEXT NOT NULL,
    dream_lock_owner      TEXT,
    dream_lock_expires_at TEXT,
    dreamed_at            TEXT
);

CREATE TABLE IF NOT EXISTS paragraphs (
    session_id TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    role       TEXT NOT NULL,
    call_id    TEXT,
    tool_name  TEXT,
    content    TEXT NOT NULL,
    reduced    INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
);

CREATE TABLE IF NOT EXISTS compartments (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id      TEXT NOT NULL,
    seq             INTEGER NOT NULL,
    title           TEXT NOT NULL,
    episode_type    TEXT NOT NULL,
    xml             TEXT NOT NULL,
    start_paragraph INTEGER NOT NULL,
    end_paragraph   INTEGER NOT NULL,
    tokens          INTEGER NOT NULL,
    archived        INTEGER NOT NULL DEFAULT 0,
    tier            TEXT,
    created_at      TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_compartments_session
    ON compartments(session_id, archived, seq);

CREATE TABLE IF NOT EXISTS memories (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    category    TEXT NOT NULL,
    scope_path  TEXT,
    summary     TEXT NOT NULL,
    content     TEXT NOT NULL,
    importance  REAL NOT NULL DEFAULT 5.0,
    hit_count   INTEGER NOT NULL DEFAULT 0,
    last_hit_at TEXT NOT NULL,
    archived    INTEGER NOT NULL DEFAULT 0,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_memories_scope_active
    ON memories(scope_path, archived, category);

CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
    memory_id UNINDEXED,
    category  UNINDEXED,
    tokens
);

CREATE TABLE IF NOT EXISTS vec_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS session_facts (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id         TEXT NOT NULL,
    compartment_id     INTEGER,
    scope_path         TEXT NOT NULL,
    fact               TEXT NOT NULL,
    importance         REAL NOT NULL,
    status             TEXT NOT NULL DEFAULT 'pending',
    promoted_memory_id INTEGER,
    resolution_note    TEXT,
    created_at         TEXT NOT NULL,
    processed_at       TEXT
);
CREATE INDEX IF NOT EXISTS idx_session_facts_session_status
    ON session_facts(session_id, status);

CREATE TABLE IF NOT EXISTS memory_stale_signals (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id     TEXT NOT NULL,
    compartment_id INTEGER,
    memory_id      INTEGER NOT NULL,
    reason         TEXT NOT NULL,
    status         TEXT NOT NULL DEFAULT 'pending',
    created_at     TEXT NOT NULL,
    processed_at   TEXT
);
CREATE INDEX IF NOT EXISTS idx_stale_signals_session_status
    ON memory_stale_signals(session_id, status);
"#;

pub(super) fn migrate(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(SCHEMA_V1)?;
    let now = chrono::Utc::now().to_rfc3339();
    conn.execute(
        "INSERT OR IGNORE INTO schema_migrations (version, applied_at) VALUES (1, ?1)",
        [&now],
    )?;
    Ok(())
}

/// Ensures `memories_vec` exists with the configured vector dimension and
/// matches the configured embedding model. Drops and recreates the virtual
/// table if model or dimensions changed.
pub(super) fn ensure_vec_table(
    conn: &Connection,
    model: &str,
    dimensions: usize,
) -> anyhow::Result<()> {
    anyhow::ensure!(dimensions > 0, "embedding dimensions must be positive");

    let current_model: Option<String> = conn
        .query_row(
            "SELECT value FROM vec_meta WHERE key = 'model'",
            [],
            |row| row.get(0),
        )
        .ok();
    let current_dims: Option<String> = conn
        .query_row(
            "SELECT value FROM vec_meta WHERE key = 'dimensions'",
            [],
            |row| row.get(0),
        )
        .ok();
    let dims_str = dimensions.to_string();

    if current_model.as_deref() != Some(model) || current_dims.as_deref() != Some(dims_str.as_str())
    {
        conn.execute_batch("DROP TABLE IF EXISTS memories_vec;")?;
        conn.execute(
            "INSERT OR REPLACE INTO vec_meta (key, value) VALUES ('model', ?1)",
            [model],
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO vec_meta (key, value) VALUES ('dimensions', ?1)",
            [&dims_str],
        )?;
    }

    let create_sql = format!(
        "CREATE VIRTUAL TABLE IF NOT EXISTS memories_vec USING vec0(
            memory_id INTEGER PRIMARY KEY,
            embedding float[{dimensions}]
        );"
    );
    conn.execute_batch(&create_sql)?;

    Ok(())
}
