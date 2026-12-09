//! SQLite persistence for sessions, paragraphs (`§N§`), compartments,
//! candidate `session_facts`, and `memory_stale_signals`.

use chrono::{DateTime, Duration, Utc};
use rusqlite::{OptionalExtension, params};

use super::Db;

#[derive(Clone, Debug)]
pub struct ParagraphRow {
    pub session_id: String,
    pub seq: i64,
    pub role: String,
    pub call_id: Option<String>,
    pub tool_name: Option<String>,
    pub content: String,
    pub reduced: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct NewCompartment<'a> {
    pub session_id: &'a str,
    pub scope_path: &'a str,
    pub seq: i64,
    pub title: &'a str,
    pub episode_type: &'a str,
    pub xml: &'a str,
    pub start_paragraph: i64,
    pub end_paragraph: i64,
    pub tokens: usize,
}

#[derive(Clone, Debug)]
pub struct CompartmentRow {
    pub id: i64,
    pub session_id: String,
    pub seq: i64,
    pub title: String,
    pub episode_type: String,
    pub xml: String,
    pub start_paragraph: i64,
    pub end_paragraph: i64,
    pub tokens: usize,
    pub archived: bool,
    pub tier: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct SessionFactRow {
    pub id: i64,
    pub session_id: String,
    pub compartment_id: Option<i64>,
    pub scope_path: String,
    pub fact: String,
    pub importance: f64,
    pub status: String,
    pub promoted_memory_id: Option<i64>,
    pub resolution_note: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct StaleSignalRow {
    pub id: i64,
    pub session_id: String,
    pub compartment_id: Option<i64>,
    pub memory_id: i64,
    pub reason: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct PendingDreamSession {
    pub session_id: String,
    pub scope_path: String,
    pub last_turn_at: DateTime<Utc>,
}

impl Db {
    pub fn upsert_session(
        &self,
        session_id: &str,
        scope_path: &str,
        state: &str,
        touch_turn: bool,
    ) -> anyhow::Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.lock();
        if touch_turn {
            conn.execute(
                "INSERT INTO sessions (session_id, scope_path, last_turn_at, state)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_id) DO UPDATE SET
                     scope_path = excluded.scope_path,
                     last_turn_at = excluded.last_turn_at,
                     state = excluded.state",
                params![session_id, scope_path, now, state],
            )?;
        } else {
            conn.execute(
                "INSERT INTO sessions (session_id, scope_path, last_turn_at, state)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_id) DO UPDATE SET
                     scope_path = excluded.scope_path,
                     state = excluded.state",
                params![session_id, scope_path, now, state],
            )?;
        }
        Ok(())
    }

    /// Copies the persisted projection, including archived compartments used
    /// for continuity. Candidate facts, stale signals and Dreamer state stay
    /// with the source session; nothing here duplicates project memory.
    pub(crate) fn fork_session(
        &self,
        source_id: &str,
        fork_id: &str,
        scope_path: &str,
        paragraph_count: usize,
    ) -> anyhow::Result<()> {
        let now = Utc::now().to_rfc3339();
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO sessions (session_id, scope_path, last_turn_at, state)
             VALUES (?1, ?2, ?3, 'idle')",
            params![fork_id, scope_path, now],
        )?;
        let copied = tx.execute(
            "INSERT INTO paragraphs
                 (session_id, seq, role, call_id, tool_name, content, reduced, created_at)
             SELECT ?2, seq, role, call_id, tool_name, content, reduced, created_at
             FROM paragraphs WHERE session_id = ?1",
            params![source_id, fork_id],
        )?;
        anyhow::ensure!(
            copied == paragraph_count,
            "cannot fork: saved paragraphs do not match the current conversation"
        );
        tx.execute(
            "INSERT INTO compartments
                 (session_id, seq, title, episode_type, xml, start_paragraph,
                  end_paragraph, tokens, archived, tier, created_at)
             SELECT ?2, seq, title, episode_type, xml, start_paragraph,
                    end_paragraph, tokens, archived, tier, created_at
             FROM compartments WHERE session_id = ?1",
            params![source_id, fork_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn insert_paragraph(
        &self,
        session_id: &str,
        seq: i64,
        role: &str,
        call_id: Option<&str>,
        tool_name: Option<&str>,
        content: &str,
    ) -> anyhow::Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.lock();
        conn.execute(
            "INSERT OR IGNORE INTO paragraphs
                (session_id, seq, role, call_id, tool_name, content, reduced, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
            params![session_id, seq, role, call_id, tool_name, content, now],
        )?;
        Ok(())
    }

    pub fn mark_paragraphs_reduced(&self, session_id: &str, seqs: &[i64]) -> anyhow::Result<usize> {
        if seqs.is_empty() {
            return Ok(0);
        }
        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        let mut updated = 0;
        for &seq in seqs {
            updated += tx.execute(
                "UPDATE paragraphs SET reduced = 1 WHERE session_id = ?1 AND seq = ?2",
                params![session_id, seq],
            )?;
        }
        tx.commit()?;
        Ok(updated)
    }

    pub fn load_paragraphs(&self, session_id: &str) -> anyhow::Result<Vec<ParagraphRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT session_id, seq, role, call_id, tool_name, content, reduced, created_at
             FROM paragraphs
             WHERE session_id = ?1
             ORDER BY seq ASC",
        )?;
        let rows = stmt
            .query_map([session_id], row_to_paragraph)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn load_paragraphs_by_seqs(
        &self,
        session_id: &str,
        seqs: &[i64],
    ) -> anyhow::Result<Vec<ParagraphRow>> {
        if seqs.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock();
        let mut out = Vec::with_capacity(seqs.len());
        let mut stmt = conn.prepare(
            "SELECT session_id, seq, role, call_id, tool_name, content, reduced, created_at
             FROM paragraphs
             WHERE session_id = ?1 AND seq = ?2",
        )?;
        for &seq in seqs {
            if let Some(row) = stmt
                .query_row(params![session_id, seq], row_to_paragraph)
                .optional()?
            {
                out.push(row);
            }
        }
        Ok(out)
    }

    pub fn save_compartment_with_outputs(
        &self,
        compartment: &NewCompartment<'_>,
        facts: &[(String, f64)],
        stale_signals: &[(i64, String)],
    ) -> anyhow::Result<CompartmentRow> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;

        tx.execute(
            "INSERT INTO compartments
                (session_id, seq, title, episode_type, xml, start_paragraph, end_paragraph, tokens, archived, tier, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, NULL, ?9)",
            params![
                compartment.session_id,
                compartment.seq,
                compartment.title,
                compartment.episode_type,
                compartment.xml,
                compartment.start_paragraph,
                compartment.end_paragraph,
                compartment.tokens as i64,
                now_str,
            ],
        )?;
        let compartment_id = tx.last_insert_rowid();

        for (fact, importance) in facts {
            tx.execute(
                "INSERT INTO session_facts
                    (session_id, compartment_id, scope_path, fact, importance, status, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)",
                params![
                    compartment.session_id,
                    compartment_id,
                    compartment.scope_path,
                    fact,
                    importance.clamp(0.0, 10.0),
                    now_str,
                ],
            )?;
        }

        for (memory_id, reason) in stale_signals {
            tx.execute(
                "INSERT INTO memory_stale_signals
                    (session_id, compartment_id, memory_id, reason, status, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
                params![
                    compartment.session_id,
                    compartment_id,
                    memory_id,
                    reason,
                    now_str
                ],
            )?;
        }

        tx.commit()?;

        Ok(CompartmentRow {
            id: compartment_id,
            session_id: compartment.session_id.to_owned(),
            seq: compartment.seq,
            title: compartment.title.to_owned(),
            episode_type: compartment.episode_type.to_owned(),
            xml: compartment.xml.to_owned(),
            start_paragraph: compartment.start_paragraph,
            end_paragraph: compartment.end_paragraph,
            tokens: compartment.tokens,
            archived: false,
            tier: None,
            created_at: now,
        })
    }

    pub fn load_compartments(
        &self,
        session_id: &str,
        include_archived: bool,
    ) -> anyhow::Result<Vec<CompartmentRow>> {
        let conn = self.lock();
        let sql = if include_archived {
            "SELECT id, session_id, seq, title, episode_type, xml, start_paragraph, end_paragraph,
                    tokens, archived, tier, created_at
             FROM compartments WHERE session_id = ?1 ORDER BY seq ASC"
        } else {
            "SELECT id, session_id, seq, title, episode_type, xml, start_paragraph, end_paragraph,
                    tokens, archived, tier, created_at
             FROM compartments WHERE session_id = ?1 AND archived = 0 ORDER BY seq ASC"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt
            .query_map([session_id], row_to_compartment)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn archive_compartments(&self, ids: &[i64]) -> anyhow::Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        let mut updated = 0;
        for &id in ids {
            updated += tx.execute("UPDATE compartments SET archived = 1 WHERE id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(updated)
    }

    pub fn list_pending_facts(&self, session_id: &str) -> anyhow::Result<Vec<SessionFactRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, compartment_id, scope_path, fact, importance, status,
                    promoted_memory_id, resolution_note, created_at
             FROM session_facts
             WHERE session_id = ?1 AND status = 'pending'
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([session_id], row_to_fact)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn resolve_fact(
        &self,
        fact_id: i64,
        status: &str,
        promoted_memory_id: Option<i64>,
        note: Option<&str>,
    ) -> anyhow::Result<bool> {
        let now = Utc::now().to_rfc3339();
        let conn = self.lock();
        let updated = conn.execute(
            "UPDATE session_facts
             SET status = ?1, promoted_memory_id = ?2, resolution_note = ?3, processed_at = ?4
             WHERE id = ?5",
            params![status, promoted_memory_id, note, now, fact_id],
        )?;
        Ok(updated > 0)
    }

    pub fn list_pending_stale_signals(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Vec<StaleSignalRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, compartment_id, memory_id, reason, status, created_at
             FROM memory_stale_signals
             WHERE session_id = ?1 AND status = 'pending'
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([session_id], row_to_stale)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn resolve_stale_signal(&self, signal_id: i64, status: &str) -> anyhow::Result<bool> {
        let now = Utc::now().to_rfc3339();
        let conn = self.lock();
        let updated = conn.execute(
            "UPDATE memory_stale_signals SET status = ?1, processed_at = ?2 WHERE id = ?3",
            params![status, now, signal_id],
        )?;
        Ok(updated > 0)
    }

    /// Finds sessions that are not currently running, have pending facts or
    /// stale signals, and have been idle past `cutoff` (or any non-running
    /// session if `cutoff` is `None`).
    pub fn find_sessions_needing_dream(
        &self,
        cutoff: Option<DateTime<Utc>>,
    ) -> anyhow::Result<Vec<PendingDreamSession>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT s.session_id, s.scope_path, s.last_turn_at
             FROM sessions s
             WHERE s.state != 'running'
               AND (EXISTS (SELECT 1 FROM session_facts f WHERE f.session_id = s.session_id AND f.status = 'pending')
                    OR EXISTS (SELECT 1 FROM memory_stale_signals m WHERE m.session_id = s.session_id AND m.status = 'pending'))
             ORDER BY s.last_turn_at ASC",
        )?;

        let mut sessions = Vec::new();
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (session_id, scope_path, last_str) = row?;
            let Ok(last_turn_at) = DateTime::parse_from_rfc3339(&last_str) else {
                continue;
            };
            let last_turn_at = last_turn_at.with_timezone(&Utc);
            if cutoff.is_none_or(|c| last_turn_at <= c) {
                sessions.push(PendingDreamSession {
                    session_id,
                    scope_path,
                    last_turn_at,
                });
            }
        }
        Ok(sessions)
    }

    /// Atomically acquires a multi-process dream lease lock on `session_id`.
    /// Returns `true` if this `owner` now holds the lease.
    pub fn try_acquire_dream_lease(
        &self,
        session_id: &str,
        owner: &str,
        lease_secs: i64,
    ) -> anyhow::Result<bool> {
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let expires_str = (now + Duration::seconds(lease_secs)).to_rfc3339();
        let conn = self.lock();
        let updated = conn.execute(
            "UPDATE sessions
             SET dream_lock_owner = ?1, dream_lock_expires_at = ?2
             WHERE session_id = ?3
               AND (dream_lock_owner IS NULL
                    OR dream_lock_owner = ?1
                    OR dream_lock_expires_at < ?4)",
            params![owner, expires_str, session_id, now_str],
        )?;
        Ok(updated > 0)
    }

    pub fn release_dream_lease(
        &self,
        session_id: &str,
        owner: &str,
        mark_dreamed: bool,
    ) -> anyhow::Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.lock();
        if mark_dreamed {
            conn.execute(
                "UPDATE sessions
                 SET dream_lock_owner = NULL, dream_lock_expires_at = NULL, dreamed_at = ?1
                 WHERE session_id = ?2 AND dream_lock_owner = ?3",
                params![now, session_id, owner],
            )?;
        } else {
            conn.execute(
                "UPDATE sessions
                 SET dream_lock_owner = NULL, dream_lock_expires_at = NULL
                 WHERE session_id = ?1 AND dream_lock_owner = ?2",
                params![session_id, owner],
            )?;
        }
        Ok(())
    }
}

fn parse_ts(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<DateTime<Utc>> {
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
}

fn row_to_paragraph(row: &rusqlite::Row<'_>) -> rusqlite::Result<ParagraphRow> {
    Ok(ParagraphRow {
        session_id: row.get(0)?,
        seq: row.get(1)?,
        role: row.get(2)?,
        call_id: row.get(3)?,
        tool_name: row.get(4)?,
        content: row.get(5)?,
        reduced: row.get::<_, i64>(6)? != 0,
        created_at: parse_ts(row, 7)?,
    })
}

fn row_to_compartment(row: &rusqlite::Row<'_>) -> rusqlite::Result<CompartmentRow> {
    Ok(CompartmentRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        seq: row.get(2)?,
        title: row.get(3)?,
        episode_type: row.get(4)?,
        xml: row.get(5)?,
        start_paragraph: row.get(6)?,
        end_paragraph: row.get(7)?,
        tokens: row.get::<_, i64>(8)?.max(0) as usize,
        archived: row.get::<_, i64>(9)? != 0,
        tier: row.get(10)?,
        created_at: parse_ts(row, 11)?,
    })
}

fn row_to_fact(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionFactRow> {
    Ok(SessionFactRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        compartment_id: row.get(2)?,
        scope_path: row.get(3)?,
        fact: row.get(4)?,
        importance: row.get(5)?,
        status: row.get(6)?,
        promoted_memory_id: row.get(7)?,
        resolution_note: row.get(8)?,
        created_at: parse_ts(row, 9)?,
    })
}

fn row_to_stale(row: &rusqlite::Row<'_>) -> rusqlite::Result<StaleSignalRow> {
    Ok(StaleSignalRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        compartment_id: row.get(2)?,
        memory_id: row.get(3)?,
        reason: row.get(4)?,
        status: row.get(5)?,
        created_at: parse_ts(row, 6)?,
    })
}
