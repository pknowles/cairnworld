use std::time::Instant;

use anyhow::{Context, Result, ensure};
use tokio::sync::broadcast;

use crate::{
    inspection::DevEvent,
    llm::{
        Backend, ContextCapacityExceeded, Message, MessageContent, Response, Sampling,
        ToolDefinition,
    },
    store::{AgentChat, CompactionPolicy, InferenceInput, InferenceOutcome, PromptPart, Store},
};

/// Everything required to record one agent inference from its visible context.
pub struct RecordedCompletion<'a> {
    pub events: broadcast::Sender<DevEvent>,
    /// The already-validated chat this completion reads and appends to.
    pub chat: AgentChat,
    pub chat_turn_id: Option<i64>,
    pub agent_turn_id: i64,
    pub static_messages: &'a [Message],
    pub dynamic_context: &'a [&'a str],
    pub tools: &'a [ToolDefinition],
    /// The names among `tools` whose completed call ends the agent's turn.
    pub ending_tools: &'a [String],
    pub sampling: Sampling,
    pub model: &'a str,
    pub compact_before_next_input_tokens: usize,
    /// The character this completion answers, when it may only be told what that character
    /// perceived (a merged GM history is cut to the interaction groups they were in).
    pub perceiver: Option<i64>,
}

/// Runs one set of prompt parts as an ordinary chat turn and finishes it through
/// `finish_chat_inference`: the outcome, its own message (a tool-calling
/// reply or the settled final reply) and any due compaction obligation, all
/// in one transaction - see `complete_prompt_parts`'s doc comment. Compaction is
/// enqueued only when the outcome settled with a text reply whose exact
/// next-context size reaches `completion.compact_before_next_input_tokens`.
pub async fn complete_recorded<B: Backend>(
    store: &Store,
    backend: &B,
    completion: RecordedCompletion<'_>,
    mut on_token: impl FnMut(&str) + Send,
) -> Result<Completion> {
    loop {
        let prompt_parts = prompt_parts(
            store,
            completion.chat,
            completion.static_messages,
            completion.dynamic_context,
            completion.tools,
            completion.perceiver,
        )
        .await?;
        match complete_prompt_parts(
            store,
            backend,
            StoredRequest {
                events: completion.events.clone(),
                agent_id: completion.chat.agent_id(),
                chat_turn_id: completion.chat_turn_id,
                agent_turn_id: completion.agent_turn_id,
                prompt_parts: &prompt_parts,
                sampling: completion.sampling.clone(),
                model: completion.model,
            },
            CompactionPolicy {
                chat_turn_id: completion.chat_turn_id,
                compact_before_next_input_tokens: completion.compact_before_next_input_tokens,
                sampling: &completion.sampling,
                model: completion.model,
                ending_tools: completion.ending_tools,
            },
            &mut on_token,
        )
        .await
        {
            Ok(result) => return Ok(result),
            Err(error) if error.downcast_ref::<ContextCapacityExceeded>().is_some() => {
                // This is the one normal-agent completion boundary. A tool
                // result can make its persisted history exceed fixed KV
                // capacity before a final reply exists, so persist the same
                // deferred obligation here, wait for it, and retry. Candidate
                // summaries are admitted only by attempting real inference.
                let capacity = error
                    .downcast_ref::<ContextCapacityExceeded>()
                    .expect("capacity error was checked above");
                let ContextCapacityExceeded::FixedKv {
                    requested_tokens, ..
                } = capacity;
                // A rejection after an earlier recovery means the messages it
                // kept were too big, so the next one keeps fewer (halving, down
                // to none); once nothing is left to summarize it fails.
                store
                    .enqueue_capacity_compaction(
                        completion.chat,
                        *requested_tokens,
                        error
                            .downcast_ref::<RejectedInference>()
                            .map(|rejected| rejected.0),
                        CompactionPolicy {
                            chat_turn_id: completion.chat_turn_id,
                            compact_before_next_input_tokens: completion
                                .compact_before_next_input_tokens,
                            sampling: &completion.sampling,
                            model: completion.model,
                            ending_tools: completion.ending_tools,
                        },
                    )
                    .await
                    .context("persisting capacity recovery compaction")?;
                backend
                    .after_agent(store, completion.chat, &completion.events)
                    .await
                    .context("admitting capacity recovery compaction")?;
                backend
                    .before_agent(store, completion.chat, &completion.events)
                    .await
                    .context("waiting for capacity recovery compaction")?;
                let still_pending = store
                    .pending_compaction_for_chat(completion.chat.chat_id())
                    .await?;
                ensure!(
                    still_pending.is_none(),
                    "backend did not resolve capacity recovery compaction for agent {}; use the scheduled model backend",
                    completion.chat.agent_id()
                );
            }
            Err(error) => return Err(error),
        }
    }
}

