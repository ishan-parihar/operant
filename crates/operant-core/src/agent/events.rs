//! `events` — method-group impl block extracted verbatim from agent/mod.rs.

use crate::client::Message;
use crate::database::Database;
use tracing::{debug, warn};

use super::*;

/// Process-global turn-id counter.
///
/// Function-local at `record_user_turn` before the rewind-mark reseed
/// (2026-10-29): a session switch re-derives this session's marks from its
/// rehydrated conversation, and those marks need ids from the SAME counter
/// so a fork's id stays unique across the process lifetime.
static NEXT_TURN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_turn_id() -> u64 {
    NEXT_TURN_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl OperantAgent {
    /// Send an event to the channel
    pub(crate) async fn emit(&self, event: AgentEvent) {
        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(event).await;
        }
    }

    /// Loop-level per-request ceiling — the `request_timeout` config wired as
    /// the run loop's own budget (hermes `request_timeout_secs` parity, the
    /// audit's dead-field fix). Raised to the R2 reasoning stale-timeout floor
    /// for known reasoning models so a long-thinking model is never killed by
    /// the loop ceiling — the floor is a FLOOR, applied as `max(configured,
    /// floor)` exactly like the client's `effective_timeout`.
    pub(crate) fn loop_request_timeout(&self) -> std::time::Duration {
        let model = self.model();
        // An explicit per-model budget is the operator's decision and wins
        // over the global budget AND over the built-in floor (the floor
        // table's own contract: it applies "only when no explicit
        // user-configured per-model timeout exists"). It is also the only
        // lever that covers a local alias — `large-stack` is a name the
        // vendor-slug floor table can never match.
        if let Some(explicit) = crate::reasoning_timeouts::explicit_model_timeout(
            &self.config.model_request_timeouts,
            &model,
        ) {
            return explicit;
        }
        let configured = self.config.request_timeout;
        match crate::reasoning_timeouts::get_reasoning_stale_timeout_floor(&model) {
            Some(floor) => configured.max(std::time::Duration::from_secs(floor)),
            None => configured,
        }
    }

    /// Run a model call under the loop-level request budget. On expiry, the
    /// future is dropped and a retryable `Agent` error is produced (its
    /// "timed out" text also feeds the R2 thinking-timeout detection for
    /// reasoning models).
    pub(crate) async fn call_with_loop_timeout<F, T>(&self, fut: F) -> crate::error::Result<T>
    where
        F: std::future::Future<Output = crate::error::Result<T>>,
    {
        self.race_interrupt(fut, Some(self.loop_request_timeout()))
            .await
    }

    /// Stamp stream progress: a chunk arrived.
    pub(crate) fn note_stream_progress(&self) {
        if let Ok(mut at) = self.stream_progress_at.lock() {
            *at = Some(std::time::Instant::now());
        }
    }

    /// When the current/last stream last made progress.
    pub(crate) fn stream_progress_at(&self) -> Option<std::time::Instant> {
        self.stream_progress_at.lock().ok().and_then(|at| *at)
    }

    /// Run a stream consumption racing only the interrupt flag. A stream has
    /// no total ceiling — it may run as long as it keeps producing data; the
    /// idle limit lives inside `process_stream` (per chunk).
    pub(crate) async fn call_interruptible<F, T>(&self, fut: F) -> crate::error::Result<T>
    where
        F: std::future::Future<Output = crate::error::Result<T>>,
    {
        self.race_interrupt(fut, None).await
    }

    async fn race_interrupt<F, T>(
        &self,
        fut: F,
        budget: Option<std::time::Duration>,
    ) -> crate::error::Result<T>
    where
        F: std::future::Future<Output = crate::error::Result<T>>,
    {
        let ceiling = async move {
            match budget {
                Some(budget) => tokio::time::sleep(budget).await,
                None => std::future::pending::<()>().await,
            }
            budget.unwrap_or_default()
        };
        // T2: race the request against BOTH the budget ceiling and the
        // interrupt flag so a Ctrl-C on the one-shot path aborts the
        // in-flight request instead of waiting for it (or the timeout) to
        // complete. The interrupt branch returns an `Interrupted`-style
        // error; the loop's error handlers bail out on the flag before
        // classifying, so it never enters the retry/rotate path.
        let interrupt_flag = self.interrupt_flag.clone();
        let interrupt_fut = async move {
            loop {
                if interrupt_flag.is_triggered() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            crate::error::Error::Agent(
                "Interrupted by user — in-flight LLM request aborted".to_string(),
            )
        };
        tokio::select! {
            result = fut => result,
            budget = ceiling => {
                warn!(budget = ?budget, "LLM request exceeded loop request_timeout ceiling");
                // TYPED, not a generic `Agent` string: the cron seam's bounded
                // transient retry, the turn's retry arm and the gateway's turn
                // classification all branch on the error TYPE. An untyped
                // string here made every one of them treat a slow provider as
                // "give up" (2026-11-12 audit).
                Err(crate::error::Error::RequestTimeout {
                    budget,
                    guidance: String::new(),
                })
            }
            interrupted = interrupt_fut => {
                warn!("Interrupt flag triggered — aborting in-flight LLM request");
                Err(interrupted)
            }
        }
    }

    /// R2: append thinking-timeout guidance to a final (post-retry) error when
    /// the failure is a transport error on a known reasoning model with no
    /// content arrived (upstream idle-killed the thinking phase). Only fires
    /// after the retry budget is exhausted — the raw error flows through the
    /// retry loop unannotated so classification is unaffected.
    pub(crate) fn annotate_thinking_timeout(
        &self,
        err: crate::error::Error,
    ) -> crate::error::Error {
        // Streaming path: the flag is set by process_stream when the failure
        // happened with no content arrived. Non-streaming path: detect the
        // transport error on a known reasoning model directly.
        let hit = self
            .thinking_timeout_hit
            .load(std::sync::atomic::Ordering::Relaxed)
            || crate::reasoning_timeouts::is_thinking_timeout(&self.model(), &err.to_string());
        if hit {
            let guidance =
                crate::reasoning_timeouts::build_thinking_timeout_guidance(&self.model());
            warn!(
                error = %err,
                "Thinking-timeout detected on reasoning model — appending guidance"
            );
            match err {
                // A typed request timeout stays TYPED — the guidance rides as
                // the variant's own field. Re-wrapping it into `Agent` (the
                // old body) handed the untyped string to the cron seam's
                // transient-retry gate, which cannot retry an `Agent` error,
                // so the one model class that needs the ceiling raised was
                // also the one class whose retry was silently disabled.
                crate::error::Error::RequestTimeout { budget, .. } => {
                    crate::error::Error::RequestTimeout { budget, guidance }
                }
                other => crate::error::Error::Agent(format!("{other}{guidance}")),
            }
        } else {
            err
        }
    }

    /// T3: emit a `RateLimitNotice` AgentEvent when the classified failure is
    /// a rate limit (429), surfacing the Retry-After (when known) so the
    /// CLI/TUI can show "limit reached, retry in Ns" (hermes
    /// `_capture_rate_limits` parity). No-op for other failure classes.
    pub(crate) async fn emit_rate_limit_notice(
        &self,
        classified: &ClassifiedError,
        err: &crate::error::Error,
    ) {
        use crate::agent::error_classifier::FailoverReason;
        if !matches!(
            classified.reason,
            FailoverReason::RateLimit | FailoverReason::UpstreamRateLimit
        ) {
            return;
        }
        let retry_after_secs = match err {
            crate::error::Error::RateLimited { retry_after } => Some(retry_after.as_secs()),
            crate::error::Error::Provider {
                retry_after: Some(d),
                ..
            } => Some(d.as_secs()),
            _ => None,
        };
        self.emit(AgentEvent::RateLimitNotice { retry_after_secs })
            .await;
    }

    /// Emit `AgentEvent::RetryScheduled` when the turn loop is about to
    /// re-issue the LLM request. One-line wrapper so each of the five retry
    /// sites in `run.rs` stays a single call.
    pub(crate) async fn emit_retry_scheduled(
        &self,
        attempt: usize,
        max_attempts: usize,
        reason: &str,
    ) {
        self.emit(AgentEvent::RetryScheduled {
            attempt,
            max_attempts,
            reason: reason.to_string(),
        })
        .await;
    }

    /// Add a message to the conversation history
    pub async fn add_message(&self, message: Message) {
        let mut conv = self.conversation.write().await;
        conv.push(message);
    }

    /// Add a message to the conversation AND persist it (RT-524).
    ///
    /// The mid-turn steers and the reasoning-only nudges were added to the
    /// live conversation only, so the DB transcript and the live
    /// conversation were two DIFFERENT histories — and a resumed session
    /// came back without the guidance the operator gave.
    pub(crate) async fn add_and_persist_message(&self, message: Message) {
        let session_id = self.session_id();
        self.add_message(message.clone()).await;
        let Some(session_id) = session_id else {
            return;
        };
        if let Err(e) = self.database.save_model_message(
            &session_id,
            &message,
            &chrono::Utc::now().to_rfc3339(),
            None,
        ) {
            tracing::warn!(
                error = %e,
                session_id = %session_id,
                "the injected row could not be persisted — the transcript is \
                 missing the operator's guidance"
            );
        }
    }

    /// Persist an assistant message with every model-visible field intact.
    ///
    /// Tool calls, reasoning, and the provider finish reason are part of the
    /// transcript contract. The short database writer drops them, which is why
    /// a resumed tool-using turn used to lose the tool result context.
    pub(crate) async fn persist_assistant_message(
        &self,
        session_id: &str,
        message: &Message,
        finish_reason: Option<String>,
    ) {
        // (RT-524) ONE writer for every transcript path: the live turn, the
        // rewound fork and the interrupted tail all go through
        // `save_model_message`, so no path can drop the tool history.
        if let Err(e) = self.database.save_model_message(
            session_id,
            message,
            &chrono::Utc::now().to_rfc3339(),
            finish_reason,
        ) {
            tracing::warn!(error = %e, session_id = %session_id, "failed to persist assistant message");
        }
    }

    /// (iter-2366) Record what has been streamed so far this turn, so an
    /// interrupted turn can commit the answer the operator actually saw.
    ///
    /// Called from the stream path on every content chunk. Deliberately a
    /// `try_write` on a std lock, never an await: this sits in the chunk loop,
    /// and a blocked stream is worse than a missed partial.
    pub(crate) fn record_partial_text(&self, text: &str) {
        if let Ok(mut partial) = self.partial_text.try_write() {
            partial.push_str(text);
        }
    }

    /// This turn's streamed text so far, empty when nothing has arrived.
    pub(crate) fn partial_text_snapshot(&self) -> String {
        self.partial_text
            .read()
            .map(|partial| partial.clone())
            .unwrap_or_default()
    }

    /// (2026-10-14 batch, plan 04) Commit the interrupted tail: the partial
    /// assistant text plus synthetic "Cancelled…" tool results for calls
    /// that never finished. Runs under ONE conversation write so the store
    /// is never observed half-written. Persists each appended message so a
    /// resume sees the same history.
    ///
    /// Deliberately does NOT append "Operation interrupted." — strict
    /// providers' alternation is handled at request-build time by
    /// message_safety, not by mutating the store.
    pub(crate) async fn commit_interrupted_tail(&self, partial: Option<&str>) {
        let session_id = self.session_id().unwrap_or_default();
        let timestamp = chrono::Utc::now().to_rfc3339();

        // (iter-2366) A caller that passes nothing is asking for "whatever this
        // turn produced", and the agent is the only party that has it: the six
        // call sites in the run loop all pass `None`, so every
        // drain-interrupted turn persisted the question and the completed tool
        // rows and dropped the answer. The TUI's watchdog still passes its own
        // buffer explicitly, and that wins.
        let agent_partial;
        let partial: Option<&str> = match partial {
            Some(text) => Some(text),
            None => {
                agent_partial = self.partial_text_snapshot();
                if agent_partial.is_empty() {
                    None
                } else {
                    Some(agent_partial.as_str())
                }
            }
        };

        // Phase 1 (under the write lock): decide the appends, apply them.
        let mut to_persist: Vec<Message> = Vec::new();
        {
            let mut conv = self.conversation.write().await;

            // (a) Partial assistant text, verbatim.
            if let Some(text) = partial.filter(|t| !t.is_empty()) {
                // If the interrupted stream already committed its assistant
                // message (the run loop's normal path got there first), skip.
                let last_was_this_text = conv
                    .last()
                    .is_some_and(|m| m.role == crate::client::Role::Assistant && m.content == text);
                if !last_was_this_text {
                    let msg = crate::client::Message::assistant(text.to_string());
                    to_persist.push(msg.clone());
                    conv.push(msg);
                }
            }

            // (b) Pair every unanswered tool call in the last assistant
            // message with a truthful synthetic result. (API pairing rule —
            // message_safety would otherwise "repair" by dropping calls,
            // which is the context mutation the user forbade.)
            let unanswered: Vec<crate::client::ToolCall> = conv
                .iter()
                .rev()
                .find(|m| m.role == crate::client::Role::Assistant)
                .and_then(|m| m.tool_calls.clone())
                .map(|calls| {
                    let answered: std::collections::HashSet<&str> = conv
                        .iter()
                        .filter(|m| m.role == crate::client::Role::Tool)
                        .filter_map(|m| m.tool_call_id.as_deref())
                        .collect();
                    calls
                        .into_iter()
                        .filter(|c| !answered.contains(c.id.as_str()))
                        .collect()
                })
                .unwrap_or_default();
            for call in unanswered {
                let msg = crate::client::Message::tool(
                    call.id.clone(),
                    "Cancelled by the user before this call finished.",
                );
                to_persist.push(msg.clone());
                conv.push(msg);
            }
        }
        // Phase 2 (lock released): persist what was appended.
        //
        // The error is REPORTED, not dropped (RT-283): this function cannot
        // return a Result (it runs on the abort path), so the failure is
        // logged — the old `let _ =` made a transcript that silently lost
        // the cancelled tool rows indistinguishable from a clean one.
        for msg in to_persist {
            // (RT-524) The SAME writer the live turn uses: the short writer
            // dropped the tool call ids and the tool calls, so an interrupted
            // tail had no tool history either.
            if let Err(e) = self
                .database
                .save_model_message(&session_id, &msg, &timestamp, None)
            {
                tracing::warn!(
                    session_id = %session_id,
                    role = %msg.role.as_str(),
                    error = %e,
                    "Interrupted-tail commit could not be persisted — the transcript is missing this row"
                );
            }
        }
    }

    /// (plan 04) Post-abort repair: the watchdog aborted the task after the
    /// grace window; run the same tail-commit logic on the store. The TUI
    /// supplies the partial text (it still holds the streamed buffer).
    pub async fn repair_after_abort(&self, partial: Option<String>) {
        self.commit_interrupted_tail(partial.as_deref()).await;
    }

    /// Add a user message
    pub async fn user_message(&self, content: impl Into<String>) {
        self.add_message(Message::user(content)).await;
    }

    /// Get current conversation
    pub async fn conversation(&self) -> Vec<Message> {
        self.conversation.read().await.clone()
    }

    /// Manual compaction (`/compact`): fold the stored conversation's older
    /// completed exchanges with the same store-safe micro-compaction the
    /// soft threshold uses (`context_management::micro_compact`) — the
    /// protected head and recent tail stay verbatim, tool pairs never split.
    /// Runs until nothing more folds. Returns `(messages_before,
    /// messages_after)` and emits the usual Compaction events.
    pub async fn compact_history_now(&self) -> (usize, usize) {
        use crate::context_management as cm;
        self.bump_conv_epoch(); // (plan 05) non-append mutation
        // Plan 06 P1: the user asked for compaction, so the next request may
        // rewrite history (`BustPermission::Explicit`).
        self.explicit_bust
            .store(true, std::sync::atomic::Ordering::Release);
        let (before, tokens_before, after, tokens_after) = {
            let mut conv = self.conversation.write().await;
            let before = conv.len();
            let tokens_before = cm::estimate_total_tokens(&conv);
            // Each fold replaces an exchange with one marker; stop when a fold
            // no longer shrinks the store (nothing left but markers/tail).
            loop {
                let len = conv.len();
                if cm::micro_compact(
                    &mut conv,
                    cm::MICRO_COMPACTION_HEAD_KEEP,
                    cm::MICRO_COMPACTION_TAIL_KEEP,
                    cm::MICRO_COMPACTION_FOLD_MAX_CHARS,
                )
                .is_none()
                    || conv.len() >= len
                {
                    break;
                }
            }
            (
                before,
                tokens_before,
                conv.len(),
                cm::estimate_total_tokens(&conv),
            )
        };
        self.emit(AgentEvent::CompactionStarted { tokens_before })
            .await;
        self.emit(AgentEvent::CompactionCompleted {
            tokens_before,
            tokens_after,
            messages_before: before,
            messages_after: after,
        })
        .await;
        (before, after)
    }

    /// Q6 ruling (2026-12-05): the autocompactor MOUNTS at agent turn end
    /// with the marker default. After a terminal reply, when the STORED
    /// conversation crosses the soft threshold (40% of the window), fold its
    /// oldest completed exchanges into markers — the same `micro_compact`
    /// fold `compact_history_now` and the build-time micro-compaction run —
    /// so the next turn's request starts under budget instead of discovering
    /// the pressure mid-request.
    ///
    /// Unlike the build-time path this is NOT opt-in: the mount is the
    /// ruling. `with_turn_end_autocompact(false)` is the disarm. The fold
    /// mutates the store, not a built request, and does NOT arm
    /// `explicit_bust` — an automatic fold never claims rewrite permission;
    /// the threshold is the trigger, exactly as the build-time fold's doc
    /// argues.
    pub async fn maybe_autocompact_turn_end(&self) {
        use crate::context_management as cm;
        if !self.turn_end_autocompact {
            return;
        }
        let window = self.effective_context_window();
        if window == 0 {
            return;
        }
        let soft = window * cm::MICRO_COMPACTION_THRESHOLD_PERCENT / 100;
        // Fold to a TARGET below the threshold, not to the threshold itself —
        // landing exactly on it re-triggers on the next turn's append, which
        // makes a rewrite sticky (same reasoning as the build-time fold).
        let headroom = soft * cm::MICRO_COMPACTION_FOLD_HEADROOM_PERCENT / 100;
        let target = soft.saturating_sub(headroom).max(1);
        let estimated = {
            let conv = self.conversation.read().await;
            cm::estimate_total_tokens(&conv)
        };
        if estimated <= soft {
            return;
        }
        let (before, tokens_before, folds) = {
            let mut conv = self.conversation.write().await;
            let before = conv.len();
            let tokens_before = cm::estimate_total_tokens(&conv);
            let mut folds = 0usize;
            while cm::estimate_total_tokens(&conv) > target {
                let len = conv.len();
                if cm::micro_compact(
                    &mut conv,
                    cm::MICRO_COMPACTION_HEAD_KEEP,
                    cm::MICRO_COMPACTION_TAIL_KEEP,
                    cm::MICRO_COMPACTION_FOLD_MAX_CHARS,
                )
                .is_none()
                    || conv.len() >= len
                {
                    break;
                }
                folds += 1;
            }
            (before, tokens_before, folds)
        };
        if folds == 0 {
            return;
        }
        // Bump the epoch ONLY when something folded — an unconditional bump
        // makes every rewind mark look folded when it is not (same rule the
        // build-time fold states at its own bump site).
        self.bump_conv_epoch(); // (plan 05) non-append mutation
        let conv = self.conversation.read().await;
        let after = conv.len();
        let tokens_after = cm::estimate_total_tokens(&conv);
        drop(conv);
        self.emit(AgentEvent::CompactionStarted { tokens_before })
            .await;
        self.emit(AgentEvent::CompactionCompleted {
            tokens_before,
            tokens_after,
            messages_before: before,
            messages_after: after,
        })
        .await;
        tracing::info!(
            folds,
            estimated_before = estimated,
            soft_threshold = soft,
            "Turn-end autocompactor folded the oldest exchanges below the soft threshold"
        );
    }

    /// Clear the conversation for the **current session** and reset per-session
    /// state. Called on /new, /reset, and session switches.
    ///
    /// This wipes only the session the agent is currently addressing, not a
    /// global slot. A session that was already handed back to the store on a
    /// retarget keeps its own transcript, so two sessions can no longer wipe
    /// each other by sharing one agent.
    #[expect(
        clippy::expect_used,
        reason = "poisoned lock: panic is the intended recovery"
    )]
    pub async fn clear_history(&self) {
        self.bump_conv_epoch(); // (plan 05) non-append mutation
        // Notify memory provider of session end before clearing.
        // This fires at actual session boundaries so the graph captures
        // session-level patterns. Ported from hermes-agent's
        // MemoryManager.on_session_end() pattern.
        //
        // Clone the snapshot under the read lock, then drop it before
        // acquiring the write lock — prevents TOCTOU race where another
        // task modifies the conversation between read() and write().
        let snapshot = {
            let conv = self.conversation.read().await;
            conv.clone()
        };
        // Route through the executor when available for FIFO ordering.
        {
            let exec_guard = self
                .memory_sync_executor
                .lock()
                .expect("memory_sync_executor mutex poisoned — programmer error");
            if let Some(executor) = exec_guard.as_ref() {
                executor.submit_session_end(&snapshot);
            } else if let Some(provider) = &self.memory_provider {
                provider.on_session_end(&snapshot);
            }
        }
        let mut conv = self.conversation.write().await;
        conv.clear();
        drop(conv);
        // Delete the wiped session from the store too -- resident copy AND
        // database rows. Without this the store would still hold the pre-wipe
        // transcript and the very next acquire would rehydrate the history /new
        // was called to discard (RT-389). Before iter-2681 only the resident copy
        // was dropped and the rows survived, which is exactly that defect.
        //
        // A failed durable delete is surfaced, not swallowed: the operator's
        // history is supposed to be gone, and silently keeping it while the
        // in-memory view looks clean is the failure this fixes.
        if let Some(id) = self.session_id() {
            let key = crate::session::SessionKey::new(id.clone());
            match self.sessions.discard(&key) {
                Ok(0) => {
                    // Nothing was persisted -- a memory-only session. Still a
                    // successful discard, so nothing to report.
                }
                Ok(n) => {
                    tracing::debug!(rows = n, session = %id, "discarded session transcript");
                }
                Err(e) => {
                    tracing::error!(
                        session = %id,
                        error = %e,
                        "failed to delete the session's persisted transcript -- the history \
                         survives on disk after /new"
                    );
                }
            }
        }
        // Reset LLM compressor state so the next session starts fresh.
        // Without this, a previous session's summary would bleed into
        // the new session's compression context.
        if let Some(ref compressor) = self.llm_compressor {
            compressor.lock().await.reset();
        }
        // Notify memory provider of session switch (reset=true).
        // This fires on /new, /reset, and session switches so the
        // graph knows the session boundary. Ported from hermes-agent's
        // MemoryManager.on_session_switch() pattern.
        // Use the existing public method for consistency.
        if let Some(provider) = &self.memory_provider {
            let old_id = self.session_id().unwrap_or_default();
            provider.on_session_switch(&old_id, &old_id, true);
        }
    }

    /// Notify the memory provider that the session_id has rotated.
    /// Ported from hermes-agent's MemoryManager.on_session_switch().
    /// Fires on /resume, /branch, /reset, /new, and context compression.
    pub fn notify_session_switch(
        &self,
        new_session_id: &str,
        parent_session_id: &str,
        reset: bool,
    ) {
        if let Some(provider) = &self.memory_provider {
            provider.on_session_switch(new_session_id, parent_session_id, reset);
        }
    }

    /// Notify the memory provider of a built-in memory write.
    /// Mirrors the write to the memory backend so it stays in sync with
    /// MEMORY.md / USER.md changes. Uses the background executor
    /// when available to avoid blocking the agent loop.
    pub fn notify_memory_write(&self, action: &str, target: &str, content: &str) {
        // Use try_lock() to avoid blocking — if the mutex is held by shutdown,
        // just drop the write silently.
        if let Ok(exec_guard) = self.memory_sync_executor.try_lock() {
            if let Some(executor) = exec_guard.as_ref() {
                executor.submit_memory_write(action, target, content);
            } else if let Some(provider) = &self.memory_provider {
                provider.on_memory_write(action, target, content);
            }
        } else {
            debug!("memory_sync_executor lock contended — memory_write notification dropped");
        }
    }

    /// Notify the memory provider of a delegation result.
    /// The parent's memory provider gets the task+result pair as an
    /// observation of what was delegated and what came back.
    /// Uses the background executor when available.
    pub fn notify_delegation(&self, task: &str, result: &str) {
        if let Ok(exec_guard) = self.memory_sync_executor.try_lock() {
            if let Some(executor) = exec_guard.as_ref() {
                executor.submit_delegation(task, result);
            } else if let Some(provider) = &self.memory_provider {
                provider.on_delegation(task, result);
            }
        } else {
            debug!("memory_sync_executor lock contended — delegation notification dropped");
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "poisoned lock: panic is the intended recovery"
    )]
    /// Gracefully shut down the memory sync executor.
    /// Drains pending jobs (up to 5s) then abandons remaining work.
    /// Call this during agent shutdown to avoid losing in-flight writes.
    /// Takes `&self` (not `&mut self`) so it works through `Arc<OperantAgent>`.
    pub async fn shutdown_memory_executor(&self) {
        let executor = self
            .memory_sync_executor
            .lock()
            .expect("memory_sync_executor mutex poisoned — programmer error")
            .take();
        if let Some(executor) = executor {
            executor.shutdown().await;
        }
    }

    /// Get a reference to the database
    pub fn db(&self) -> &Database {
        &self.database
    }

    /// Update the model at runtime. Used by the gateway to apply
    /// per-session model overrides via /model command. (iter-162 —
    /// closes ponytail-audit gap B36: 'model_override is read but
    /// never applied — the agent's config.model is private.')
    ///
    /// Takes &self (not &mut self) so it works through `Arc<OperantAgent>`.
    /// Uses `Arc<RwLock<String>>` for the model override, checked at each
    /// run() call.
    pub fn set_model(&self, model: impl Into<String>) {
        let new_model = model.into();
        tracing::info!(model = %new_model, "Agent model override set at runtime");
        *self
            .model_override
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(new_model);
    }

    /// Clear the runtime model override, so the agent falls back to its
    /// configured model (RT-535).
    ///
    /// The override lives on the AGENT, and the gateway's agent now belongs
    /// to a SLOT that serves several sessions — so a chat with no model of
    /// its own would inherit the previous chat's.
    pub fn clear_model_override(&self) {
        *self
            .model_override
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// Swap the attached [`SkillManager`] at
    /// runtime (RT-175 — the gateway's `/reload-skills`). Rescans the
    /// configured skills directory and installs the result; the frozen
    /// prefix reads the field on every build (no memoization), so the new
    /// skill list reaches the very next request without a restart. Takes
    /// `&self` through `Arc<OperantAgent>` like [`Self::set_model`].
    /// `None` detaches skills entirely (the frozen prefix then carries no
    /// `<available_skills>` block, matching the never-attached state).
    pub fn set_skill_manager(&self, skill_manager: Option<SkillManager>) {
        let count = skill_manager.as_ref().map(|m| m.list().len()).unwrap_or(0);
        tracing::info!(skills = count, "Agent skill manager swapped at runtime");
        *self
            .skill_manager
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = skill_manager;
    }

    /// Plan 2026-10-28 Phase B — capability manager provides the
    /// `<available_capabilities>` block in the frozen prefix. Swapped at
    /// runtime via `set_capability_manager`, mirroring the skill manager
    /// pattern. The frozen prefix re-reads it on every build (no
    /// memoization), so a swap lands on the very next request.
    pub fn set_capability_manager(
        &self,
        capability_manager: Option<crate::tools::cli_discovery::CapabilityManager>,
    ) {
        let count = capability_manager
            .as_ref()
            .map(|m| m.list_cli_capabilities().len())
            .unwrap_or(0);
        tracing::info!(
            capabilities = count,
            "Agent capability manager swapped at runtime"
        );
        *self
            .capability_manager
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = capability_manager;
    }

    /// Retarget the agent's model client at another OpenAI-compatible
    /// endpoint at runtime (`/connect`). Takes `&self` like [`Self::set_model`].
    /// Without this the client built at startup keeps hitting the original
    /// `client.base_url` no matter which provider the user picks.
    pub fn set_endpoint(&self, base_url: &str, api_key: Option<&str>) {
        tracing::info!(base_url, "Agent endpoint retargeted at runtime");
        self.client.set_endpoint(base_url, api_key);
    }

    /// The endpoint the agent's client is currently using.
    ///
    /// A caller retargeting on a CHANGE needs this: `set_endpoint` with no
    /// key empties a pool-backed client's credentials, so calling it every
    /// turn for an endpoint that did not change would break the agent.
    pub fn base_url(&self) -> Option<String> {
        self.client.base_url()
    }

    /// The credential the agent's client is currently using.
    ///
    /// A caller that retargets the endpoint needs this: handing the client
    /// back the key it is already using keeps its credentials when the new
    /// endpoint's key is not known.
    pub fn current_api_key(&self) -> Option<String> {
        self.client.current_api_key()
    }

    /// Swap the running client's credential without rebuilding it.
    ///
    /// The client captured its key when it was constructed, so a key
    /// rotated in `.env` (or anywhere else) never reached the live
    /// request path on its own — the reload wrote the process environment
    /// and the running agent kept using the key it was built with. This
    /// is the seam the gateway's per-turn `.env` reload uses.
    ///
    /// This REPLACES the stored credential's secret, not just the runtime
    /// key: a pool-backed client re-reads its credential from the pool
    /// before every request, so a key set only on the inner client would
    /// be overwritten on the next turn.
    pub fn set_api_key(&self, api_key: &str) {
        tracing::info!("Agent credential rotated at runtime");
        self.client.rotate_credential_value(api_key);
    }

    /// Rebuild the rewind marks for a freshly rehydrated conversation.
    ///
    /// `user_turns` is process-global and only ever grows — `record_user_turn`
    /// pushes at turn time and nothing cleared it on a retarget. So a host
    /// that loads an OLD session (the TUI's session switch, the cron path)
    /// and then opens the rewind selector gets either an EMPTY mark list
    /// (the turns happened before this process started) or a STRANGER's
    /// (the marks of whichever session turned last). The selector's arrows
    /// then move an index over nothing and every key reads as dead.
    ///
    /// RT-175 solved the narrower half of this for the gateway's `/undo`
    /// with `conversation_rewind_marks` (a conversation-FILTER over the
    /// process-global list). This closes the other half: the marks are
    /// re-derived from the conversation the agent actually holds, so the
    /// list is always exactly this session's turns, in order.
    ///
    /// Ids are re-derived rather than reused: `UserTurnMark::turn_id` is only
    /// meaningful within the process (the fork writes it to the store, the
    /// selector reads it back), and a rehydrated conversation has no ids
    /// until the next rewind forks it. The conv_index is what the cut-point
    /// math keys off, so that is the field that must be right.
    #[expect(
        clippy::expect_used,
        reason = "poisoned lock recovery: the RwLock is only poisoned by a panic while it is held, and this write path holds no panic guards"
    )]
    fn reseed_user_turns_for_rehydration(&self, messages: &[Message]) {
        let epoch = self.conv_epoch.load(std::sync::atomic::Ordering::Relaxed);
        let marks: Vec<UserTurnMark> = messages
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role == crate::client::Role::User)
            .filter(|(_, m)| !m.content.trim().is_empty())
            .map(|(idx, m)| UserTurnMark {
                turn_id: next_turn_id(),
                conv_index: idx,
                conv_epoch: epoch,
                text: m.content.clone(),
            })
            .collect();
        let mut turns = self
            .user_turns
            .write()
            .expect("user_turns RwLock poisoned — programmer error");
        *turns = marks;
    }

    #[expect(
        clippy::expect_used,
        reason = "poisoned lock: panic is the intended recovery"
    )]
    /// (plan 05) Record a rewind mark for a real user prompt, returning the
    /// turn id (also emitted as `AgentEvent::TurnStarted`). Called only from
    /// `build_turn_context`, so steer/nudge/continue messages never get one.
    pub fn record_user_turn(&self, text: String, conv_index: usize) -> u64 {
        let turn_id = next_turn_id();
        let epoch = self.conv_epoch.load(std::sync::atomic::Ordering::Relaxed);
        let mut turns = self
            .user_turns
            .write()
            .expect("user_turns RwLock poisoned — programmer error");
        turns.push(UserTurnMark {
            turn_id,
            conv_index,
            conv_epoch: epoch,
            text,
        });
        turn_id
    }

    #[expect(
        clippy::expect_used,
        reason = "poisoned lock: panic is the intended recovery"
    )]
    /// (plan 05) All recorded user-turn marks, oldest first.
    pub fn user_turns(&self) -> Vec<UserTurnMark> {
        self.user_turns
            .read()
            .expect("user_turns RwLock poisoned — programmer error")
            .clone()
    }

    /// (plan 05) Bump the conversation epoch — call before any non-append
    /// mutation of the stored conversation (compact, clear, micro_compact,
    /// ladder rewrite). Marks from earlier epochs relocate by text scan.
    pub fn bump_conv_epoch(&self) {
        self.conv_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// (plan 05) Current conversation epoch.
    pub fn conv_epoch(&self) -> u64 {
        self.conv_epoch.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// (plan 03) Live-set the reasoning effort. `None` disables sending the
    /// field. Called by the TUI (/effort picker, model picker, Shift+Tab)
    /// and by the rejection fallback.
    #[expect(
        clippy::expect_used,
        reason = "poisoned lock: panic is the intended recovery"
    )]
    pub fn set_reasoning_effort(&self, effort: Option<String>) {
        tracing::info!(?effort, "Agent reasoning effort set at runtime");
        *self
            .reasoning_effort
            .write()
            .expect("reasoning_effort RwLock poisoned — programmer error") = effort;
    }

    /// The configured posture for this agent (the gateway's per-chat
    /// `/ponytail` needs it to resolve the level in force).
    pub fn ponytail_settings(&self) -> &crate::config::PonytailSettings {
        &self.config.ponytail
    }

    /// (iter-2211) Set THIS agent's posture override — the gateway's
    /// per-chat `/ponytail` and the TUI's `/ponytail` land here instead of a
    /// process-global static, so one chat's posture cannot leak into
    /// another's.
    pub fn set_posture_override(&self, value: Option<crate::ponytail::PostureOverride>) {
        tracing::info!(?value, "Agent posture override set at runtime");
        if let Ok(mut cell) = self.posture_override.write() {
            *cell = value;
        }
    }

    /// The current posture override for this agent (`None` = config applies).
    pub fn posture_override(&self) -> Option<crate::ponytail::PostureOverride> {
        self.posture_override.read().ok().and_then(|cell| *cell)
    }

    #[expect(
        clippy::expect_used,
        reason = "poisoned lock: panic is the intended recovery"
    )]
    /// (plan 03) The current reasoning effort, if any.
    pub fn reasoning_effort(&self) -> Option<String> {
        self.reasoning_effort
            .read()
            .expect("reasoning_effort RwLock poisoned — programmer error")
            .clone()
    }

    /// (plan 03) Record that `model` rejected the reasoning field; the
    /// attach path skips it for the rest of the session.
    pub fn mark_effort_unsupported(&self, model: &str) {
        if let Ok(mut set) = self.unsupported_effort_models.lock() {
            set.insert(model.to_string());
        }
    }

    /// (plan 03) Whether `model` is known to reject the reasoning field.
    pub fn effort_unsupported_for(&self, model: &str) -> bool {
        self.unsupported_effort_models
            .lock()
            .is_ok_and(|set| set.contains(model))
    }

    /// (plan 05) The agent's DB handle — the TUI's branch browser reads
    /// parent/child sessions for the fork tree.
    pub fn database(&self) -> &crate::database::Database {
        &self.database
    }

    /// Get the current model name (effective model = override or config).
    pub fn model(&self) -> String {
        self.model_override
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|m| m.clone())
            .unwrap_or_else(|| self.config.model.clone())
    }

    #[expect(
        clippy::expect_used,
        reason = "poisoned lock: panic is the intended recovery"
    )]
    /// The session every persistence site in this agent writes to, or
    /// `None` when no host has assigned one.
    ///
    /// This is the single reader for the agent's session identity: the
    /// turn prologue, evolution-metadata hydration, tool context,
    /// compression persistence and the memory provider all resolve
    /// through it, so one turn can never write its trajectory to a
    /// different id than the one a host will reload.
    pub fn session_id(&self) -> Option<String> {
        self.session_id
            .read()
            .expect("session_id RwLock poisoned — programmer error")
            .clone()
    }

    /// Wave 2 (ORGANISM-ARCHITECTURE §2): the cast employee this agent
    /// executes as. The bylaws consult resolves through this FIRST — the
    /// seat a chat session runs under is its bound employee's id, not the
    /// `gw_<hash>` conversation id. `None` keeps today's behavior (consult
    /// on the session id, which is what cron runs already key on).
    #[expect(
        clippy::expect_used,
        reason = "poisoned lock: panic is the intended recovery"
    )]
    pub fn seat_id(&self) -> Option<String> {
        self.seat_id
            .read()
            .expect("seat_id RwLock poisoned — programmer error")
            .clone()
    }

    /// Assign the employee this agent executes as (the bylaws seat). Set by
    /// the gateway turn from the session's employee binding; mirrors
    /// [`Self::set_session_id`] through `Arc<OperantAgent>`.
    /// The turn's cron origin (RT-534): where a cron job this agent creates
    /// is delivered to. It rides the agent, not a process global.
    #[expect(
        clippy::expect_used,
        reason = "poisoned lock: panic is the intended recovery"
    )]
    pub fn cron_origin(&self) -> Option<crate::tools::cron_tool::CronOrigin> {
        self.cron_origin
            .read()
            .expect("cron_origin RwLock poisoned — programmer error")
            .clone()
    }

    /// Set the turn's cron origin. Called by the gateway at the start of
    /// every turn, so a job a chat creates is delivered back to that chat.
    pub fn set_cron_origin(&self, origin: Option<crate::tools::cron_tool::CronOrigin>) {
        if let Ok(mut guard) = self.cron_origin.write() {
            *guard = origin;
        }
    }

    /// Which transport this agent is serving ("tui", "telegram", ...), or
    /// `None` for a headless/one-shot run.
    #[expect(
        clippy::expect_used,
        reason = "poisoned lock: panic is the intended recovery"
    )]
    pub fn transport(&self) -> Option<String> {
        self.transport
            .read()
            .expect("transport RwLock poisoned — programmer error")
            .clone()
    }

    /// Set the transport. Called by the TUI run loop and by the gateway at the
    /// start of a turn, for the same reason `set_cron_origin` is: the value
    /// rides the AGENT so concurrent chats cannot overwrite each other's
    /// capability set.
    pub fn set_transport(&self, transport: Option<impl Into<String>>) {
        if let Ok(mut guard) = self.transport.write() {
            *guard = transport.map(Into::into);
        }
    }

    pub fn set_seat_id(&self, seat_id: impl Into<String>) {
        let new_id = seat_id.into();
        tracing::debug!(seat_id = %new_id, "Agent bylaws seat set at runtime");
        if let Ok(mut guard) = self.seat_id.write() {
            *guard = Some(new_id);
        }
    }

    /// Drop the seat so the next turn runs unbound. The agent is shared across
    /// chats, so a turn with no employee binding must not keep the seat the
    /// previous chat left behind (BUGS GW-3).
    pub fn clear_seat_id(&self) {
        tracing::debug!("Agent bylaws seat cleared");
        if let Ok(mut guard) = self.seat_id.write() {
            *guard = None;
        }
    }

    /// The bound employee's charter (org system prompt), if the gateway set
    /// one. Appended to the frozen prefix — see `Self::build_frozen_prefix`.
    #[expect(
        clippy::expect_used,
        reason = "poisoned lock: panic is the intended recovery"
    )]
    pub fn charter(&self) -> Option<String> {
        self.charter
            .read()
            .expect("charter RwLock poisoned — programmer error")
            .clone()
    }

    /// Set the employee charter the frozen prefix carries. Set with
    /// [`Self::set_seat_id`] so the pair — seat + charter — changes atomically
    /// enough for prompt-cache purposes (both flip only when the bound
    /// employee changes, which is rare per conversation).
    pub fn set_charter(&self, charter: Option<String>) {
        if let Ok(mut guard) = self.charter.write() {
            *guard = charter;
        }
    }

    /// The STANDING session goal, if one is set.
    ///
    /// The TUI's `/goal` sets it; `build_messages` carries it in the
    /// `<turn_context>` tail of every turn. `None` = no goal, and the tail is
    /// byte-identical to the no-goal request (prompt-cache stability).
    pub fn standing_goal(&self) -> Option<String> {
        self.standing_goal
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Set (or clear) the standing session goal.
    ///
    /// Takes `&self` so a host can call it through `Arc<OperantAgent>`
    /// between turns. `None` clears the goal — the next turn's tail is then
    /// byte-identical to a session that never had one.
    pub fn set_standing_goal(&self, goal: Option<String>) {
        let goal = goal.map(|g| g.trim().to_string()).filter(|g| !g.is_empty());
        if let Ok(mut guard) = self.standing_goal.write() {
            *guard = goal;
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "lock poisoning means a writer panicked mid-update; treated as a bug, not recovered"
    )]
    /// Assign the session this agent persists into.
    ///
    /// Takes `&self` (not `&mut self`) so it works through
    /// `Arc<OperantAgent>`, mirroring [`Self::set_model`]. A host that
    /// owns session identity — the gateway, which derives a stable
    /// `gw_<hash>` id per chat and reloads the last 20 rows of THAT id
    /// on restart — calls this with its own id so the agent's full tool
    /// trajectory lands in the same namespace the host reloads, instead
    /// of a fresh `sess_<uuid>` per turn.
    pub fn set_session_id(&self, session_id: impl Into<String>) {
        let new_id = session_id.into();
        tracing::debug!(session_id = %new_id, "Agent session id set at runtime");
        let previous = self
            .session_id
            .read()
            .expect("session_id RwLock poisoned — programmer error")
            .clone();
        // A retarget must not carry one session's turns into the next. The
        // hot conversation slot follows the session id: the outgoing session's
        // turns go back to the store (which keeps them durable and warm), and
        // the incoming session's turns are rehydrated in their place. Without
        // this swap, retargeting the agent leaks the previous conversation
        // into the new session — the D2 defect.
        if previous.as_deref() != Some(new_id.as_str()) {
            // Load the INCOMING session's transcript. This must key off
            // `new_id` explicitly, not `self.session_id()` — at this point the
            // id field still holds the outgoing value, so reading it here
            // would rehydrate the session we are leaving.
            let incoming = self.transcript_for(&new_id);
            // The marks must describe the session we are loading, not the one
            // we are leaving and not whatever turned last. Without this the
            // rewind selector navigates an empty (or a stranger's) list.
            // Read BEFORE the swap: `std::mem::replace` moves the transcript
            // into the hot slot.
            self.reseed_user_turns_for_rehydration(&incoming);
            let outgoing = std::mem::replace(
                &mut *self
                    .conversation
                    .try_write()
                    .expect("conversation RwLock poisoned — programmer error"),
                incoming,
            );
            if let Some(prev) = previous {
                self.sessions
                    .persist(&crate::session::SessionKey::new(prev), &outgoing);
            }
            // Reset the LLM compressor alongside the conversation swap. Its
            // summary state is per-session, so carrying it across a retarget
            // would let one session's summary bleed into the next session's
            // compression context. This used to live only in `clear_history`,
            // which meant a host that retargeted via `set_session_id` silently
            // kept the old summary — the cron path now uses exactly that, so the
            // reset has to follow the id change rather than the clear.
            self.reset_compressor_for_retarget();

            // `clear_history` keeps its own reset: it can fire on an UNCHANGED
            // session id, which this guard deliberately does not cover.
        }
        *self
            .session_id
            .write()
            .expect("session_id RwLock poisoned — programmer error") = Some(new_id);
        // (RT-511) A host assigned this id, so the session has a boot path
        // that can offer a resume back — the interrupted-session file
        // marker is written for those sessions.
        self.host_assigned_session
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether a HOST assigned this agent's session id.
    ///
    /// (RT-511) False for a session the turn prologue minted for itself:
    /// there is no boot path that could offer such a session back.
    pub fn host_assigned_session(&self) -> bool {
        self.host_assigned_session
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Mark (or unmark) this agent's session id as host-assigned.
    ///
    /// (RT-511) The turn prologue mints an id through
    /// [`Self::set_session_id`], which marks it host-assigned — so the
    /// prologue clears the mark again for its own mint. A one-shot run's
    /// session has no boot path that could offer a resume back, so it must
    /// not leave a resume offer behind.
    pub(crate) fn set_host_assigned_session(&self, host_assigned: bool) {
        self.host_assigned_session
            .store(host_assigned, std::sync::atomic::Ordering::SeqCst);
    }

    /// A non-blocking snapshot of the conversation the agent currently holds
    /// (iter-1503).
    ///
    /// `conversation` is a synchronous `RwLock<Vec<Message>>` and
    /// `set_session_id` swaps it wholesale on a retarget, so the frame-loop
    /// host that drives a session switch needs to read the slot right after the
    /// swap — from code that CANNOT await (`App::run`'s frame loop, a render
    /// path). `try_read` gives a clone of the current contents or an empty vec
    /// under contention, which is the honest degradation: a contended read
    /// means a turn is writing, and the outer async drain still owns that case
    /// (the switch is applied there instead, because the frame-loop drain
    /// refuses to run while streaming).
    pub fn conversation_snapshot(&self) -> Vec<Message> {
        self.conversation
            .try_read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Drop the LLM compressor's summary state on a session retarget.
    ///
    /// A non-blocking companion to `clear_history`'s reset, for the retarget
    /// path in `set_session_id`. That path is a **synchronous** `pub fn`
    /// (it takes `&self` so hosts can call it through `Arc<OperantAgent>`), so
    /// it cannot `await` the compressor mutex. Making it async is not an option:
    /// `set_session_id` is called from async contexts that already hold session
    /// locks, and an awaited mutex there risks blocking the scheduler.
    ///
    /// So this uses `try_lock`, the same shape `notify_memory_write` uses for
    /// the same reason (`events.rs:247`). On contention the reset is DROPPED,
    /// which is the safe direction: a stale summary degrades compression quality
    /// for one session, whereas waiting would stall every cron tick behind
    /// whatever compression is in flight.
    fn reset_compressor_for_retarget(&self) {
        let Some(compressor) = self.llm_compressor.as_ref() else {
            return;
        };
        match compressor.try_lock() {
            Ok(mut guard) => guard.reset(),
            Err(_) => {
                debug!("llm_compressor lock contended on session retarget — reset dropped");
            }
        }
    }

    /// Rehydrate `session_id`'s transcript from disk.
    ///
    /// Takes the id as an argument rather than reading it from the agent: the
    /// only caller is [`Self::set_session_id`]'s swap, and at that moment the
    /// agent's id field still names the session being left.
    fn transcript_for(&self, session_id: &str) -> Vec<Message> {
        let key = crate::session::SessionKey::new(session_id);
        self.sessions.acquire(&key);
        self.sessions.peek(&key)
    }

    /// What a session already holds, as plain lines (RT-544).
    ///
    /// A client that attaches to a live session is joining a conversation that
    /// is already under way: the session lives in the SLOT, which is the
    /// daemon's, so it outlives every client, and a client that attaches later
    /// reads it back here.
    pub fn transcript_lines(&self, session_id: &str) -> Vec<String> {
        self.transcript_for(session_id)
            .into_iter()
            .map(|message| {
                let role = match message.role {
                    crate::client::Role::System => "system",
                    crate::client::Role::User => "user",
                    crate::client::Role::Assistant => "assistant",
                    crate::client::Role::Tool => "tool",
                };
                format!("{role}: {}", message.content)
            })
            .collect()
    }

    /// The durable per-session store backing this agent's transcripts.
    pub fn session_store(&self) -> &std::sync::Arc<crate::session::SessionStore> {
        &self.sessions
    }

    /// Cache statistics for the session substrate.
    pub fn session_stats(&self) -> crate::session::SessionStoreStats {
        self.sessions.stats()
    }

    /// Get the effective model for API calls. Checks override first.
    pub(crate) fn effective_model(&self) -> String {
        self.model()
    }

    /// Build the frozen prefix (base system prompt + skills).
    ///
    /// This is the byte-stable portion of the system prompt that rarely
    /// changes across turns. Keeping it identical between the parent agent
    /// and the background review fork enables prompt cache hits on
    /// Anthropic/OpenRouter (cache reads cost ~10x less than fresh tokens).
    ///
    /// Extracted from `build_messages()` to share with `spawn_background_review`.
    pub(crate) fn build_frozen_prefix(&self) -> String {
        let mut frozen = self.config.system_prompt.clone().unwrap_or_else(|| {
            "You are Operant, a helpful AI assistant. You have access to tools that you can use to help users. \
                Use the provided tools when needed to accomplish tasks. \
                After receiving tool results, continue reasoning and either call more tools or provide your final response to the user."
                .to_string()
        });
        // Wave 2: the bound employee's charter — the role definition the
        // org layer gives the seat this agent runs as. Appended AFTER the
        // base prompt, BEFORE skills, and byte-stable across turns (it only
        // changes when the bound employee changes), so the frozen-prefix
        // cache discipline holds.
        if let Some(charter) = self.charter()
            && !charter.is_empty()
        {
            frozen.push_str("\n\n<employee_charter>\n");
            frozen.push_str(&charter);
            frozen.push_str("\n</employee_charter>");
        }
        // RT-175: the field is a lock (runtime swap via `set_skill_manager`),
        // so read through it. The lock guard is held across the skill
        // listing only — a rescan (the swap) contends briefly, never
        // deadlocks, because this build path holds no other locks.
        // Poisoning falls back to NO skills — a degraded turn, never a
        // dead one. SkillManager is not Clone (its map owns Skill values),
        // so the listing borrows through the guard rather than cloning.
        let skill_manager_guard = self
            .skill_manager
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(skill_manager) = skill_manager_guard.as_ref() {
            // Availability-filtered, NOT `list()` (row 7): the block advertises
            // these skills TO THE MODEL, and advertising a skill whose
            // prerequisites are missing makes the model pick something the tool
            // will refuse. `list_available()` is the advertising door.
            let skills = skill_manager.list_available();
            if !skills.is_empty() {
                // The advertised block rides EVERY request and can never be
                // evicted (it is part of the frozen prefix), so it needs a
                // ceiling of its own: 500 installed skills would otherwise
                // put the protected floor above a 32k window and kill every
                // turn. The skills that fit are advertised; the rest are
                // DROPPED and the drop is visible, because a skill the model
                // cannot see is a skill it will never pick.
                // `effective_context_window`, NOT `config.context_window`: the
                // config field is `AUTOMATIC` (0) until a window is resolved
                // from the provider, so reading the field directly would pin
                // every default install to the 32k-era flat constant and make
                // the share inert. The resolved cell is the value every other
                // budget in this agent already builds against.
                let budget = crate::context_management::advertised_skills_budget(
                    self.config.advertised_skills_token_budget,
                    self.effective_context_window(),
                );
                let mut used = 0usize;
                let mut advertised = 0usize;
                let mut dropped = 0usize;
                frozen.push_str("\n\n<available_skills>\n");
                for (name, description) in &skills {
                    let line = format!(
                        "  <skill name=\"{}\">{}</skill>\n",
                        escape_xml_text(name),
                        escape_xml_text(&crate::context_management::clip_skill_description(
                            description,
                        ))
                    );
                    let cost = crate::context_management::estimate_tokens(&line);
                    if used + cost > budget {
                        dropped += 1;
                        continue;
                    }
                    used += cost;
                    advertised += 1;
                    frozen.push_str(&line);
                }
                frozen.push_str("</available_skills>");
                if dropped > 0 {
                    // The model must be able to find what it cannot see.
                    frozen.push_str(&format!(
                        "\n({advertised} skill(s) advertised, {dropped} more installed but not \
                         advertised: the block has a {budget}-token ceiling. Use the skills tool \
                         to list them.)"
                    ));
                }
            }
            // hermes parity: skill-management principles ride the same
            // frozen prefix so the background-review fork inherits them
            // for free (byte-stable => prompt cache hits preserved).
            frozen.push_str(SKILLS_GUIDANCE);
        }
        // Capabilities block mirrors <available_skills> for CLI tools
        // that surface only behind the bridge. Readiness check against
        // the tool registry's CLI catalog, not the skill manager — keeping
        // the two surfaces strictly separated so cache bytes stay stable.
        let cap_manager_guard = self
            .capability_manager
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cap_manager) = cap_manager_guard.as_ref() {
            let caps = cap_manager.list_cli_capabilities();
            if !caps.is_empty() {
                frozen.push_str("\n\n<available_capabilities>\n");
                for (name, description) in &caps {
                    frozen.push_str(&format!(
                        "  <capability name=\"{}\">{}</capability>\n",
                        escape_xml_text(name),
                        escape_xml_text(description)
                    ));
                }
                frozen.push_str("</available_capabilities>");
            }
        }
        // Ponytail phase 4: the always-on posture block. Sits AFTER the
        // skills guidance, gated on [agent.ponytail] enabled+always_on
        // (or the /ponytail runtime override) and NEVER on Holon runs —
        // the org brief is the only posture for a bound body. Changing
        // the level or the install changes these prefix bytes: cache
        // invalidation is the documented consequence (same class as any
        // config change).
        if let Some(block) =
            crate::ponytail::frozen_prefix_block(&self.config.ponytail, self.posture_override())
        {
            frozen.push_str(&block);
        }
        // C1 — kernel-evolved prompt sections. Appended to the frozen
        // prefix (not to the per-turn system message) so provider
        // installs change the same bytes the review fork inherits, and a
        // provider swap invalidates the cache exactly like a skill list
        // change does.
        if let Some(slot) = &self.harness_prompt_slot {
            let sections = slot.render();
            if !sections.trim().is_empty() {
                frozen.push_str("\n\n");
                frozen.push_str(&sections);
            }
        }
        frozen
    }
}
