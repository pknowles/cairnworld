use anyhow::{Context, Result, bail, ensure};

use crate::{
    context,
    inspection::DevEvent,
    llm::{Backend, Content, ContextCapacityExceeded, Role},
    settings::Limits,
    store::{PendingCompaction, PositionRange, PromptPart, Store},
};

/// Resolve one persisted compaction obligation. The normal path performs one
/// ordinary deferred summary without tokenizing: the just-finished inference
/// already reported its exact next-context size, and a second tokenization
/// would be pure overhead. A rejected summary keeps one more raw message and
/// retries the real request, never a predicted token count.
pub async fn run<B: Backend>(
    store: &Store,
    backend: &B,
    job: &PendingCompaction,
    limits: Limits,
    events: tokio::sync::broadcast::Sender<DevEvent>,
) -> Result<()> {
    ensure!(
        limits.keep_raw_messages > 0,
        "limits.keep_raw_messages must be greater than zero"
    );

    // Deferred compaction is its own agent turn, separate from the chat turn
    // whose reply queued it - design.md: "deferred compaction has its
    // triggering inference as cause" and "Pending compaction is shown as
    // caused deferred work rather than extending the foreground reply's
    // wall time". `job.chat_turn_id` is carried for display/linkage only;
    // this agent turn's own start/finish never touches that chat turn's row.
    let agent_turn_id = store
        .start_agent_turn(job.chat_turn_id, job.chat, None, job.cause_inference_id)
        .await
        .context("starting deferred compaction agent turn")?;
    let result = Compaction {
        store,
        backend,
        job,
        limits,
        agent_turn_id,
        events,
    }
    .run()
    .await;
    // A failure to finish the agent turn itself is a secondary bookkeeping
    // problem, logged rather than allowed to replace `result`'s own error as
    // the reason this compaction job failed.
    if let Err(finish_error) = store
        .finish_agent_turn(
            agent_turn_id,
            if result.is_ok() { "settled" } else { "error" },
        )
        .await
    {
        tracing::error!(
            agent_turn_id,
            error = %format!("{finish_error:#}"),
            "failed to finish deferred compaction agent turn"
        );
    }
    result
}

/// One compaction job being run, with what every attempt at summarizing shares.
struct Compaction<'a, B> {
    store: &'a Store,
    backend: &'a B,
    job: &'a PendingCompaction,
    limits: Limits,
    agent_turn_id: i64,
    events: tokio::sync::broadcast::Sender<DevEvent>,
}

/// How many of the newest messages stay raw while the older ones are
/// summarized, and the recovery state that changes it.
struct RawToKeep {
    keep: usize,
    /// The job exists because a request overflowed the context.
    capacity_job: bool,
    /// The summary recovers from an overflow: the job's, or the summary
    /// request's own.
    recovering_capacity: bool,
    /// A summary request has been too big, after which only a smaller range
    /// may be compacted, never a larger one.
    summary_overflowed: bool,
}

/// What a summary is made from: the prompt parts to show the agent and the
/// positions already covered and to be covered.
struct SummaryInput {
    prompt_parts: Vec<PromptPart>,
    covered: i64,
    split: i64,
}

enum Summarized {
    Done,
    /// The summary request did not fit the context.
    ContextOverflowed,
}