pub async fn prompt_parts(
    store: &Store,
    chat: AgentChat,
    static_messages: &[Message],
    dynamic_context: &[&str],
    tools: &[ToolDefinition],
    perceiver: Option<i64>,
) -> Result<Vec<PromptPart>> {
    let mut prompt_parts = Vec::new();
    for message in static_messages {
        let MessageContent::Text(content) = &message.content else {
            anyhow::bail!("static context messages must contain text");
        };
        let text = store
            .store_prompt_text(content)
            .await
            .context("storing static context text")?;
        prompt_parts.push(PromptPart::Text {
            text,
            role: message.role.clone(),
        });
    }
    for context in dynamic_context {
        prompt_parts.push(PromptPart::Context {
            context: store
                .store_prompt_text(context)
                .await
                .context("storing dynamic context")?,
        });
    }
    if !tools.is_empty() {
        let definitions = serde_json::to_string(tools).context("serializing tool definitions")?;
        prompt_parts.push(PromptPart::Tools {
            text: store
                .store_prompt_text(&definitions)
                .await
                .context("storing tool definitions")?,
        });
    }
    prompt_parts.extend(
        store
            .live_prompt_parts_for(chat, perceiver)
            .await
            .context("assembling agent message context")?,
    );
    Ok(prompt_parts)
}

/// Carried by the error of a request the fixed context rejected: the recorded
/// inference that did not run.
#[derive(Debug)]
struct RejectedInference(i64);

impl std::fmt::Display for RejectedInference {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "inference {} was rejected for its size", self.0)
    }
}

#[derive(Debug)]
pub struct Completion {
    pub response: Response,
    /// The inference this response came from, so a tool-calling turn can
    /// attribute its results to the call that requested them.
    pub inference_id: i64,
}

/// Everything needed to send and record one inference from already assembled prompt parts.
pub struct StoredRequest<'a> {
    pub events: broadcast::Sender<DevEvent>,
    pub agent_id: i64,
    pub chat_turn_id: Option<i64>,
    /// Every inference belongs to one agent turn (design.md's `agent turn` is
    /// "one agent loop"). Detached replay (`main.rs`'s `replay` command)
    /// creates its own throwaway chat turn/agent turn for this rather than
    /// running outside the concept entirely, so `inference.agent_turn_id`
    /// never needs a NULL case.
    pub agent_turn_id: i64,
    pub prompt_parts: &'a [PromptPart],
    pub sampling: Sampling,
    pub model: &'a str,
}

/// A model outcome not yet recorded as complete. Every stored request
/// stops here rather than finishing itself, so the caller can choose the
/// finishing transaction its record kind needs: `finish_chat_inference` for
/// an ordinary agent turn, `finish_summary_inference` for compaction, or
/// plain `finish_inference` for detached replay - the three producer
/// operations design.md's Chat schema describes, all sharing this run step.
pub struct RunOutcome {
    pub inference: Inference,
    pub outcome: InferenceOutcome,
    pub duration_ms: u64,
    /// `Ok` only when the outcome was a successful response; carries the
    /// same information as `outcome` in a form callers can inspect (e.g. tool
    /// calls vs. text) without re-matching `InferenceOutcome`. The original
    /// error and its type are preserved (not just its message) so a caller
    /// can still `downcast_ref` it - e.g. `complete_recorded`'s
    /// `ContextCapacityExceeded` retry, which needs the concrete error type,
    /// not a re-wrapped string.
    pub result: Result<Response>,
}

