//! Memory table, FTS5 shadow index, and optional `sqlite-vec` operations.

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use super::Db;
use crate::{score::MemoryCategory, tokenize};

#[derive(Clone, Debug)]
pub struct MemoryRecord {
    pub id: i64,
    pub category: MemoryCategory,
    pub scope_path: Option<String>,
    pub summary: String,
    pub content: String,
    pub importance: f64,
    pub hit_count: u64,
    pub last_hit_at: DateTime<Utc>,
    pub archived: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct NewMemory {
    pub category: MemoryCategory,
    pub scope_path: String,
    pub summary: String,
    pub content: String,
    pub importance: f64,
}

#[derive(Clone, Debug)]
pub struct UpdateMemory {
    pub id: i64,
    pub category: MemoryCategory,
    pub scope_path: String,
    pub summary: String,
    pub content: String,
    pub importance: Option<f64>,
}

impl Db {
    pub fn insert_memory(
        &self,
        new: &NewMemory,
        embedding: Option<&[f32]>,
    ) -> anyhow::Result<MemoryRecord> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let scope = if new.category.is_global() {
            None
        } else {
            Some(new.scope_path.as_str())
        };
        let importance = new.importance.clamp(0.0, 10.0);

        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO memories
                (category, scope_path, summary, content, importance, hit_count, last_hit_at, archived, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, 0, ?6, ?6)",
            params![
                new.category.as_str(),
                scope,
                new.summary,
                new.content,
                importance,
                now_str,
            ],
        )?;
        let id = tx.last_insert_rowid();

        upsert_fts(&tx, id, new.category, &new.summary, &new.content)?;
        if let Some(vec) = embedding {
            upsert_vec(&tx, id, vec)?;
        }

        tx.commit()?;