impl<B: Backend> Compaction<'_, B> {
    async fn run(&self) -> Result<()> {
        let mut raw = self.initial_raw().await?;
        loop {
            let input = summary_input(
                self.store,
                self.job.chat.chat_id(),
                raw.keep,
                self.job.cause_inference_id,
            )
            .await?;
            if input.nothing_to_summarize() {
                if raw.halve_to_fit(self.job, self.limits.keep_raw_messages) {
                    continue;
                }
                if raw.recovering_capacity {
                    bail!(
                        "compaction cannot reduce this context: retaining {} newest messages leaves no older history to summarize",
                        raw.keep
                    );
                }
                return self.store.abandon_pending_compaction(self.job).await;
            }
            match self.summarize(&input, &raw).await? {
                Summarized::Done => return Ok(()),
                Summarized::ContextOverflowed => raw.summary_overflowed(),
            }
        }
    }

    async fn initial_raw(&self) -> Result<RawToKeep> {
        let (job, store) = (self.job, self.store);
        let mut raw = RawToKeep {
            keep: self.limits.keep_raw_messages,
            capacity_job: job.capacity_recovery,
            recovering_capacity: job.capacity_recovery,
            summary_overflowed: false,
        };
        if !raw.capacity_job {
            return Ok(raw);
        }
        // The raw messages are what overflowed, so no more than they can be kept.
        let uncovered = usize::try_from(store.uncovered_message_count(job.chat.chat_id()).await?)
            .context("raw message count exceeds usize")?;
        raw.keep = raw.keep.min(uncovered);
        // A request that still did not fit after an earlier recovery means the
        // messages that one kept were too big: keep half as many (the
        // declared halving on failure).
        if let Some(previous) = store.latest_summary_for_chat(job.chat.chat_id()).await?
            && previous.reason == "capacity_recovery"
        {
            let halved = usize::try_from(previous.retained_messages / 2)
                .context("retained message count exceeds usize")?;
            if halved < raw.keep {
                tracing::warn!(
                    agent_id = job.chat.agent_id(),
                    chat_id = job.chat.chat_id(),
                    requested_tokens = job.next_input_tokens,
                    was = raw.keep,
                    now = halved,
                    "the request still overflowed after compaction; keeping fewer raw messages"
                );
                raw.keep = halved;
            }
        }
        Ok(raw)
    }

    async fn summarize(&self, input: &SummaryInput, raw: &RawToKeep) -> Result<Summarized> {
        let covered_ranges = [PositionRange {
            chat_id: self.job.chat.chat_id(),
            first_position: input.covered + 1,
            last_position: input.split,
        }];
        let completion = context::complete_summary_prompt_parts(
            self.store,
            self.backend,
            context::StoredRequest {
                events: self.events.clone(),
                agent_id: self.job.chat.agent_id(),
                // Ties the summary's inference to the event that queued this job.
                chat_turn_id: self.job.chat_turn_id,
                agent_turn_id: self.agent_turn_id,
                prompt_parts: &input.prompt_parts,
                sampling: self.job.sampling.clone(),
                model: &self.job.model,
            },
            self.job,
            Some(&covered_ranges),
            (
                raw.reason(),
                i64::try_from(raw.keep).context("retained message count exceeds SQLite range")?,
            ),
            |_| {},
        )
        .await;
        match completion {
            Ok(completion) => {
                let Content::Text(_) = completion.response.content else {
                    bail!("compaction inference returned tool calls instead of summary text");
                };
                Ok(Summarized::Done)
            }
            Err(error) if error.downcast_ref::<ContextCapacityExceeded>().is_some() => {
                Ok(Summarized::ContextOverflowed)
            }
            Err(error) => Err(error).context("running recorded compaction inference"),
        }
    }
}

impl RawToKeep {
    fn reason(&self) -> &'static str {
        if self.recovering_capacity {
            "capacity_recovery"
        } else {
            "threshold"
        }
    }

    /// Keeping this many raw messages left nothing older to summarize. When
    /// the job exists because the raw messages overflowed the context, keep
    /// half as many, down to none, and try again: the message count is a
    /// configured preference; the fixed context is not. False when that does
    /// not apply.
    fn halve_to_fit(&mut self, job: &PendingCompaction, configured: usize) -> bool {
        if !self.capacity_job || self.summary_overflowed || self.keep == 0 {
            return false;
        }
        let halved = self.keep / 2;
        tracing::warn!(
            agent_id = job.chat.agent_id(),
            chat_id = job.chat.chat_id(),
            requested_tokens = job.next_input_tokens,
            configured,
            was = self.keep,
            now = halved,
            "the raw messages alone overflowed the context; keeping fewer"
        );
        self.keep = halved;
        true
    }

    /// The summary request itself did not fit: recover from the overflow, and
    /// keep one more raw message so the range to summarize is smaller.
    fn summary_overflowed(&mut self) {
        self.recovering_capacity = true;
        self.summary_overflowed = true;
        self.keep += 1;
    }
}