/// The identity and live output channel of one recorded inference. Its caller
/// retains this scope until the outcome's completion transaction has committed.
pub struct Inference {
    pub id: i64,
    pub agent_id: i64,
    chat_turn_id: Option<i64>,
    events: broadcast::Sender<DevEvent>,
}

impl Inference {
    pub async fn start(
        store: &Store,
        input: InferenceInput<'_>,
        events: broadcast::Sender<DevEvent>,
    ) -> Result<Self> {
        let parent_inference_id = store
            .agent_turn_parent_inference_id(input.agent_turn_id)
            .await?;
        let agent_id = input.agent_id;
        let chat_turn_id = input.chat_turn_id;
        let id = store.start_inference(input).await?;
        let inference = Self {
            id,
            agent_id,
            chat_turn_id,
            events,
        };
        inference.publish(DevEvent::InferenceStarted {
            inference_id: id,
            agent_id,
            chat_turn_id,
            parent_inference_id,
        });
        Ok(inference)
    }

    pub fn token(&self, offset: usize, text: &str) {
        self.publish(DevEvent::Token {
            inference_id: self.id,
            offset,
            text: text.to_string(),
        });
    }

    fn completed(self, error: Option<String>) -> i64 {
        self.publish(DevEvent::InferenceCompleted {
            inference_id: self.id,
            error,
        });
        self.publish(DevEvent::Changed {
            chat_turn_id: self.chat_turn_id,
            inference_id: Some(self.id),
        });
        self.id
    }

    pub async fn finish(
        self,
        store: &Store,
        outcome: InferenceOutcome,
        duration_ms: u64,
    ) -> Result<()> {
        let error = match &outcome {
            InferenceOutcome::Error(error) => Some(error.clone()),
            InferenceOutcome::Response(_) => None,
        };
        store
            .finish_inference(self.id, outcome, duration_ms)
            .await?;
        self.completed(error);
        Ok(())
    }

    fn publish(&self, event: DevEvent) {
        let _no_live_viewers = self.events.send(event);
    }
}

/// Run one set of prompt parts against the backend and record its start, without deciding
/// how to finish it - see `RunOutcome`.
pub async fn run_prompt_parts<B: Backend>(
    store: &Store,
    backend: &B,
    completion: StoredRequest<'_>,
    mut on_token: impl FnMut(&str) + Send,
) -> Result<RunOutcome> {
    let request = store
        .request_for_prompt_parts(
            completion.agent_id,
            completion.prompt_parts,
            completion.sampling,
        )
        .await
        .context("assembling inference request")?;
    let inference = Inference::start(
        store,
        InferenceInput {
            agent_id: completion.agent_id,
            chat_turn_id: completion.chat_turn_id,
            agent_turn_id: completion.agent_turn_id,
            prompt_parts: completion.prompt_parts,
            request: &request,
            model: completion.model,
        },
        completion.events,
    )
    .await
    .context("recording inference before execution")?;
    let started_at = Instant::now();
    let mut emitted_bytes = 0;
    let result = backend
        .complete_with_recording(
            request,
            |token| {
                inference.token(emitted_bytes, token);
                emitted_bytes += token.len();
                on_token(token);
            },
            store,
            inference.id,
        )
        .await;
    let duration_ms = u64::try_from(started_at.elapsed().as_millis())
        .context("inference duration exceeds supported range")?;
    let outcome = match &result {
        Ok(response) => InferenceOutcome::Response(response.clone()),
        Err(error) => InferenceOutcome::Error(format!("{error:#}")),
    };
    Ok(RunOutcome {
        inference,
        outcome,
        duration_ms,
        result,
    })
}

