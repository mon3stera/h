//! Asynchronous Compartment compactor (65% trigger -> 80% swap-in).
//!
//! Attaches to `h-core`'s [`AgentCompact`] waterfall pipeline:
//! - Below 65% of `context_window`: fast no-op (`CompactOutcome::Empty`).
//! - At 65%..80%: snapshots the non-reduced raw range and spawns a background
//!   Organizer task on the plugin's chorda `Ctx` (non-blocking).
//! - At >= 80%: awaits/swaps the prepared Compartment into `SessionRuntime`,
//!   persists `session_facts` & `memory_stale_signals`, archives overflow
//!   compartments (>40,000 tokens), and refreshes `<project_memories>`.
//! - Manual `/compact`: swaps a ready Compartment or runs Organizer
//!   synchronously on the current uncompacted range.

use std::sync::Arc;

use chorda::Ctx;
use h_core::{
    event::AgentViewEvent,
    loop_plugin::ViewEvents,
    model::LlmService,
    pipeline::{CompactInput, CompactOutcome, CompactTrigger},
};
use tokio::{sync::Mutex, task::JoinHandle};

use crate::{
    db::NewCompartment,
    organizer::{OrganizerResult, run_organizer},
    session_state::SessionRuntime,
};

struct InFlightOrganizer {
    session_id: String,
    handle: JoinHandle<anyhow::Result<OrganizerResult>>,
}

pub struct AsyncCompactor {
    runtime: Arc<SessionRuntime>,
    llm: LlmService,
    ctx: Ctx,
    in_flight: Mutex<Option<InFlightOrganizer>>,
}

impl AsyncCompactor {
    pub fn new(runtime: Arc<SessionRuntime>, llm: LlmService, ctx: Ctx) -> Self {
        Self {
            runtime,
            llm,
            ctx,
            in_flight: Mutex::new(None),
        }
    }

    /// Cancels any stale background organizer belonging to another session.
    pub async fn reset_for_session(&self, session_id: &str) {
        let mut guard = self.in_flight.lock().await;
        if let Some(existing) = guard.as_ref()
            && existing.session_id != session_id
            && let Some(old) = guard.take()
        {
            old.handle.abort();
        }
    }

    pub async fn handle_compact(&self, input: CompactInput) -> anyhow::Result<CompactOutcome> {
        let cfg = &self.runtime.config().context;
        self.runtime
            .sync_canonical(&input.session_id, &input.canonical);

        match input.trigger {
            CompactTrigger::Manual => self.handle_manual(input).await,
            CompactTrigger::Auto => {
                if input.context_window == 0 || input.context_window == usize::MAX {
                    return Ok(CompactOutcome::Empty);
                }
                let trigger_tokens =
                    ((input.context_window as f64) * cfg.async_compact_trigger_ratio) as usize;
                let swap_tokens =
                    ((input.context_window as f64) * cfg.async_compact_swap_ratio) as usize;

                if input.context_tokens < trigger_tokens {
                    return Ok(CompactOutcome::Empty);
                }

                if input.context_tokens < swap_tokens {
                    return self.maybe_schedule_background(&input).await;
                }

                // >= 80%: swap in prepared compartment (or run sync fallback).
                self.swap_or_run_sync(&input, true).await
            }
        }
    }

    async fn maybe_schedule_background(
        &self,
        input: &CompactInput,
    ) -> anyhow::Result<CompactOutcome> {
        let mut guard = self.in_flight.lock().await;
        if let Some(existing) = guard.as_ref() {
            if existing.session_id == input.session_id {
                return Ok(CompactOutcome::Scheduled);
            }
            if let Some(old) = guard.take() {
                old.handle.abort();
            }
        }

        // Snapshot everything up to now (65% mark); everything added between
        // 65% and 80% will naturally form the kept ~15% tail at swap time!
        let Some(snapshot) =
            self.runtime
                .snapshot_raw_range(&input.session_id, &input.canonical, None)
        else {
            return Ok(CompactOutcome::Empty);
        };

        let runtime = Arc::clone(&self.runtime);
        let llm = self.llm.clone();
        let ctx = self.ctx.clone();
        let session_id = input.session_id.clone();
        let seq = self.runtime.next_compartment_seq();
        let start_seq = snapshot.start_seq;
        let end_seq = snapshot.end_seq;

        let Some(handle) = self.ctx.spawn(async move {
            emit_notice(
                &ctx,
                format!("Generating compartment #{seq} (§{start_seq}-{end_seq}§)..."),
            );
            tracing::info!(
                event = "magic_context.organizer.started",
                mode = "async",
                session_id,
                compartment_seq = seq,
                start_seq,
                end_seq,
            );
            let result = run_organizer(&*llm.0, &runtime, &session_id, snapshot).await;
            if let Ok(ref organizer_result) = result {
                emit_notice(
                    &ctx,
                    format!(
                        "Compartment #{seq} ready (§{}-{}§): {}",
                        organizer_result.start_seq,
                        organizer_result.end_seq,
                        organizer_result.parsed.title,
                    ),
                );
            }
            result
        }) else {
            return Ok(CompactOutcome::Empty);
        };

        *guard = Some(InFlightOrganizer {
            session_id: input.session_id.clone(),
            handle,
        });

        Ok(CompactOutcome::Scheduled)
    }