impl SummaryInput {
    fn nothing_to_summarize(&self) -> bool {
        self.split <= self.covered
    }
}

async fn summary_input(
    store: &Store,
    chat_id: i64,
    keep_raw_messages: usize,
    cause_inference_id: Option<i64>,
) -> Result<SummaryInput> {
    let previous = store.latest_summary_for_chat(chat_id).await?;
    let covered = previous.as_ref().map_or(-1, |summary| {
        summary
            .covered_ranges
            .last()
            .map_or(-1, |range| range.last_position)
    });
    // A summary is of history, and the input of the inference being made is not history yet: the
    // instruction the agent has been given, or the tool results it is about to read, are never
    // shown to the summary and never covered by it, however few raw messages are kept. If the
    // system text, the summary and that input alone do not fit, there is nothing to summarise
    // and the turn fails: the instruction is not something to drop to make room.
    let split = store
        .raw_split_for_chat(chat_id, keep_raw_messages)
        .await?
        .min(store.history_end_for_chat(chat_id).await?);
    let prompt = store
        .store_prompt_text(&crate::prompts::current()?.compaction.summary_request)
        .await
        .context("storing compaction prompt")?;
    // The agent writes its own summary with the system text and context it was last given
    // (user_declarations.md, "Chat compaction"), so it sees what is typically expected of it
    // and the current state it will be shown again. They come from the inference that made
    // the job due; a merge-time job has none. Its tools stay out: the summary has to be
    // text, and the Questioner given its tools called one instead
    // (the_real_model_creates_and_reviews_core_objects_from_a_summary).
    let mut prompt_parts: Vec<PromptPart> = match cause_inference_id {
        Some(cause) => store.standing_prompt_parts(cause).await?,
        None => Vec::new(),
    };
    if let Some(summary) = previous {
        prompt_parts.push(PromptPart::Summary {
            summary: summary.id,
        });
    }
    if split > covered {
        prompt_parts.push(PromptPart::Messages {
            messages: PositionRange {
                chat_id,
                first_position: covered + 1,
                last_position: split,
            },
        });
    }
    // The task comes last, as a user turn: the history above is the material
    // to summarize, and instruct models expect the request at the end.
    prompt_parts.push(PromptPart::Text {
        text: prompt,
        role: Role::User,
    });
    Ok(SummaryInput {
        prompt_parts,
        covered,
        split,
    })
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex};

    use super::*;
    use crate::{
        llm::{ContextCapacityExceeded, Message, MessageContent, Response, Sampling, Usage},
        store::{CompactionPolicy, Summary},
    };

    struct ScriptedBackend {
        responses: Mutex<VecDeque<Response>>,
        requests: Mutex<Vec<crate::llm::Request>>,
    }

    impl Backend for ScriptedBackend {
        async fn complete(
            &self,
            request: crate::llm::Request,
            _on_token: impl FnMut(&str) + Send,
        ) -> Result<Response> {
            self.requests.lock().unwrap().push(request);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .context("unexpected compaction inference")
        }
    }

    struct CapacityRecoveryBackend {
        responses: Mutex<VecDeque<Result<Response>>>,
        requests: Mutex<Vec<crate::llm::Request>>,
    }

    impl Backend for CapacityRecoveryBackend {
        async fn complete(
            &self,
            request: crate::llm::Request,
            _on_token: impl FnMut(&str) + Send,
        ) -> Result<Response> {
            self.requests.lock().unwrap().push(request);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .context("unexpected capacity fallback inference")?
        }
    }

    fn database() -> crate::store::TestDatabase {
        crate::store::TestDatabase::new("compaction-test")
    }

    fn response(summary: &str) -> Response {
        response_with_usage(summary, 1, 1)
    }

    fn response_with_usage(text: &str, input_tokens: usize, output_tokens: usize) -> Response {
        Response {
            content: Content::Text(text.to_string()),
            reasoning: String::new(),
            usage: Usage {
                input_tokens,
                output_tokens,
            },
        }
    }

    async fn complete_turn<B: Backend>(
        store: &Store,
        backend: &B,
        agent_id: i64,
        limits: Limits,
        static_messages: &[Message],
    ) {
        complete_turn_with(store, backend, agent_id, limits, static_messages, &[], &[]).await;
    }

    async fn complete_turn_with<B: Backend>(
        store: &Store,
        backend: &B,
        agent_id: i64,
        limits: Limits,
        static_messages: &[Message],
        dynamic_context: &[&str],
        tools: &[crate::llm::ToolDefinition],
    ) {
        let chat = store.agent_chat(agent_id).await.unwrap();
        let prompt_parts =
            context::prompt_parts(store, chat, static_messages, dynamic_context, tools, None)
                .await
                .unwrap();
        let agent_turn_id = store
            .start_agent_turn(None, chat, None, None)
            .await
            .unwrap();
        context::complete_prompt_parts(
            store,
            backend,
            context::StoredRequest {
                agent_id,
                events: tokio::sync::broadcast::channel(256).0,
                chat_turn_id: None,
                agent_turn_id,
                prompt_parts: &prompt_parts,
                sampling: Sampling {
                    temperature: 0.0,
                    ..Default::default()
                },
                model: "scripted",
            },
            CompactionPolicy {
                chat_turn_id: None,
                compact_before_next_input_tokens: limits.compact_before_next_input_tokens,
                sampling: &Sampling {
                    temperature: 0.0,
                    ..Default::default()
                },
                model: "scripted",
                ending_tools: &[],
            },
            |_| {},
        )
        .await
        .unwrap();
    }

    async fn complete_and_compact<B: Backend>(
        store: &Store,
        backend: &B,
        agent_id: i64,
        limits: Limits,
    ) -> Result<()> {
        complete_turn(store, backend, agent_id, limits, &[]).await;
        let job = store
            .pending_compaction_for_chat(store.agent_chat(agent_id).await?.chat_id())
            .await?
            .context("completed turn did not queue compaction")?;
        run(
            store,
            backend,
            &job,
            limits,
            tokio::sync::broadcast::channel(256).0,
        )
        .await
    }

    async fn agent_with_history(store: &Store) -> i64 {
        let world = store.create_world("test").await.unwrap();
        let agent = store.create_agent(world).await.unwrap();
        for text in ["first lasting fact", "middle decision", "newest question"] {
            store
                .append_message(agent, &Message::text(Role::User, text))
                .await
                .unwrap();
        }
        agent
    }

    async fn agent_with(store: &Store, messages: &[(Role, &str)]) -> i64 {
        let world = store.create_world("test").await.unwrap();
        let agent = store.create_agent(world).await.unwrap();
        for (role, text) in messages {
            store
                .append_message(agent, &Message::text(role.clone(), *text))
                .await
                .unwrap();
        }
        agent
    }

    /// Two answered exchanges (positions 0 to 3) and the instruction the agent has still to
    /// answer (position 4), which is not history.
    async fn agent_with_a_pending_instruction(store: &Store) -> i64 {
        agent_with(
            store,
            &[
                (Role::User, "first"),
                (Role::Assistant, "second"),
                (Role::User, "third"),
                (Role::Assistant, "fourth"),
                (Role::User, "the pending instruction"),
            ],
        )
        .await
    }

    fn limits(keep_raw_messages: usize) -> Limits {
        Limits {
            max_concurrent_inferences: 4,
            max_inferences_per_chat: 8,
            max_inferences_total: 64,
            max_context_tokens: 110,
            max_output_tokens: 10,
            compact_before_next_input_tokens: 100,
            keep_raw_messages,
            merge_chat_messages: 64,
            presence_departure_seconds: 60,
        }
    }

    #[tokio::test]
    async fn the_agent_writes_its_summary_with_the_system_text_and_state_but_not_the_tools_of_the_turn_that_made_it_due()
     {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let agent = agent_with_history(&store).await;
        let backend = ScriptedBackend {
            responses: Mutex::new(VecDeque::from([
                response_with_usage("reply", 50, 50),
                response("the summary"),
            ])),
            requests: Mutex::new(Vec::new()),
        };
        let limits = limits(1);
        let role = Message::text(Role::System, "You are the standing role.");
        let tool = crate::llm::ToolDefinition {
            name: "a_tool".into(),
            description: "Does something.".into(),
            schema: serde_json::json!({"type": "object", "properties": {}}),
        };
        complete_turn_with(
            &store,
            &backend,
            agent,
            limits,
            std::slice::from_ref(&role),
            &["The state now."],
            &[tool],
        )
        .await;
        let job = store
            .pending_compaction_for_chat(store.agent_chat(agent).await.unwrap().chat_id())
            .await
            .unwrap()
            .unwrap();
        run(
            &store,
            &backend,
            &job,
            limits,
            tokio::sync::broadcast::channel(256).0,
        )
        .await
        .unwrap();

        let requests = backend.requests.lock().unwrap();
        let summary_request = requests.last().unwrap();
        assert_eq!(
            summary_request.messages.first(),
            Some(&Message::text(
                Role::System,
                "You are the standing role.\n\nThe state now."
            ))
        );
        assert!(summary_request.tools.is_empty());
        assert_eq!(
            summary_request
                .messages
                .last()
                .map(|message| &message.content),
            Some(&MessageContent::Text(
                crate::prompts::current()
                    .unwrap()
                    .compaction
                    .summary_request
                    .clone()
            ))
        );
    }

    #[tokio::test]
    async fn capacity_recovery_uses_a_smaller_real_summary_request() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let agent = agent_with_a_pending_instruction(&store).await;
        let backend = CapacityRecoveryBackend {
            responses: Mutex::new(VecDeque::from([
                Ok(response_with_usage("reply", 50, 50)),
                Err(ContextCapacityExceeded::FixedKv {
                    requested_tokens: 101,
                    max_context_tokens: 110,
                }
                .into()),
                Ok(response("first fact")),
            ])),
            requests: Mutex::new(Vec::new()),
        };
        let limits = limits(2);
        complete_and_compact(&store, &backend, agent, limits)
            .await
            .unwrap();

        assert_eq!(backend.requests.lock().unwrap().len(), 3);
        assert_eq!(
            store
                .latest_summary(agent)
                .await
                .unwrap()
                .unwrap()
                .covered_ranges
                .last()
                .unwrap()
                .last_position,
            2
        );
        assert!(store.pending_compaction(agent).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn capacity_recovery_fails_when_no_history_is_eligible() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let agent = agent_with_history(&store).await;
        let backend = CapacityRecoveryBackend {
            responses: Mutex::new(VecDeque::from([
                Ok(response_with_usage("reply", 50, 50)),
                Err(ContextCapacityExceeded::FixedKv {
                    requested_tokens: 101,
                    max_context_tokens: 100,
                }
                .into()),
            ])),
            requests: Mutex::new(Vec::new()),
        };
        let limits = limits(3);
        complete_turn(&store, &backend, agent, limits, &[]).await;
        let job = store.pending_compaction(agent).await.unwrap().unwrap();
        let error = run(
            &store,
            &backend,
            &job,
            limits,
            tokio::sync::broadcast::channel(256).0,
        )
        .await
        .expect_err("capacity recovery must not retry unchanged history");

        assert!(
            error
                .to_string()
                .contains("leaves no older history to summarize")
        );
        assert_eq!(backend.requests.lock().unwrap().len(), 2);
        assert!(store.latest_summary(agent).await.unwrap().is_none());
        assert!(store.pending_compaction(agent).await.unwrap().is_some());
    }

    /// A job queued by a fixed-KV rejection of the agent's own request.
    async fn rejected_request_job(store: &Store, agent: i64, limits: Limits) -> PendingCompaction {
        let sampling = Sampling {
            temperature: 0.0,
            ..Default::default()
        };
        store
            .enqueue_capacity_compaction(
                store.agent_chat(agent).await.unwrap(),
                101,
                None,
                CompactionPolicy {
                    chat_turn_id: None,
                    compact_before_next_input_tokens: limits.compact_before_next_input_tokens,
                    sampling: &sampling,
                    model: "scripted",
                    ending_tools: &[],
                },
            )
            .await
            .unwrap();
        store.pending_compaction(agent).await.unwrap().unwrap()
    }

    async fn run_capacity_job(store: &Store, agent: i64, limits: Limits) -> Summary {
        let job = rejected_request_job(store, agent, limits).await;
        let backend = ScriptedBackend {
            responses: Mutex::new(VecDeque::from([response("lasting fact")])),
            requests: Mutex::new(Vec::new()),
        };
        // A recovery that stops making progress loops forever; fail instead.
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run(
                store,
                &backend,
                &job,
                limits,
                tokio::sync::broadcast::channel(256).0,
            ),
        )
        .await
        .expect("the capacity recovery did not finish: it stopped making progress")
        .unwrap();
        store.latest_summary(agent).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn a_request_that_still_overflows_after_recovery_keeps_half_as_many_raw_messages() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let agent = agent_with_a_pending_instruction(&store).await;
        let limits = limits(32);

        // Five raw messages overflowed: keep two, summarise the older three.
        let summary = run_capacity_job(&store, agent, limits).await;
        assert_eq!(summary.covered_ranges.last().unwrap().last_position, 2);
        assert_eq!(summary.retained_messages, 2);

        // Still too big: keep one of the two. That one is the pending instruction, and the
        // answered exchange before it is all there is to summarise.
        let summary = run_capacity_job(&store, agent, limits).await;
        assert_eq!(summary.covered_ranges.last().unwrap().last_position, 3);
        assert_eq!(summary.retained_messages, 1);
    }

    #[tokio::test]
    async fn the_instruction_being_answered_is_never_summarised_and_without_history_it_is_an_error()
    {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let agent = agent_with_a_pending_instruction(&store).await;
        let limits = limits(1);
        // The history is summarised and the instruction stays raw.
        run_capacity_job(&store, agent, limits).await;
        // Still too big: nothing but the instruction is left, and it is not history.
        let job = rejected_request_job(&store, agent, limits).await;
        let backend = ScriptedBackend {
            responses: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
        };
        let error = run(
            &store,
            &backend,
            &job,
            limits,
            tokio::sync::broadcast::channel(256).0,
        )
        .await
        .expect_err("nothing is left to summarise");
        assert!(
            error.to_string().contains("no older history to summarize"),
            "{error:#}"
        );
        assert!(
            backend.requests.lock().unwrap().is_empty(),
            "no summary was asked for"
        );
    }

    #[tokio::test]
    async fn history_ends_before_the_input_being_answered() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        for (messages, history_end) in [
            // Only an instruction: nothing is history.
            (vec![(Role::User, "ask")], -1),
            // An instruction after an answer.
            (
                vec![
                    (Role::User, "ask"),
                    (Role::Assistant, "answer"),
                    (Role::User, "ask again"),
                ],
                1,
            ),
            // Nothing is pending after an answer.
            (vec![(Role::User, "ask"), (Role::Assistant, "answer")], 1),
            // A tool call and its results the model is about to read are its input.
            (
                vec![
                    (Role::User, "ask"),
                    (Role::Assistant, "call"),
                    (Role::Tool, "result"),
                    (Role::Tool, "another result"),
                ],
                0,
            ),
            // A turn that ended in a tool call is history: a new instruction came after it.
            (
                vec![
                    (Role::User, "ask"),
                    (Role::Assistant, "call"),
                    (Role::Tool, "result"),
                    (Role::User, "ask again"),
                    (Role::User, "and again"),
                ],
                2,
            ),
        ] {
            let agent = agent_with(&store, &messages).await;
            let chat = store.agent_chat(agent).await.unwrap().chat_id();
            assert_eq!(
                store.history_end_for_chat(chat).await.unwrap(),
                history_end,
                "{messages:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_turn_that_ended_in_a_tool_call_is_summarised_with_the_instruction_after_it_left_raw()
    {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let agent = agent_with(
            &store,
            &[
                (Role::User, "narrate the scene"),
                (Role::Assistant, "narrate_group call"),
                (Role::Tool, "Narration recorded."),
                (Role::User, "the pending instruction"),
            ],
        )
        .await;
        let summary = run_capacity_job(&store, agent, limits(1)).await;
        assert_eq!(summary.covered_ranges.last().unwrap().last_position, 2);
        assert_eq!(summary.retained_messages, 1);
    }

    #[tokio::test]
    async fn the_summary_request_never_shows_the_instruction_being_answered() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let agent = agent_with_a_pending_instruction(&store).await;
        let limits = limits(32);
        let job = rejected_request_job(&store, agent, limits).await;
        let backend = ScriptedBackend {
            responses: Mutex::new(VecDeque::from([response("lasting fact")])),
            requests: Mutex::new(Vec::new()),
        };
        run(
            &store,
            &backend,
            &job,
            limits,
            tokio::sync::broadcast::channel(256).0,
        )
        .await
        .unwrap();
        let shown = format!("{:?}", backend.requests.lock().unwrap());
        assert!(
            shown.contains("third"),
            "the history is summarised: {shown}"
        );
        assert!(
            !shown.contains("the pending instruction"),
            "the instruction being answered is not history: {shown}"
        );
    }

    #[tokio::test]
    async fn compaction_uses_only_the_range_it_covers_and_changes_live_context() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let agent = agent_with_history(&store).await;
        let backend = ScriptedBackend {
            responses: Mutex::new(VecDeque::from([
                response_with_usage("reply", 50, 50),
                response("lasting fact and decision"),
            ])),
            requests: Mutex::new(Vec::new()),
        };
        let limits = limits(2);
        complete_and_compact(&store, &backend, agent, limits)
            .await
            .unwrap();

        {
            let requests = backend.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            let compacted = &requests[1];
            assert!(compacted.messages.iter().all(|message| {
                !matches!(&message.content, MessageContent::Text(text) if text == "newest question")
            }));
        }

        let summary = store.latest_summary(agent).await.unwrap().unwrap();
        assert_eq!(summary.covered_ranges.last().unwrap().last_position, 1);
        let live = store
            .live_prompt_parts(store.agent_chat(agent).await.unwrap())
            .await
            .unwrap();
        let request = store
            .request_for_prompt_parts(
                agent,
                &live,
                Sampling {
                    temperature: 0.0,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // The summary replaces the history it covers, as the leading user turn;
        // the retained recent messages follow unchanged.
        assert!(
            matches!(&request.messages[0].content, MessageContent::Text(text)
                if text.contains("lasting fact and decision"))
        );
        assert_eq!(request.messages[0].role, Role::User);
        assert!(
            matches!(&request.messages[1].content, MessageContent::Text(text) if text == "newest question")
        );
        assert!(
            matches!(&request.messages[2].content, MessageContent::Text(text) if text == "reply")
        );
        assert_eq!(
            store
                .reconstruct_inference(summary.inference_id)
                .await
                .unwrap()
                .prompt_parts
                .len(),
            2
        );
        let summary = store.latest_summary(agent).await.unwrap().unwrap();
        assert_eq!(summary.reason, "threshold");
        assert_eq!(summary.retained_messages, 2);
        assert!(store.pending_compaction(agent).await.unwrap().is_none());
        let notice_table: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'chat_notice'",
        )
        .fetch_one(&store.pool())
        .await
        .unwrap();
        assert_eq!(
            notice_table, 0,
            "compaction metadata must live on its one summary record, not in a second notice table"
        );
        let notices: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM history_entry WHERE kind = 'notice'")
                .fetch_one(&store.pool())
                .await
                .unwrap();
        assert_eq!(
            notices, 0,
            "one compaction must not create a second history entry"
        );
    }

    #[tokio::test]
    async fn compaction_does_not_run_before_the_token_threshold() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let agent = agent_with_history(&store).await;
        let backend = ScriptedBackend {
            responses: Mutex::new(VecDeque::from([response_with_usage("reply", 49, 50)])),
            requests: Mutex::new(Vec::new()),
        };
        complete_turn(&store, &backend, agent, limits(2), &[]).await;
        assert_eq!(backend.requests.lock().unwrap().len(), 1);
        assert!(store.latest_summary(agent).await.unwrap().is_none());
        assert!(store.pending_compaction(agent).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn compaction_with_only_the_tail_retires_without_a_history_event() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let agent = agent_with_history(&store).await;
        let backend = ScriptedBackend {
            responses: Mutex::new(VecDeque::from([response_with_usage("reply", 50, 50)])),
            requests: Mutex::new(Vec::new()),
        };
        complete_and_compact(&store, &backend, agent, limits(4))
            .await
            .unwrap();
        assert_eq!(backend.requests.lock().unwrap().len(), 1);
        assert!(store.latest_summary(agent).await.unwrap().is_none());
        assert!(store.pending_compaction(agent).await.unwrap().is_none());
    }

    /// design.md's Inference records: reconstruction must reproduce the
    /// *verbatim* input and output for every inference, including
    /// compaction, from the shared record - across a restart, and across
    /// repeated compaction (a summary of a summary). This appends more
    /// history, compacts twice, reopens the database file (not a fresh
    /// TestDatabase), and compares reconstruction against the exact request/
    /// response captured while the original process ran.
    #[tokio::test]
    async fn reopened_database_reconstructs_twice_compacted_inferences_byte_identical() {
        let db = database();
        let store = Store::open(db.path()).await.unwrap();
        let agent = agent_with_history(&store).await; // "first/middle/newest question", 3 messages
        let limits = Limits {
            max_concurrent_inferences: 4,
            max_inferences_per_chat: 8,
            max_inferences_total: 64,
            max_context_tokens: 110,
            max_output_tokens: 10,
            compact_before_next_input_tokens: 100,
            keep_raw_messages: 1,
            merge_chat_messages: 64,
            presence_departure_seconds: 60,
        };

        // First compaction: summarize the two oldest of the three messages.
        let first_backend = ScriptedBackend {
            responses: Mutex::new(VecDeque::from([
                response_with_usage("reply", 50, 50),
                response("first summary"),
            ])),
            requests: Mutex::new(Vec::new()),
        };
        complete_and_compact(&store, &first_backend, agent, limits)
            .await
            .unwrap();
        let first_summary = store.latest_summary(agent).await.unwrap().unwrap();
        let first_captured_request = first_backend.requests.lock().unwrap()[1].clone();

        // More history accrues, then a second compaction folds the first
        // summary plus the new messages into a second one.
        for text in ["fourth question", "fifth question"] {
            store
                .append_message(agent, &Message::text(Role::User, text))
                .await
                .unwrap();
        }
        let second_backend = ScriptedBackend {
            responses: Mutex::new(VecDeque::from([
                response_with_usage("reply", 50, 50),
                response("second summary"),
            ])),
            requests: Mutex::new(Vec::new()),
        };
        complete_and_compact(&store, &second_backend, agent, limits)
            .await
            .unwrap();
        let second_summary = store.latest_summary(agent).await.unwrap().unwrap();
        assert_ne!(
            second_summary.id, first_summary.id,
            "the second compaction produces a new summary"
        );
        let second_captured_request = second_backend.requests.lock().unwrap()[1].clone();

        // Reopen the same database file, as a restarted process would.
        let reopened = Store::open(db.path()).await.unwrap();
        let first_reconstructed = reopened
            .reconstruct_inference(first_summary.inference_id)
            .await
            .unwrap();
        assert_eq!(first_reconstructed.request, first_captured_request);
        assert_eq!(
            first_reconstructed.outcome,
            crate::store::RecordedOutcome::Response(response("first summary"))
        );
        let second_reconstructed = reopened
            .reconstruct_inference(second_summary.inference_id)
            .await
            .unwrap();
        assert_eq!(second_reconstructed.request, second_captured_request);
        assert_eq!(
            second_reconstructed.outcome,
            crate::store::RecordedOutcome::Response(response("second summary"))
        );
        // The second prompt parts' summary part refers to the first summary,
        // proving a summary-of-a-summary chain reconstructs too.
        assert!(
            second_reconstructed
                .prompt_parts
                .iter()
                .any(|prompt_part| matches!(prompt_part, PromptPart::Summary { summary } if *summary == first_summary.id))
        );
    }
}