/// Run a set of prompt parts and finish it as an ordinary chat turn (design.md's
/// `finish_chat_inference`): the outcome, its own reply message (a
/// tool-calling turn's assistant message or the settled final reply) and any
/// due compaction obligation, in one transaction. `policy` supplies the
/// compaction threshold/prompt parts; whether this outcome is even eligible
/// (a settled text reply, not tool calls) is decided from the outcome itself.
pub async fn complete_prompt_parts<B: Backend>(
    store: &Store,
    backend: &B,
    completion: StoredRequest<'_>,
    policy: CompactionPolicy<'_>,
    on_token: impl FnMut(&str) + Send,
) -> Result<Completion> {
    let mut run = run_prompt_parts(store, backend, completion, on_token).await?;
    let succeeded = run.result.is_ok();
    // A request the fixed context rejected says which inference it was, so the
    // compaction it causes can name its cause.
    let inference_id = run.inference.id;
    run.result = match run.result {
        Err(error) if error.downcast_ref::<ContextCapacityExceeded>().is_some() => {
            Err(error.context(RejectedInference(inference_id)))
        }
        other => other,
    };
    store
        .finish_chat_inference(
            run.inference.id,
            run.inference.agent_id,
            run.outcome,
            run.duration_ms,
            policy,
        )
        .await
        .with_context(|| {
            if succeeded {
                format!("recording completed inference {}", run.inference.id)
            } else {
                format!("recording failed inference {}", run.inference.id)
            }
        })?;
    let inference_id = run
        .inference
        .completed(run.result.as_ref().err().map(|error| format!("{error:#}")));
    Ok(Completion {
        response: run.result.context("running inference")?,
        inference_id,
    })
}