    async fn handle_manual(&self, input: CompactInput) -> anyhow::Result<CompactOutcome> {
        self.swap_or_run_sync(&input, false).await
    }

    async fn swap_or_run_sync(
        &self,
        input: &CompactInput,
        keep_tail_on_sync: bool,
    ) -> anyhow::Result<CompactOutcome> {
        // 1. If a background organizer for this session is already running or
        //    finished, consume it first.
        let taken = {
            let mut guard = self.in_flight.lock().await;
            if guard
                .as_ref()
                .is_some_and(|job| job.session_id == input.session_id)
            {
                guard.take()
            } else {
                None
            }
        };

        if let Some(job) = taken {
            match job.handle.await {
                Ok(Ok(result)) => {
                    return self.commit_result(&input.session_id, result);
                }
                Ok(Err(error)) => {
                    tracing::warn!(
                        event = "magic_context.organizer.async_failed_falling_back_sync",
                        error = error.to_string(),
                    );
                }
                Err(join_err) => {
                    tracing::warn!(
                        event = "magic_context.organizer.join_failed",
                        error = join_err.to_string(),
                    );
                }
            }
        }

        // 2. Synchronous fallback (e.g. a single huge output jumped straight
        //    past 80%, or user ran `/compact` before 65%).
        let tail_budget = if keep_tail_on_sync && input.context_window < usize::MAX {
            Some(
                ((input.context_window as f64) * self.runtime.config().context.tail_keep_ratio)
                    as usize,
            )
        } else {
            None
        };

        let Some(snapshot) =
            self.runtime
                .snapshot_raw_range(&input.session_id, &input.canonical, tail_budget)
        else {
            return Ok(CompactOutcome::Empty);
        };

        let seq = self.runtime.next_compartment_seq();
        emit_notice(
            &self.ctx,
            format!(
                "Generating compartment #{seq} (§{}-{}§)...",
                snapshot.start_seq, snapshot.end_seq,
            ),
        );

        let result =
            run_organizer(&*self.llm.0, &self.runtime, &input.session_id, snapshot).await?;
        emit_notice(
            &self.ctx,
            format!(
                "Compartment #{seq} ready (§{}-{}§): {}",
                result.start_seq, result.end_seq, result.parsed.title,
            ),
        );
        self.commit_result(&input.session_id, result)
    }

    fn commit_result(
        &self,
        session_id: &str,
        result: OrganizerResult,
    ) -> anyhow::Result<CompactOutcome> {
        let seq = self.runtime.next_compartment_seq();
        let new_comp = NewCompartment {
            session_id,
            scope_path: self.runtime.scope_path(),
            seq,
            title: &result.parsed.title,
            episode_type: &result.parsed.episode_type,
            xml: &result.parsed.compartment_xml,
            start_paragraph: result.start_seq,
            end_paragraph: result.end_seq,
            tokens: result.parsed.compartment_tokens,
        };

        let (saved, archived_compartments) = self.runtime.commit_compartment(
            &new_comp,
            &result.parsed.facts,
            &result.parsed.stale_signals,
        )?;

        tracing::info!(
            event = "magic_context.compartment.committed",
            session_id,
            compartment_seq = saved.seq,
            start_paragraph = saved.start_paragraph,
            end_paragraph = saved.end_paragraph,
            compartment_tokens = saved.tokens,
            facts_extracted = result.parsed.facts.len(),
            stale_signals = result.parsed.stale_signals.len(),
            archived_compartments,
        );

        Ok(CompactOutcome::Applied {
            total_tokens: result.llm_total_tokens,
            notice: Some(format!(
                "Compartment #{} applied (§{}-{}§): {}",
                saved.seq, saved.start_paragraph, saved.end_paragraph, saved.title,
            )),
        })
    }
}

fn emit_notice(ctx: &Ctx, message: String) {
    if let Some(view_events) = ctx.get::<ViewEvents>() {
        view_events.broadcast(AgentViewEvent::Notice(message));
    }
}