        Ok(MemoryRecord {
            id,
            category: new.category,
            scope_path: scope.map(str::to_owned),
            summary: new.summary.clone(),
            content: new.content.clone(),
            importance,
            hit_count: 0,
            last_hit_at: now,
            archived: false,
            created_at: now,
            updated_at: now,
        })
    }

    pub fn update_memory(
        &self,
        update: &UpdateMemory,
        embedding: Option<&[f32]>,
    ) -> anyhow::Result<MemoryRecord> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let scope = if update.category.is_global() {
            None
        } else {
            Some(update.scope_path.as_str())
        };

        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        let existing = get_memory_tx(&tx, update.id)?
            .ok_or_else(|| anyhow::anyhow!("memory #{} does not exist", update.id))?;
        let importance = update
            .importance
            .unwrap_or(existing.importance)
            .clamp(0.0, 10.0);

        tx.execute(
            "UPDATE memories
             SET category = ?1, scope_path = ?2, summary = ?3, content = ?4,
                 importance = ?5, archived = 0, updated_at = ?6
             WHERE id = ?7",
            params![
                update.category.as_str(),
                scope,
                update.summary,
                update.content,
                importance,
                now_str,
                update.id,
            ],
        )?;

        upsert_fts(
            &tx,
            update.id,
            update.category,
            &update.summary,
            &update.content,
        )?;
        if let Some(vec) = embedding {
            upsert_vec(&tx, update.id, vec)?;
        }

        let record = get_memory_tx(&tx, update.id)?
            .ok_or_else(|| anyhow::anyhow!("memory #{} vanished during update", update.id))?;
        tx.commit()?;
        Ok(record)
    }

    pub fn delete_memory(&self, id: i64) -> anyhow::Result<bool> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        let deleted = tx.execute("DELETE FROM memories WHERE id = ?1", [id])?;
        tx.execute("DELETE FROM memories_fts WHERE memory_id = ?1", [id])?;
        if has_vec_table(&tx) {
            tx.execute("DELETE FROM memories_vec WHERE memory_id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(deleted > 0)
    }

    pub fn get_memory(&self, id: i64) -> anyhow::Result<Option<MemoryRecord>> {
        let conn = self.lock();
        get_memory_tx(&conn, id)
    }

    /// Lists all active (`archived = 0`) memories belonging to `scope_path`
    /// plus global `PREFERENCES` memories. Does NOT touch `hit_count` or
    /// `last_hit_at`.
    pub fn list_active_for_scope(&self, scope_path: &str) -> anyhow::Result<Vec<MemoryRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, category, scope_path, summary, content, importance, hit_count,
                    last_hit_at, archived, created_at, updated_at
             FROM memories
             WHERE archived = 0
               AND ((category = 'PREFERENCES' AND scope_path IS NULL)
                    OR (category != 'PREFERENCES' AND scope_path = ?1))
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([scope_path], row_to_memory)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Lists both active and archived memories belonging to `scope_path` plus
    /// global `PREFERENCES` memories, optionally filtered by `category`.
    pub fn list_for_scope(
        &self,
        scope_path: &str,
        category: Option<MemoryCategory>,
    ) -> anyhow::Result<Vec<MemoryRecord>> {
        let conn = self.lock();
        let rows = if let Some(cat) = category {
            let mut stmt = conn.prepare(
                "SELECT id, category, scope_path, summary, content, importance, hit_count,
                        last_hit_at, archived, created_at, updated_at
                 FROM memories
                 WHERE category = ?1
                   AND ((category = 'PREFERENCES' AND scope_path IS NULL)
                        OR (category != 'PREFERENCES' AND scope_path = ?2))
                 ORDER BY id ASC",
            )?;
            stmt.query_map(params![cat.as_str(), scope_path], row_to_memory)?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, category, scope_path, summary, content, importance, hit_count,
                        last_hit_at, archived, created_at, updated_at
                 FROM memories
                 WHERE (category = 'PREFERENCES' AND scope_path IS NULL)
                    OR (category != 'PREFERENCES' AND scope_path = ?1)
                 ORDER BY id ASC",
            )?;
            stmt.query_map([scope_path], row_to_memory)?
                .collect::<Result<Vec<_>, _>>()?
        };
        Ok(rows)
    }

    /// Marks the specified memories archived (`archived = 1`).
    pub fn archive_memories(&self, ids: &[i64]) -> anyhow::Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        let mut changed = 0;
        for &id in ids {
            changed += tx.execute("UPDATE memories SET archived = 1 WHERE id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Records an explicit recall hit (`ctx_search`): increments `hit_count`,
    /// updates `last_hit_at`, and clears `archived = 0` so recalled archived
    /// memories return to active circulation.
    pub fn record_recall_hits(&self, ids: &[i64], now: DateTime<Utc>) -> anyhow::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let now_str = now.to_rfc3339();
        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        for &id in ids {
            tx.execute(
                "UPDATE memories
                 SET hit_count = hit_count + 1,
                     last_hit_at = ?1,
                     archived = 0
                 WHERE id = ?2",
                params![now_str, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Backfills or updates a single memory's vector embedding.
    pub fn upsert_memory_embedding(&self, id: i64, vector: &[f32]) -> anyhow::Result<()> {
        let conn = self.lock();
        upsert_vec(&conn, id, vector)
    }

    /// Runs FTS5 BM25 search over BOTH live and archived memories in
    /// `scope_path` (plus global `PREFERENCES`), returning `(memory_id, bm25)`
    /// ordered best-first.
    pub fn search_fts(
        &self,
        scope_path: &str,
        query: &str,
        category: Option<MemoryCategory>,
        limit: usize,
    ) -> anyhow::Result<Vec<(i64, f64)>> {
        let Some(expr) = tokenize::fts_query(query) else {
            return Ok(Vec::new());
        };
        let conn = self.lock();
        let mut results = Vec::new();

        if let Some(cat) = category {
            let mut stmt = conn.prepare(
                "SELECT m.id, bm25(memories_fts) AS rank
                 FROM memories_fts
                 JOIN memories m ON m.id = memories_fts.memory_id
                 WHERE memories_fts MATCH ?1
                   AND m.category = ?2
                   AND ((m.category = 'PREFERENCES' AND m.scope_path IS NULL)
                        OR (m.category != 'PREFERENCES' AND m.scope_path = ?3))
                 ORDER BY rank ASC, m.id ASC
                 LIMIT ?4",
            )?;
            let rows = stmt.query_map(
                params![expr, cat.as_str(), scope_path, limit as i64],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?)),
            )?;
            for row in rows {
                results.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT m.id, bm25(memories_fts) AS rank
                 FROM memories_fts
                 JOIN memories m ON m.id = memories_fts.memory_id
                 WHERE memories_fts MATCH ?1
                   AND ((m.category = 'PREFERENCES' AND m.scope_path IS NULL)
                        OR (m.category != 'PREFERENCES' AND m.scope_path = ?2))
                 ORDER BY rank ASC, m.id ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![expr, scope_path, limit as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
            })?;
            for row in rows {
                results.push(row?);
            }
        }

        Ok(results)
    }

    /// Runs KNN vector search via `sqlite-vec`, filtered to `scope_path` +
    /// global `PREFERENCES` (including archived rows). Returns
    /// `(memory_id, distance)` ordered closest-first.
    pub fn search_vec(
        &self,
        scope_path: &str,
        query_vec: &[f32],
        category: Option<MemoryCategory>,
        limit: usize,
    ) -> anyhow::Result<Vec<(i64, f64)>> {
        let conn = self.lock();
        if !has_vec_table(&conn) {
            return Ok(Vec::new());
        }

        let bytes = f32_slice_to_le_bytes(query_vec);
        // Over-fetch from vec0 before filtering by scope/category so we still
        // yield up to `limit` in-scope hits.
        let k = (limit.saturating_mul(4)).clamp(limit, 200) as i64;
        let mut stmt = conn.prepare(
            "SELECT v.memory_id, v.distance, m.category, m.scope_path
             FROM (
                 SELECT memory_id, distance
                 FROM memories_vec
                 WHERE embedding MATCH ?1 AND k = ?2
             ) v
             JOIN memories m ON m.id = v.memory_id
             ORDER BY v.distance ASC",
        )?;

        let rows = stmt.query_map(params![bytes, k], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;

        let mut results = Vec::new();
        for row in rows {
            let (id, distance, cat_str, row_scope) = row?;
            let Ok(cat) = MemoryCategory::parse(&cat_str) else {
                continue;
            };
            if let Some(wanted) = category
                && cat != wanted
            {
                continue;
            }
            let in_scope = if cat.is_global() {
                row_scope.is_none()
            } else {
                row_scope.as_deref() == Some(scope_path)
            };
            if !in_scope {
                continue;
            }
            results.push((id, distance));
            if results.len() >= limit {
                break;
            }
        }

        Ok(results)
    }

    /// Test helper: directly overrides `last_hit_at` and `hit_count` for
    /// deterministic decay testing.
    #[cfg(test)]
    pub fn set_memory_hit_stats(
        &self,
        id: i64,
        hit_count: u64,
        last_hit_at: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE memories SET hit_count = ?1, last_hit_at = ?2 WHERE id = ?3",
            params![hit_count as i64, last_hit_at.to_rfc3339(), id],
        )?;
        Ok(())
    }
}

fn get_memory_tx(conn: &Connection, id: i64) -> anyhow::Result<Option<MemoryRecord>> {
    conn.query_row(
        "SELECT id, category, scope_path, summary, content, importance, hit_count,
                last_hit_at, archived, created_at, updated_at
         FROM memories WHERE id = ?1",
        [id],
        row_to_memory,
    )
    .optional()
    .map_err(Into::into)
}

fn row_to_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRecord> {
    let cat_str: String = row.get(1)?;
    let category = MemoryCategory::parse(&cat_str).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            err.into_boxed_dyn_error(),
        )
    })?;
    let parse_ts = |idx: usize| -> rusqlite::Result<DateTime<Utc>> {
        let raw: String = row.get(idx)?;
        DateTime::parse_from_rfc3339(&raw)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    idx,
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })
    };

    Ok(MemoryRecord {
        id: row.get(0)?,
        category,
        scope_path: row.get(2)?,
        summary: row.get(3)?,
        content: row.get(4)?,
        importance: row.get(5)?,
        hit_count: row.get::<_, i64>(6)?.max(0) as u64,
        last_hit_at: parse_ts(7)?,
        archived: row.get::<_, i64>(8)? != 0,
        created_at: parse_ts(9)?,
        updated_at: parse_ts(10)?,
    })
}