/// Run a set of prompt parts and finish it as a compaction inference (design.md's
/// `finish_summary_inference`): the outcome, its summary activation (when
/// `covered_ranges` names an eligible range) and completion of `job`'s
/// obligation, all in one transaction.
pub async fn complete_summary_prompt_parts<B: Backend>(
    store: &Store,
    backend: &B,
    completion: StoredRequest<'_>,
    job: &crate::store::PendingCompaction,
    covered_ranges: Option<&[crate::store::PositionRange]>,
    summary_metadata: (&str, i64),
    on_token: impl FnMut(&str) + Send,
) -> Result<Completion> {
    let run = run_prompt_parts(store, backend, completion, on_token).await?;
    let succeeded = run.result.is_ok();
    store
        .finish_summary_inference(
            run.inference.id,
            job,
            run.outcome,
            run.duration_ms,
            covered_ranges,
            summary_metadata,
        )
        .await
        .with_context(|| {
            if succeeded {
                format!(
                    "recording completed compaction inference {}",
                    run.inference.id
                )
            } else {
                format!("recording failed compaction inference {}", run.inference.id)
            }
        })?;
    let inference_id = run
        .inference
        .completed(run.result.as_ref().err().map(|error| format!("{error:#}")));
    Ok(Completion {
        response: run.result.context("running compaction inference")?,
        inference_id,
    })
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex};

    use super::*;
    use crate::{
        inference::InferenceScheduler,
        llm::{Content, Role, Usage},
        store::RecordedOutcome,
    };

    struct FailingBackend;

    struct StreamingBackend;

    struct CapacityBackend {
        responses: Mutex<VecDeque<Result<Response>>>,
    }

    impl Backend for FailingBackend {
        async fn complete(
            &self,
            _request: crate::llm::Request,
            _on_token: impl FnMut(&str) + Send,
        ) -> Result<Response> {
            anyhow::bail!("connection lost")
        }
    }

    impl Backend for StreamingBackend {
        async fn complete(
            &self,
            _request: crate::llm::Request,
            mut on_token: impl FnMut(&str) + Send,
        ) -> Result<Response> {
            on_token("hello");
            Ok(Response {
                content: Content::Text("hello".to_string()),
                reasoning: String::new(),
                usage: Usage {
                    input_tokens: 3,
                    output_tokens: 1,
                },
            })
        }
    }

    impl Backend for CapacityBackend {
        async fn complete(
            &self,
            _request: crate::llm::Request,
            _on_token: impl FnMut(&str) + Send,
        ) -> Result<Response> {
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .context("unexpected capacity-recovery inference")?
        }
    }

    async fn test_agent(store: &Store) -> i64 {
        let world = store.create_world("test world").await.unwrap();
        let agent = store.create_agent(world).await.unwrap();
        store
            .append_message(agent, &Message::text(Role::User, "Hello"))
            .await
            .unwrap();
        agent
    }

    /// A real agent turn, so `RecordedCompletion`/`StoredRequest` can
    /// thread a genuine `agent_turn_id` rather than a synthetic one - every
    /// inference belongs to one (design.md's `agent turn`).
    async fn test_agent_turn(store: &Store, agent: i64) -> i64 {
        let world_id = store.world_id_for_agent(agent).await.unwrap();
        let chat_turn = store.begin_chat_turn(world_id, "test").await.unwrap();
        store
            .start_agent_turn(
                Some(chat_turn.id),
                store.agent_chat(agent).await.unwrap(),
                None,
                None,
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn assembled_completion_streams_and_records_a_history_prompt_parts() {
        let db = crate::store::TestDatabase::new("context-test");
        let store = Store::open(db.path()).await.expect("store should open");
        let agent = test_agent(&store).await;
        let agent_turn_id = test_agent_turn(&store, agent).await;
        let other_id = store.create_world("another world").await.unwrap();
        let worlds = crate::world::World::load(&store).await.unwrap();
        let world =
            crate::world::World::get(&worlds, store.world_id_for_agent(agent).await.unwrap())
                .unwrap();
        let mut events = world.events.subscribe();
        let mut other_events = crate::world::World::get(&worlds, other_id)
            .unwrap()
            .events
            .subscribe();
        let mut streamed = String::new();
        let completion = complete_recorded(
            &store,
            &StreamingBackend,
            RecordedCompletion {
                events: world.events.clone(),
                chat: store.agent_chat(agent).await.unwrap(),
                chat_turn_id: None,
                agent_turn_id,
                static_messages: &[Message::text(Role::System, "Be concise.")],
                dynamic_context: &[],
                tools: &[],
                ending_tools: &[],
                sampling: Sampling {
                    temperature: 0.0,
                    ..Default::default()
                },
                model: "streaming-model",
                compact_before_next_input_tokens: usize::MAX,
                perceiver: None,
            },
            |token| streamed.push_str(token),
        )
        .await
        .unwrap();
        let inference_id = completion.inference_id;
        let response = completion.response;
        assert!(
            matches!(events.try_recv(), Ok(DevEvent::InferenceStarted { inference_id: id, agent_id, .. }) if id == inference_id && agent_id == agent)
        );
        assert!(
            matches!(events.try_recv(), Ok(DevEvent::Token { inference_id: id, offset: 0, text }) if id == inference_id && text == "hello")
        );
        assert!(
            matches!(events.try_recv(), Ok(DevEvent::InferenceCompleted { inference_id: id, error: None }) if id == inference_id)
        );
        assert!(
            matches!(events.try_recv(), Ok(DevEvent::Changed { inference_id: Some(id), .. }) if id == inference_id)
        );
        assert!(
            matches!(
                other_events.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ),
            "inference notifications must remain in their own world"
        );
        assert_eq!(streamed, "hello");
        assert_eq!(response.content, Content::Text("hello".to_string()));
        let recorded = store.reconstruct_inference(inference_id).await.unwrap();
        assert_eq!(recorded.request.messages.len(), 2);
        assert_eq!(recorded.outcome, RecordedOutcome::Response(response));
    }

    #[tokio::test]
    async fn failed_completion_is_reconstructable_without_an_assistant_message() {
        let db = crate::store::TestDatabase::new("context-test");
        let store = Store::open(db.path()).await.expect("store should open");
        let agent = test_agent(&store).await;
        let agent_turn_id = test_agent_turn(&store, agent).await;

        let (events, mut notifications) = broadcast::channel(256);
        let error = complete_recorded(
            &store,
            &FailingBackend,
            RecordedCompletion {
                events,
                chat: store.agent_chat(agent).await.unwrap(),
                chat_turn_id: None,
                agent_turn_id,
                static_messages: &[],
                dynamic_context: &[],
                tools: &[],
                ending_tools: &[],
                sampling: Sampling {
                    temperature: 0.0,
                    ..Default::default()
                },
                model: "failing-model",
                compact_before_next_input_tokens: usize::MAX,
                perceiver: None,
            },
            |_| {},
        )
        .await
        .expect_err("backend failure should propagate");
        assert!(error.to_string().contains("running inference"));
        assert!(matches!(
            notifications.try_recv(),
            Ok(DevEvent::InferenceStarted { .. })
        ));
        assert!(
            matches!(notifications.try_recv(), Ok(DevEvent::InferenceCompleted { error: Some(error), .. }) if error.contains("connection lost"))
        );
        let recorded = store.reconstruct_inference(1).await.unwrap();
        assert_eq!(recorded.request.messages.len(), 1);
        assert_eq!(
            recorded.outcome,
            RecordedOutcome::Error("connection lost".to_string())
        );
        assert!(
            store.pending_compaction(agent).await.unwrap().is_none(),
            "ordinary model failures must not be misclassified as compactable context pressure"
        );
    }

    #[tokio::test]
    async fn capacity_recovery_halves_the_kept_messages_on_each_failure_and_stops_when_none_are_left()
     {
        let db = crate::store::TestDatabase::new("context-test");
        let store = Store::open(db.path()).await.expect("store should open");
        let agent = test_agent(&store).await;
        let agent_turn_id = test_agent_turn(&store, agent).await;
        store
            .append_message(agent, &Message::text(Role::Assistant, "A first reply."))
            .await
            .unwrap();
        store
            .append_message(agent, &Message::text(Role::User, "The latest question."))
            .await
            .unwrap();
        let backend = InferenceScheduler::new(
            CapacityBackend {
                responses: Mutex::new(VecDeque::from([
                    Err(ContextCapacityExceeded::FixedKv {
                        requested_tokens: 101,
                        max_context_tokens: 100,
                    }
                    .into()),
                    Ok(Response {
                        content: Content::Text("A concise summary.".into()),
                        reasoning: String::new(),
                        usage: Usage {
                            input_tokens: 1,
                            output_tokens: 1,
                        },
                    }),
                    // Still too big: the next recovery keeps fewer messages.
                    Err(ContextCapacityExceeded::FixedKv {
                        requested_tokens: 101,
                        max_context_tokens: 100,
                    }
                    .into()),
                    Ok(Response {
                        content: Content::Text("A second summary.".into()),
                        reasoning: String::new(),
                        usage: Usage {
                            input_tokens: 1,
                            output_tokens: 1,
                        },
                    }),
                    // Still too big with nothing left to summarize.
                    Err(ContextCapacityExceeded::FixedKv {
                        requested_tokens: 101,
                        max_context_tokens: 100,
                    }
                    .into()),
                ])),
            },
            crate::settings::Limits {
                max_concurrent_inferences: 1,
                max_inferences_per_chat: 8,
                max_inferences_total: 64,
                max_context_tokens: 100,
                max_output_tokens: 10,
                compact_before_next_input_tokens: 90,
                keep_raw_messages: 1,
                merge_chat_messages: 64,
                presence_departure_seconds: 60,
            },
        )
        .unwrap()
        .foreground();
        let error = complete_recorded(
            &store,
            &backend,
            RecordedCompletion {
                events: broadcast::channel(256).0,
                chat: store.agent_chat(agent).await.unwrap(),
                chat_turn_id: None,
                agent_turn_id,
                static_messages: &[],
                dynamic_context: &[],
                tools: &[],
                ending_tools: &[],
                sampling: Sampling {
                    temperature: 0.0,
                    ..Default::default()
                },
                model: "capacity-test",
                compact_before_next_input_tokens: 90,
                perceiver: None,
            },
            |_| {},
        )
        .await
        .expect_err("a rejection with nothing left to summarize must fail instead of looping");
        assert!(
            format!("{error:#}").contains("no older history to summarize"),
            "unexpected error: {error:#}"
        );
        // As for any recovery that cannot succeed, the obligation stays pending.
        assert!(store.pending_compaction(agent).await.unwrap().is_some());
    }
}