fn upsert_fts(
    conn: &Connection,
    memory_id: i64,
    category: MemoryCategory,
    summary: &str,
    content: &str,
) -> anyhow::Result<()> {
    conn.execute("DELETE FROM memories_fts WHERE memory_id = ?1", [memory_id])?;
    let combined = format!("{summary}\n{content}");
    let tokens = tokenize::tokenize_for_fts(&combined);
    conn.execute(
        "INSERT INTO memories_fts (memory_id, category, tokens) VALUES (?1, ?2, ?3)",
        params![memory_id, category.as_str(), tokens],
    )?;
    Ok(())
}

fn upsert_vec(conn: &Connection, memory_id: i64, vector: &[f32]) -> anyhow::Result<()> {
    if !has_vec_table(conn) {
        return Ok(());
    }
    let bytes = f32_slice_to_le_bytes(vector);
    conn.execute("DELETE FROM memories_vec WHERE memory_id = ?1", [memory_id])?;
    conn.execute(
        "INSERT INTO memories_vec (memory_id, embedding) VALUES (?1, ?2)",
        params![memory_id, bytes],
    )?;
    Ok(())
}

fn has_vec_table(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'memories_vec'",
        [],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn f32_slice_to_le_bytes(values: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(std::mem::size_of_val(values));
    for &v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}
