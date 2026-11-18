use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail, ensure};

use crate::{
    context::{self, Completion},
    inspection::ToolDefinition,
    llm::{Backend, Content, Message, Response, Role, Sampling, ToolCall},
    settings::Limits,
    store::{AgentChat, CompactionPolicy, PromptPart, Store},
    tools::{self, AfterToolResult, MembershipChange, Tool},
};

/// Inference budget for one external trigger, shared by every agent it
/// reaches so recursive calls draw from the same total. Exhausting either
/// bound is a hard error: the bounds only ever fire on a loop that is already
/// wrong, so the failure must reach the user rather than an agent.
struct BudgetState {
    limits: Limits,
    total_spent: u32,
}

/// Inference budget for one external trigger. Clones share the same counter so
/// a nested GM or NPC call cannot reset the trigger-wide limit.
#[derive(Clone)]
pub struct Budget {
    state: Arc<Mutex<BudgetState>>,
}

impl Budget {
    pub fn new(limits: Limits) -> Self {
        Self {
            state: Arc::new(Mutex::new(BudgetState {
                limits,
                total_spent: 0,
            })),
        }
    }

    /// A budget that has already spent `spent` inferences: the saved counter of
    /// a discussion whose earlier steps ran in other call stacks.
    pub fn restore(limits: Limits, spent: u32) -> Self {
        Self {
            state: Arc::new(Mutex::new(BudgetState {
                limits,
                total_spent: spent,
            })),
        }
    }

    /// Charge one inference against the whole trigger and the current chat.
    pub fn spend(&self, chat_spent: u32) -> Result<()> {
        let mut state = self.state.lock().expect("inference budget poisoned");
        if chat_spent >= state.limits.max_inferences_per_chat {
            bail!(
                "chat reached its limit of {} inferences without settling on a reply \
                 (limits.max_inferences_per_chat)",
                state.limits.max_inferences_per_chat
            );
        }
        if state.total_spent >= state.limits.max_inferences_total {
            bail!(
                "this action reached its limit of {} inferences across all agents \
                 (limits.max_inferences_total)",
                state.limits.max_inferences_total
            );
        }
        state.total_spent += 1;
        Ok(())
    }

    pub fn limits(&self) -> Limits {
        self.state.lock().expect("inference budget poisoned").limits
    }

    /// Inferences charged so far, to checkpoint between steps.
    pub fn spent(&self) -> u32 {
        self.state
            .lock()
            .expect("inference budget poisoned")
            .total_spent
    }
}

/// Per-trigger provenance shared by every nested agent call.
#[derive(Clone)]
pub struct CallContext {
    chat_turn_id: Option<i64>,
    parent_tool_execution_id: Option<i64>,
    agents: Arc<Mutex<Vec<i64>>>,
}

impl CallContext {
    pub fn root(chat_turn_id: Option<i64>) -> Self {
        Self {
            chat_turn_id,
            parent_tool_execution_id: None,
            agents: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// A nested agent call spawned by `parent_tool_execution_id` (design.md's
    /// `agent turn.parent_tool_execution_id`: "Each nested agent turn records
    /// this exact parent execution").
    pub fn child(&self, parent_tool_execution_id: i64) -> Self {
        Self {
            chat_turn_id: self.chat_turn_id,
            parent_tool_execution_id: Some(parent_tool_execution_id),
            agents: Arc::clone(&self.agents),
        }
    }

    fn enter(&self, agent_id: i64) -> Result<ActiveAgent> {
        let mut agents = self.agents.lock().expect("agent call stack poisoned");
        ensure!(
            !agents.contains(&agent_id),
            "agent {agent_id} would recursively call itself"
        );
        agents.push(agent_id);
        Ok(ActiveAgent {
            agents: Arc::clone(&self.agents),
            agent_id,
        })
    }
}

struct ActiveAgent {
    agents: Arc<Mutex<Vec<i64>>>,
    agent_id: i64,
}

impl Drop for ActiveAgent {
    fn drop(&mut self) {
        let removed = self.agents.lock().expect("agent call stack poisoned").pop();
        debug_assert_eq!(removed, Some(self.agent_id));
    }
}

/// A boxed future that reads the current state from the store.
pub type ContextFuture<'a> =
    std::pin::Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send + 'a>>;

/// The current-state text shown with a request and never stored in the chat.
/// `Fresh` is read again before every inference of a turn, so a turn whose
/// tools change that state always shows the agent the state as it is.
pub enum DynamicContext<'a> {
    Fixed(&'a [&'a str]),
    Fresh(&'a (dyn Fn() -> ContextFuture<'a> + Send + Sync)),
}

impl DynamicContext<'_> {
    async fn read(&self) -> Result<Vec<String>> {
        match self {
            Self::Fixed(texts) => Ok(texts.iter().map(|text| text.to_string()).collect()),
            Self::Fresh(read) => read().await,
        }
    }
}

/// One agent's turn: its inferences and tool calls until it stops calling tools, recorded as one
/// `agent_turn` row inside a chat turn. It holds all stored inputs for the completion; the callbacks
/// that surface live output stay local to the turn rather than becoming persisted state.
pub struct AgentTurn<'a> {
    pub events: tokio::sync::broadcast::Sender<crate::inspection::DevEvent>,
    /// The chat selected and validated before this agent turn begins.
    pub chat: AgentChat,
    pub static_messages: &'a [Message],
    pub dynamic_context: DynamicContext<'a>,
    pub tools: &'a [Tool],
    /// Set only when `tools` holds a terminal tool: the turn then ends only
    /// through one, and an agent that answers in plain text is told this and
    /// run again. That is an error to investigate, not a path to rely on. A turn
    /// with tools that merely end it has no reminder: plain text ends it too.
    pub terminal_reminder: Option<&'a str>,
    pub sampling: Sampling,
    pub model: &'a str,
    /// The character this turn answers and may only tell what they perceived.
    pub perceiver: Option<i64>,
}

/// The response that ended an agent turn: a plain-text reply, or the tool calls that ended it
/// through a terminal tool. Only returned once the loop has actually finished, not for an
/// intermediate tool-calling response.
pub struct FinalResponse {
    pub response: Response,
    /// The final inference that ended this agent turn.
    pub inference_id: i64,
    /// Whether this agent turn executed a model-requested tool before its
    /// final response.
    pub used_tools: bool,
}

/// RAII guard over one `agent turn` row (design.md: "An agent turn wrapper
/// finishes its own outcome on every exit, including schema rejection,
/// execution error and safety-budget exhaustion"). `finish` records the real
/// outcome on the ordinary return path; anything still armed on drop (an
/// early `?` propagation this function did not explicitly finish) is an
/// unexpected interruption, not a normal outcome, and is recorded as such
/// rather than left permanently "running".
struct AgentTurnGuard<'a> {
    store: &'a Store,
    agent_turn_id: i64,
    finished: bool,
}

impl<'a> AgentTurnGuard<'a> {
    async fn start(
        store: &'a Store,
        chat_turn_id: Option<i64>,
        chat: AgentChat,
        parent_tool_execution_id: Option<i64>,
    ) -> Result<Self> {
        let agent_turn_id = store
            .start_agent_turn(chat_turn_id, chat, parent_tool_execution_id, None)
            .await
            .context("starting agent turn")?;
        Ok(Self {
            store,
            agent_turn_id,
            finished: false,
        })
    }

    /// Record how the agent turn ended and pass its result on. The turn's own
    /// error is the one the caller needs; if finishing the agent turn row also
    /// fails (e.g. an unexpected double-finish race), that is a secondary
    /// bookkeeping problem and must not replace or hide the real cause.
    async fn settle(self, result: Result<FinalResponse>) -> Result<FinalResponse> {
        match result {
            Ok(settled) => {
                self.finish("settled").await?;
                Ok(settled)
            }
            Err(error) => {
                if let Err(finish_error) = self.finish("error").await {
                    tracing::error!(
                        error = %format!("{finish_error:#}"),
                        "failed to finish agent turn after a turn error"
                    );
                }
                Err(error)
            }
        }
    }

    async fn finish(mut self, outcome: &str) -> Result<()> {
        self.finished = true;
        self.store
            .finish_agent_turn(self.agent_turn_id, outcome)
            .await
            .context("finishing agent turn")
    }
}

impl Drop for AgentTurnGuard<'_> {
    fn drop(&mut self) {
        // settle() calls finish() on both the Ok
        // and Err arms before returning, so reaching drop still armed cannot
        // happen on any path that exists today. A detached background write
        // here would not actually be "failing loudly" - it would silently
        // paper over exactly the bug this exists to catch. If a future edit
        // adds a return path that skips finish(), this must fail the test/
        // debug build that exercises it, not quietly self-heal at runtime;
        // process-restart recovery (close_interrupted_turns) already
        // exists as the sanctioned recovery path for a genuine process
        // death (e.g. a panic), which Drop cannot reliably run for anyway.
        debug_assert!(
            self.finished,
            "agent turn {} dropped without an explicit outcome - a return path skipped finish()",
            self.agent_turn_id
        );
    }
}

/// A recorded side inference over an agent's chat: the agent sees its chat,
/// its static and dynamic context, then `request`, and replies in plain text.
/// Neither the request nor the reply enters the chat, so the agent never sees
/// them again; the reply is the caller's to store. Developer Mode lists it in
/// the agent's history as a labelled side inference.
pub async fn complete_aside<B: Backend>(
    store: &Store,
    backend: &B,
    budget: &Budget,
    turn: AgentTurn<'_>,
    request: &str,
    call: &CallContext,
) -> Result<FinalResponse> {
    ensure!(
        turn.tools.is_empty() && turn.terminal_reminder.is_none(),
        "a side inference has no tools"
    );
    let _active = call.enter(turn.chat.agent_id())?;
    let agent_turn = AgentTurnGuard::start(
        store,
        call.chat_turn_id,
        turn.chat,
        call.parent_tool_execution_id,
    )
    .await?;
    let agent_turn_id = agent_turn.agent_turn_id;
    let result: Result<FinalResponse> = async {
        budget.spend(0).context("resolving this side inference")?;
        backend
            .before_agent(store, turn.chat, &turn.events)
            .await
            .context("waiting for earlier deferred work for this agent")?;
        let dynamic_context = turn.dynamic_context.read().await?;
        let mut prompt_parts = context::prompt_parts(
            store,
            turn.chat,
            turn.static_messages,
            &dynamic_context
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            &[],
            turn.perceiver,
        )
        .await?;
        prompt_parts.push(PromptPart::Text {
            text: store
                .store_prompt_text(request)
                .await
                .context("storing the side request")?,
            role: Role::User,
        });
        let run = context::run_prompt_parts(
            store,
            backend,
            context::StoredRequest {
                events: turn.events.clone(),
                agent_id: turn.chat.agent_id(),
                chat_turn_id: call.chat_turn_id,
                agent_turn_id,
                prompt_parts: &prompt_parts,
                sampling: turn.sampling.clone(),
                model: turn.model,
            },
            |_| {},
        )
        .await
        .context("running the side inference")?;
        let inference_id = run.inference.id;
        run.inference
            .finish(store, run.outcome, run.duration_ms)
            .await
            .context("recording the side inference")?;
        Ok(FinalResponse {
            response: run.result.context("running the side inference")?,
            inference_id,
            used_tools: false,
        })
    }
    .await;
    agent_turn.settle(result).await
}

/// Resolve one chat turn, recording every model response and tool result in order.
pub async fn complete<B: Backend>(
    store: &Store,
    backend: &B,
    budget: &Budget,
    turn: AgentTurn<'_>,
    on_token: impl FnMut(&str) + Send,
    on_activity: impl FnMut(String),
) -> Result<Response> {
    let call = CallContext::root(None);
    complete_with_call_context(store, backend, budget, turn, &call, on_token, on_activity)
        .await
        .map(|settled| settled.response)
}

/// Resolve a turn while retaining its external chat turn and, for a nested
/// agent call, the tool_execution that caused it.
pub async fn complete_with_call_context<B: Backend>(
    store: &Store,
    backend: &B,
    budget: &Budget,
    turn: AgentTurn<'_>,
    call: &CallContext,
    on_token: impl FnMut(&str) + Send,
    on_activity: impl FnMut(String),
) -> Result<FinalResponse> {
    let _active = call.enter(turn.chat.agent_id())?;
    let agent_turn = AgentTurnGuard::start(
        store,
        call.chat_turn_id,
        turn.chat,
        call.parent_tool_execution_id,
    )
    .await?;
    let result = async {
        TurnRun::start(
            store,
            backend,
            budget,
            &turn,
            call,
            agent_turn.agent_turn_id,
        )
        .await?
        .run(on_token, on_activity)
        .await
    }
    .await;
    agent_turn.settle(result).await
}

/// A turn that passed its up-front checks and is ready to run its inference
/// loop, holding what every inference and tool call of the turn needs.
struct TurnRun<'a, 't, B: Backend> {
    store: &'a Store,
    backend: &'a B,
    budget: &'a Budget,
    turn: &'a AgentTurn<'t>,
    call: &'a CallContext,
    agent_turn_id: i64,
    definitions: Vec<ToolDefinition>,
    ending_tools: Vec<String>,
    /// The grouping proposals accepted so far, applied when the turn ends.
    accepted: std::sync::Mutex<crate::store::AcceptedInteractionGroupChanges>,
}

impl<'a, 't, B: Backend> TurnRun<'a, 't, B> {
    async fn start(
        store: &'a Store,
        backend: &'a B,
        budget: &'a Budget,
        turn: &'a AgentTurn<'t>,
        call: &'a CallContext,
        agent_turn_id: i64,
    ) -> Result<Self> {
        backend
            .before_agent(store, turn.chat, &turn.events)
            .await
            .context("waiting for earlier deferred work for this agent")?;
        let definitions =
            tools::definitions(turn.tools).context("validating declared tool schemas")?;
        ensure!(
            turn.terminal_reminder.is_none() || turn.tools.iter().any(Tool::is_terminal),
            "a turn can only remind the model to end with a terminal tool if it has one"
        );
        let ending_tools = turn
            .tools
            .iter()
            .filter(|tool| tool.ends_turn())
            .map(|tool| tool.definition().name)
            .collect();
        Ok(Self {
            store,
            backend,
            budget,
            turn,
            call,
            agent_turn_id,
            definitions,
            ending_tools,
            accepted: std::sync::Mutex::new(
                crate::store::AcceptedInteractionGroupChanges::default(),
            ),
        })
    }

    /// Infer and run tool calls until the model settles on a reply or a tool
    /// ends the turn.
    async fn run(
        &self,
        mut on_token: impl FnMut(&str) + Send,
        mut on_activity: impl FnMut(String),
    ) -> Result<FinalResponse> {
        let mut chat_spent = 0;
        let mut used_tools = false;
        loop {
            self.budget
                .spend(chat_spent)
                .context("resolving this chat turn")?;
            chat_spent += 1;
            // finish_chat_inference already wrote this reply as the agent's
            // own message (and, if it settled, any due compaction obligation)
            // atomic with the inference completion. Tool calls still need
            // their results executed and appended; a settled text reply is
            // done.
            let completion = self.infer(&mut on_token).await?;
            let Content::ToolCalls(calls) = &completion.response.content else {
                if self.refuse_plain_text(&completion).await? {
                    continue;
                }
                return self.settle(completion, used_tools).await;
            };
            used_tools = true;
            if self.run_batch(&completion, calls, &mut on_activity).await? {
                return self.settle(completion, used_tools).await;
            }
        }
    }

    async fn infer(&self, on_token: &mut (impl FnMut(&str) + Send)) -> Result<Completion> {
        let dynamic_context = self.turn.dynamic_context.read().await?;
        let dynamic_context: Vec<&str> = dynamic_context.iter().map(String::as_str).collect();
        context::complete_recorded(
            self.store,
            self.backend,
            context::RecordedCompletion {
                events: self.turn.events.clone(),
                chat: self.turn.chat,
                chat_turn_id: self.call.chat_turn_id,
                agent_turn_id: self.agent_turn_id,
                static_messages: self.turn.static_messages,
                dynamic_context: &dynamic_context,
                tools: &self.definitions,
                ending_tools: &self.ending_tools,
                sampling: self.turn.sampling.clone(),
                model: self.turn.model,
                compact_before_next_input_tokens: self
                    .budget
                    .limits()
                    .compact_before_next_input_tokens,
                perceiver: self.turn.perceiver,
            },
            on_token,
        )
        .await
        .context("running recorded agent inference")
    }

    /// A plain-text reply to a turn that must end with a terminal tool is
    /// refused and the model told so; true when it was refused and the turn
    /// must run again.
    async fn refuse_plain_text(&self, completion: &Completion) -> Result<bool> {
        let Some(reminder) = self.turn.terminal_reminder else {
            return Ok(false);
        };
        tracing::error!(
            agent_id = self.turn.chat.agent_id(),
            inference_id = completion.inference_id,
            reply = ?completion.response.content,
            "plain-text reply refused: the model must end its turn with a terminal tool call"
        );
        self.store
            .reject_reply(completion.inference_id)
            .await
            .context("flagging the refused plain-text reply")?;
        self.store
            .append_instruction(
                self.turn.chat,
                &Message::text(Role::User, reminder),
                self.call
                    .chat_turn_id
                    .context("a turn ending with a terminal tool runs in a chat turn")?,
            )
            .await
            .context("telling the model to end its turn with a tool call")?;
        Ok(true)
    }

    async fn settle(&self, completion: Completion, used_tools: bool) -> Result<FinalResponse> {
        self.apply_accepted_interaction_group_changes().await?;
        self.backend
            .after_agent(self.store, self.turn.chat, &self.turn.events)
            .await
            .context("admitting any due deferred compaction")?;
        Ok(FinalResponse {
            response: completion.response,
            inference_id: completion.inference_id,
            used_tools,
        })
    }

    /// Execute one response's tool calls in order. True when a completed
    /// terminal tool call ends the turn.
    async fn run_batch(
        &self,
        completion: &Completion,
        calls: &[ToolCall],
        mut on_activity: impl FnMut(String),
    ) -> Result<bool> {
        let cut_off =
            completion.response.usage.output_tokens >= self.budget.limits().max_output_tokens;
        let mut batch = Batch::create(self.store, completion.inference_id, calls, cut_off).await?;
        for (index, call) in calls.iter().enumerate() {
            on_activity(format!("tool call {}: {}", call.name, call.arguments));
            let execution_id = batch.executions[index];
            // Each call's execution, result recording and after-result
            // delivery run as one awaited block so a failure anywhere in it -
            // not only in execution itself - closes the batch the same way
            // (design.md: "One awaited batch boundary covers tool execution,
            // result persistence and result delivery").
            if let Err(error) = self.run_call(&mut batch, index, &mut on_activity).await {
                return Err(self.fail_batch(batch, Some(execution_id), error).await);
            }
            if batch.waiting {
                // The calls after one that ended the turn to wait for an
                // answer were written before the answer and do not run.
                self.store
                    .close_unrun_tool_calls(
                        batch.inference_id,
                        &format!(
                            "`{}` ended your turn to wait for an answer. Call this again afterwards if it is still wanted.",
                            call.name
                        ),
                    )
                    .await
                    .context("closing the calls after a waiting call")?;
                break;
            }
        }
        self.finish_batch(batch).await
    }

    async fn run_call(
        &self,
        batch: &mut Batch<'_>,
        index: usize,
        on_activity: &mut impl FnMut(String),
    ) -> Result<()> {
        let calls = batch.calls;
        let call = &calls[index];
        let execution_id = batch.executions[index];
        self.store
            .begin_tool_execution(execution_id)
            .await
            .with_context(|| format!("beginning tool call {}", call.id))?;
        let outcome = if batch.cut_off && index + 1 == calls.len() {
            // A reply that used its whole output allowance was cut off inside
            // its last call, which is incomplete.
            tools::ToolOutcome::Rejected(
                "The reply reached its length limit before this call was complete, so it was not run."
                    .to_string(),
            )
        } else {
            tools::execute(
                self.turn.tools,
                call,
                execution_id,
                batch.cannot_end_turn(index).as_deref(),
            )
            .await
            .with_context(|| format!("executing tool call {}", call.id))?
        };
        let Some((status, result, after_result)) =
            batch.record_outcome(self.turn.chat.agent_id(), index, outcome)
        else {
            return Ok(());
        };
        self.store
            .complete_tool_result(
                batch.inference_id,
                execution_id,
                status,
                &Message::tool_result(call.id.clone(), result.clone()),
            )
            .await
            .with_context(|| format!("storing result for tool call {}", call.id))?;
        on_activity(format!("tool result {}: {result}", call.id));
        batch.ended |= batch.waiting
            || (status == "completed" && tools::ends_turn(self.turn.tools, &call.name));
        batch.rejected |= status == "rejected";
        if let Some(after_result) = after_result {
            batch.deliveries.push((call.id.clone(), after_result));
        }
        Ok(())
    }

    /// Close a batch that failed at `failing_execution_id`. Every call has its
    /// result now, so the deliveries of the calls that did complete go ahead:
    /// a failure later in the response does not take back what already
    /// happened. Returns the error to propagate.
    async fn fail_batch(
        &self,
        batch: Batch<'_>,
        failing_execution_id: Option<i64>,
        error: anyhow::Error,
    ) -> anyhow::Error {
        let error =
            close_failed_calls(self.store, batch.inference_id, failing_execution_id, error).await;
        for (call_id, delivery) in batch.deliveries {
            if let Err(delivery_error) = delivery.await {
                tracing::error!(
                    call_id = %call_id,
                    error = %format!("{delivery_error:#}"),
                    "delivering an earlier call's result after a later call failed"
                );
            }
        }
        error
    }

    /// Deliver the batch's results, then apply its grouping proposals. True
    /// when the batch ended the turn.
    async fn finish_batch(&self, batch: Batch<'_>) -> Result<bool> {
        let inference_id = batch.inference_id;
        // Deliveries put messages into histories, possibly the caller's own,
        // so they wait until every call of the batch has its result: a message
        // between a call and a sibling's result would break the history.
        for (call_id, delivery) in batch.deliveries {
            if let Err(error) = delivery
                .await
                .with_context(|| format!("delivering result of tool call {call_id}"))
            {
                // Every call has its result except a deferred interaction group change,
                // which reports the failure.
                return Err(close_failed_calls(self.store, inference_id, None, error).await);
            }
        }
        if !batch.pending_changes.is_empty() {
            self.record_interaction_group_proposals(inference_id, batch.pending_changes)
                .await?;
        }
        Ok(batch.ended)
    }

    /// Grouping proposals are not applied while the turn runs (design.md's "Tool boundary"): the
    /// GM narrates to the interaction group it perceived the move in, and the interaction groups change when the turn
    /// ends. Each is checked now, and answered, so the model can correct a mistake. A failure
    /// leaves each call without a result, so the calls are closed with it.
    async fn record_interaction_group_proposals(
        &self,
        inference_id: i64,
        pending_changes: Vec<(String, i64, MembershipChange)>,
    ) -> Result<()> {
        let recorded: Result<()> = async {
            let proposals = self
                .store
                .resolve_membership_changes(inference_id, pending_changes)
                .await
                .context(
                    "resolving interaction interaction group proposals in the invoking Game Master's world",
                )?;
            let mut accepted = std::mem::take(
                &mut *self
                    .accepted
                    .lock()
                    .expect("accepted changes lock poisoned"),
            );
            let recorded = self
                .store
                .record_membership_proposals(&mut accepted, proposals)
                .await
                .context("recording interaction interaction group proposals");
            *self
                .accepted
                .lock()
                .expect("accepted changes lock poisoned") = accepted;
            recorded
        }
        .await;
        match recorded {
            Ok(()) => Ok(()),
            Err(error) => Err(close_failed_calls(self.store, inference_id, None, error).await),
        }
    }

    /// The turn is over: the interaction groups its accepted proposals change change now, after the joined
    /// interaction groups' chats have been compacted if they are large.
    async fn apply_accepted_interaction_group_changes(&self) -> Result<()> {
        let accepted = std::mem::take(
            &mut *self
                .accepted
                .lock()
                .expect("accepted changes lock poisoned"),
        );
        if accepted.is_empty() {
            return Ok(());
        }
        compact_merge_sources(
            self.store,
            self.backend,
            accepted.joined_chats(),
            self.budget.limits(),
            self.turn,
        )
        .await
        .context("compacting merge source chats before applying membership changes")?;
        self.store
            .apply_accepted_membership(
                accepted,
                self.turn.chat.world_id(),
                self.budget.limits().presence_departure_seconds,
            )
            .await
            .context("applying interaction interaction group membership changes")
    }
}

/// One response's tool calls and what they have produced so far.
struct Batch<'a> {
    inference_id: i64,
    calls: &'a [ToolCall],
    /// Every call's tool_execution row, created up front and keyed by its
    /// output ordinal, before any call executes (design.md: "Create rows for
    /// every call before executing the batch"), so sibling and not-yet-reached
    /// calls are always visible even if an earlier call fails outright.
    executions: Vec<i64>,
    /// The reply used its whole output allowance, so its last call is cut off.
    cut_off: bool,
    /// Grouping proposals, collected in call order and applied together, once,
    /// only after every ordinary call has settled with no error.
    pending_changes: Vec<(String, i64, MembershipChange)>,
    /// A completed terminal tool call ends the turn once the batch is done.
    ended: bool,
    /// An earlier call in this response was rejected, so the response cannot
    /// be the one that ends the turn.
    rejected: bool,
    /// A call ended the turn to wait for an answer.
    waiting: bool,
    deliveries: Vec<(String, AfterToolResult)>,
}

impl<'a> Batch<'a> {
    async fn create(
        store: &Store,
        inference_id: i64,
        calls: &'a [ToolCall],
        cut_off: bool,
    ) -> Result<Self> {
        let executions = store
            .create_tool_executions(inference_id, calls.len())
            .await
            .context("creating tool execution records")?;
        Ok(Self {
            inference_id,
            calls,
            executions,
            cut_off,
            pending_changes: Vec::new(),
            ended: false,
            rejected: false,
            waiting: false,
            deliveries: Vec::new(),
        })
    }

    /// Why call `index` cannot end the turn, if it cannot.
    fn cannot_end_turn(&self, index: usize) -> Option<String> {
        let later = &self.calls[index + 1..];
        if !later.is_empty() {
            let names: Vec<&str> = later.iter().map(|call| call.name.as_str()).collect();
            Some(format!("it was followed by {}", names.join(", ")))
        } else if self.rejected {
            Some("an earlier call in the response was rejected".to_string())
        } else {
            None
        }
    }

    /// Note what call `index`'s outcome means for the batch (a call that
    /// waits for an answer, a grouping proposal to apply at the end) and
    /// return the status, result and delivery to store for it; none for a
    /// grouping proposal, which has no result until it is applied.
    fn record_outcome(
        &mut self,
        agent_id: i64,
        index: usize,
        outcome: tools::ToolOutcome,
    ) -> Option<(&'static str, String, Option<AfterToolResult>)> {
        let call = &self.calls[index];
        match outcome {
            tools::ToolOutcome::Completed(content) => Some(("completed", content, None)),
            tools::ToolOutcome::Waiting(content) => {
                self.waiting = true;
                Some(("completed", content, None))
            }
            tools::ToolOutcome::CompletedAfter {
                content,
                after_result,
            } => Some(("completed", content, Some(after_result))),
            tools::ToolOutcome::Rejected(content) => {
                // The model produced an invalid call. Never normal: it is an
                // error to investigate, not a path to rely on.
                tracing::error!(
                    agent_id,
                    tool = %call.name,
                    call_id = %call.id,
                    reason = %content,
                    "tool call rejected: the model produced an invalid call"
                );
                Some(("rejected", content, None))
            }
            tools::ToolOutcome::PendingMembershipChange(change) => {
                self.pending_changes
                    .push((call.id.clone(), self.executions[index], change));
                None
            }
        }
    }
}

/// Close a failed batch's calls in history and return the error to propagate.
/// If closing itself fails, that failure is added to the original error's context.
async fn close_failed_calls(
    store: &Store,
    inference_id: i64,
    failing_execution_id: Option<i64>,
    error: anyhow::Error,
) -> anyhow::Error {
    match store
        .close_failed_tool_calls(inference_id, failing_execution_id, &format!("{error:#}"))
        .await
    {
        Ok(()) => error,
        Err(close_error) => error.context(format!(
            "also failed to record the failure in history: {close_error:#}"
        )),
    }
}

/// Before a merge commits, each source interaction group's own chat may need
/// compacting first (design.md's "Interaction groups and shared GM history": "Before
/// committing a merge, each incoming chat's unique suffix is eligible for
/// compaction if its raw-message count exceeds `merge_chat_messages`...
/// Run these jobs before capturing the final source cuts, so their
/// activation entries belong to the inherited history" and "interaction group changes
/// wait for affected pending compactions"). This runs before
/// `apply_membership_changes`'s own transaction - no database transaction may
/// span inference execution - so `apply_merge` naturally reads each source
/// chat's already-updated settled position as its source cut, with no
/// change needed there. Only proposals resolved in the invoking Game Master's
/// world expose sources here; rejected proposals cannot trigger preparation.
///
/// A chat may already have a pending job unrelated to this merge (e.g. an
/// ordinary token-threshold trigger, independent of raw message count) even
/// when its own count is under `merge_chat_messages` - `backend
/// .before_agent` is used rather than calling `compaction::run` directly so
/// an already-pending job is waited on through the same admission path a
/// concurrently running deferred compaction uses, never resolved twice.
async fn compact_merge_sources<B: Backend>(
    store: &Store,
    backend: &B,
    joined: impl Iterator<Item = AgentChat>,
    limits: Limits,
    turn: &AgentTurn<'_>,
) -> Result<()> {
    for chat in joined {
        let chat_id = chat.chat_id();
        if store.uncovered_message_count(chat_id).await? > limits.merge_chat_messages as i64 {
            store
                .enqueue_capacity_compaction(
                    chat,
                    0,
                    None,
                    CompactionPolicy {
                        chat_turn_id: None,
                        compact_before_next_input_tokens: 0,
                        sampling: &turn.sampling,
                        model: turn.model,
                        ending_tools: &[],
                    },
                )
                .await
                .with_context(|| format!("enqueueing merge-time compaction for chat {chat_id}"))?;
        }
        backend
            .before_agent(store, chat, &turn.events)
            .await
            .with_context(|| format!("waiting for compaction on merge source chat {chat_id}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex};

    use sqlx::query;

    use super::*;
    use crate::llm::{MessageContent, Role, ToolCall, ToolDefinition, Usage};
    use crate::settings::Limits;
    use crate::store::TestWorld;

    struct ScriptedBackend {
        responses: Mutex<VecDeque<Response>>,
        requests: Mutex<Vec<crate::llm::Request>>,
    }

    impl ScriptedBackend {
        fn new(responses: impl IntoIterator<Item = Response>) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().collect()),
                requests: Mutex::new(Vec::new()),
            }
        }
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
                .context("scripted backend received an unexpected inference")
        }
    }

    fn response(content: Content, reasoning: &str) -> Response {
        Response {
            content,
            reasoning: reasoning.to_string(),
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        }
    }

    async fn test_store() -> (Store, crate::store::TestDatabase, i64) {
        let db = crate::store::TestDatabase::new("agent-test");
        let store = Store::open(db.path()).await.unwrap();
        let world = store.create_world("test").await.unwrap();
        let agent = store.create_agent(world).await.unwrap();
        store
            .append_message(
                agent,
                &Message::text(Role::User, "Rook tries to dodge the falling beam."),
            )
            .await
            .unwrap();
        (store, db, agent)
    }

    fn scripted_turn<'a>(chat: AgentChat, tools: &'a [Tool]) -> AgentTurn<'a> {
        AgentTurn {
            events: tokio::sync::broadcast::channel(256).0,
            chat,
            static_messages: &[],
            dynamic_context: DynamicContext::Fixed(&[]),
            tools,
            terminal_reminder: tools
                .iter()
                .any(Tool::is_terminal)
                .then_some("End your turn with a tool call."),
            sampling: Sampling {
                temperature: 0.0,
                ..Default::default()
            },
            model: "scripted",
            perceiver: None,
        }
    }

    fn test_echo_arguments(text: &str) -> String {
        format!(r#"{{"text":"{text}"}}"#)
    }

    async fn history(store: &Store, agent: i64) -> Vec<Message> {
        let prompt_parts = store
            .live_prompt_parts(store.agent_chat(agent).await.unwrap())
            .await
            .unwrap();
        store
            .request_for_prompt_parts(
                agent,
                &prompt_parts,
                Sampling {
                    temperature: 0.0,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .messages
    }

    #[tokio::test]
    async fn tool_call_is_persisted_then_its_actual_result_enters_the_next_inference() {
        let (store, _db, agent_id) = test_store().await;
        let backend = ScriptedBackend::new([
            response(
                Content::ToolCalls(vec![ToolCall {
                    id: "echo-1".to_string(),
                    name: "test_echo".to_string(),
                    arguments: test_echo_arguments("Rook"),
                }]),
                "private scratch work",
            ),
            response(Content::Text("The beam catches you.".to_string()), ""),
        ]);
        let mut activity = Vec::new();
        let final_response = complete(
            &store,
            &backend,
            &Budget::new(Limits::default()),
            scripted_turn(
                store.agent_chat(agent_id).await.unwrap(),
                &[tools::test_echo()],
            ),
            |_| {},
            |event| activity.push(event),
        )
        .await
        .unwrap();

        assert_eq!(
            final_response.content,
            Content::Text("The beam catches you.".to_string())
        );
        assert_eq!(store.inference_count().await.unwrap(), 2);
        assert!(
            matches!(activity.as_slice(), [call, result]
                if call.starts_with("tool call test_echo:")
                    && result.starts_with("tool result echo-1:")),
            "tool activity must be emitted as each call and result occurs: {activity:?}"
        );
        {
            let requests = backend.requests.lock().unwrap();
            assert_eq!(
                requests[0].tools,
                tools::definitions(&[tools::test_echo()]).unwrap()
            );
            // The second inference must see the callback result, not the call arguments.
            assert!(matches!(requests[1].messages.as_slice(), [
                Message { content: MessageContent::Text(_), .. },
                Message { content: MessageContent::ToolCalls(calls), reasoning, .. },
                Message { content: MessageContent::ToolResult { tool_call_id, content }, .. },
            ] if calls[0].id == "echo-1"
                && reasoning.is_empty()
                && tool_call_id == "echo-1"
                && content == "Rook"));
        }
        let entries = history(&store, agent_id).await;
        // Reasoning is stored on the message but never replayed into context.
        assert!(
            matches!(&entries[1], Message { content: MessageContent::ToolCalls(_), reasoning, .. } if reasoning.is_empty())
        );
        assert!(
            matches!(&entries[2].content, MessageContent::ToolResult { tool_call_id, content }
                if tool_call_id == "echo-1" && content == "Rook")
        );

        // Provenance: the assistant call message and its result both link to the
        // first inference; the result names the exact tool_execution it
        // answers. The user message that opened the turn links to no inference.
        let produced = store.inference_message_ids(1).await.unwrap();
        assert!(
            matches!(
                produced.as_slice(),
                [
                    crate::store::InferenceMessage {
                        role: Role::Assistant,
                        answers_tool_execution_id: None,
                        ..
                    },
                    crate::store::InferenceMessage {
                        role: Role::Tool,
                        answers_tool_execution_id: Some(_),
                        ..
                    },
                ]
            ),
            "inference 1 produced the tool-call message and its result, keyed to its tool_execution: {produced:?}"
        );
        let second = store.inference_message_ids(2).await.unwrap();
        assert!(
            matches!(
                second.as_slice(),
                [crate::store::InferenceMessage {
                    role: Role::Assistant,
                    answers_tool_execution_id: None,
                    ..
                }]
            ),
            "the final inference produced only its assistant reply: {second:?}"
        );
        assert_eq!(
            store.message_source_inference_for_test(agent_id, 0).await,
            None,
            "player input is attributed to no inference"
        );
    }

    /// The plan's headline reconstruction target: an inference carrying real
    /// tool definitions must reassemble hash-equal, and a mutated definition
    /// must be rejected rather than silently reconstructing something else.
    #[tokio::test]
    async fn inferences_carrying_tools_reconstruct_and_detect_tampering() {
        let (store, _db, agent_id) = test_store().await;
        let backend =
            ScriptedBackend::new([response(Content::Text("Nothing to roll.".into()), "")]);
        complete(
            &store,
            &backend,
            &Budget::new(Limits::default()),
            scripted_turn(
                store.agent_chat(agent_id).await.unwrap(),
                &[tools::test_echo()],
            ),
            |_| {},
            |_| {},
        )
        .await
        .unwrap();

        let recorded = store.reconstruct_inference(1).await.unwrap();
        assert_eq!(
            recorded.request.tools,
            tools::definitions(&[tools::test_echo()]).unwrap(),
            "the recorded recipe must rebuild the exact tool list that was sent"
        );

        let pool = store.pool();
        let rows = query("UPDATE text SET content = '[]' WHERE content LIKE ?")
            .bind("%\"name\":\"test_echo\"%")
            .execute(&pool)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(rows, 1, "the test fixture must corrupt one tool definition");
        let error = store
            .reconstruct_inference(1)
            .await
            .expect_err("a mutated tool definition must fail reconstruction");
        assert!(format!("{error:#}").contains("does not match"), "{error:#}");
    }

    #[tokio::test]
    async fn unavailable_tool_becomes_a_result_the_model_can_explain() {
        let (store, _db, agent_id) = test_store().await;
        let backend = ScriptedBackend::new([
            response(
                Content::ToolCalls(vec![ToolCall {
                    id: "bad".to_string(),
                    name: "not_a_tool".to_string(),
                    arguments: "{}".to_string(),
                }]),
                "",
            ),
            response(Content::Text("I cannot do that here.".to_string()), ""),
        ]);
        let response = complete(
            &store,
            &backend,
            &Budget::new(Limits::default()),
            scripted_turn(
                store.agent_chat(agent_id).await.unwrap(),
                &[tools::test_echo()],
            ),
            |_| {},
            |_| {},
        )
        .await
        .unwrap();

        assert!(
            matches!(response.content, Content::Text(ref text) if text == "I cannot do that here.")
        );
        assert_eq!(store.inference_count().await.unwrap(), 2);
        assert!(matches!(
            history(&store, agent_id).await.as_slice(),
            [
                Message {
                    content: MessageContent::Text(_),
                    ..
                },
                Message {
                    content: MessageContent::ToolCalls(_),
                    ..
                },
                Message {
                    content: MessageContent::ToolResult { .. },
                    ..
                },
                Message {
                    content: MessageContent::Text(_),
                    ..
                },
            ]
        ));
    }

    #[tokio::test]
    async fn rejected_known_tool_arguments_are_returned_to_the_model() {
        let (store, _db, agent_id) = test_store().await;
        let backend = ScriptedBackend::new([
            response(
                Content::ToolCalls(vec![ToolCall {
                    id: "bad-arguments".to_string(),
                    name: "test_echo".to_string(),
                    arguments: "{}".to_string(),
                }]),
                "",
            ),
            response(Content::Text("I need text to echo.".to_string()), ""),
        ]);

        complete(
            &store,
            &backend,
            &Budget::new(Limits::default()),
            scripted_turn(
                store.agent_chat(agent_id).await.unwrap(),
                &[tools::test_echo()],
            ),
            |_| {},
            |_| {},
        )
        .await
        .unwrap();

        let entries = history(&store, agent_id).await;
        let MessageContent::ToolResult { content, .. } = &entries[2].content else {
            panic!("the rejected call must be persisted as its tool result");
        };
        assert!(
            content.contains("Tool arguments were rejected: parsing test echo arguments"),
            "got {content}"
        );
        assert_eq!(store.inference_count().await.unwrap(), 2);
    }

    fn call(id: &str, name: &str, arguments: String) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments,
        }
    }

    #[tokio::test]
    async fn the_last_call_of_a_reply_that_used_its_whole_output_allowance_is_not_run() {
        let (store, _db, agent_id) = test_store().await;
        let mut cut = response(
            Content::ToolCalls(vec![
                call("echo-1", "test_echo", test_echo_arguments("first")),
                call("echo-2", "test_echo", test_echo_arguments("second")),
            ]),
            "",
        );
        cut.usage.output_tokens = 64;
        let backend = ScriptedBackend::new([
            cut,
            response(
                Content::ToolCalls(vec![call(
                    "finish-1",
                    "test_finish",
                    test_echo_arguments("done"),
                )]),
                "",
            ),
        ]);
        let tools = [tools::test_echo(), tools::test_finish()];
        let limits = Limits {
            max_output_tokens: 64,
            ..Limits::default()
        };
        complete(
            &store,
            &backend,
            &Budget::new(limits),
            scripted_turn(store.agent_chat(agent_id).await.unwrap(), &tools),
            |_| {},
            |_| {},
        )
        .await
        .unwrap();

        let entries = history(&store, agent_id).await;
        let results: Vec<&str> = entries
            .iter()
            .filter_map(|entry| match &entry.content {
                MessageContent::ToolResult { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert!(results[0].contains("first"), "{results:?}");
        assert!(
            results[1].contains("reached its length limit") && !results[1].contains("second"),
            "{results:?}"
        );
    }

    #[tokio::test]
    async fn completed_terminal_tool_ends_the_turn_without_another_inference() {
        let (store, _db, agent_id) = test_store().await;
        let backend = ScriptedBackend::new([response(
            Content::ToolCalls(vec![call(
                "finish-1",
                "test_finish",
                test_echo_arguments("done"),
            )]),
            "",
        )]);
        let tools = [tools::test_finish()];
        complete(
            &store,
            &backend,
            &Budget::new(Limits::default()),
            scripted_turn(store.agent_chat(agent_id).await.unwrap(), &tools),
            |_| {},
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(store.inference_count().await.unwrap(), 1);
        let entries = history(&store, agent_id).await;
        let MessageContent::ToolResult { content, .. } = &entries.last().unwrap().content else {
            panic!("the terminal call's result must still be recorded");
        };
        assert!(content.contains("done"), "got {content}");
    }

    #[tokio::test]
    async fn a_turn_ending_in_a_terminal_call_becomes_due_for_compaction() {
        let (store, _db, agent_id) = test_store().await;
        let backend = ScriptedBackend::new([response(
            Content::ToolCalls(vec![call(
                "finish-1",
                "test_finish",
                test_echo_arguments("done"),
            )]),
            "",
        )]);
        let tools = [tools::test_finish()];
        let limits = Limits {
            compact_before_next_input_tokens: 1,
            ..Limits::default()
        };
        complete(
            &store,
            &backend,
            &Budget::new(limits),
            scripted_turn(store.agent_chat(agent_id).await.unwrap(), &tools),
            |_| {},
            |_| {},
        )
        .await
        .unwrap();

        assert!(store.pending_compaction(agent_id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn terminal_tool_after_succeeding_calls_ends_the_turn_in_one_response() {
        let (store, _db, agent_id) = test_store().await;
        let backend = ScriptedBackend::new([response(
            Content::ToolCalls(vec![
                call("echo-1", "test_echo", test_echo_arguments("first")),
                call("finish-1", "test_finish", test_echo_arguments("done")),
            ]),
            "",
        )]);
        let tools = [tools::test_echo(), tools::test_finish()];
        complete(
            &store,
            &backend,
            &Budget::new(Limits::default()),
            scripted_turn(store.agent_chat(agent_id).await.unwrap(), &tools),
            |_| {},
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(store.inference_count().await.unwrap(), 1);
        let entries = history(&store, agent_id).await;
        assert!(
            matches!(&entries[2].content, MessageContent::ToolResult { content, .. } if content.contains("first")),
            "the earlier call ran first"
        );
        assert!(
            matches!(&entries[3].content, MessageContent::ToolResult { content, .. } if content.contains("done")),
            "then the terminal call ended the turn"
        );
    }

    #[tokio::test]
    async fn terminal_tool_followed_by_another_call_is_rejected_and_the_turn_continues() {
        let (store, _db, agent_id) = test_store().await;
        let backend = ScriptedBackend::new([
            response(
                Content::ToolCalls(vec![
                    call("finish-1", "test_finish", test_echo_arguments("done")),
                    call("echo-1", "test_echo", test_echo_arguments("first")),
                ]),
                "",
            ),
            response(
                Content::ToolCalls(vec![call(
                    "finish-2",
                    "test_finish",
                    test_echo_arguments("done"),
                )]),
                "",
            ),
        ]);
        let tools = [tools::test_echo(), tools::test_finish()];
        complete(
            &store,
            &backend,
            &Budget::new(Limits::default()),
            scripted_turn(store.agent_chat(agent_id).await.unwrap(), &tools),
            |_| {},
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(store.inference_count().await.unwrap(), 2);
        let entries = history(&store, agent_id).await;
        let MessageContent::ToolResult { content, .. } = &entries[2].content else {
            panic!("the rejected terminal call must be answered");
        };
        assert!(content.contains("last call"), "got {content}");
        assert!(content.contains("followed by test_echo"), "got {content}");
    }

    #[tokio::test]
    async fn terminal_tool_after_a_rejected_call_does_not_end_the_turn() {
        let (store, _db, agent_id) = test_store().await;
        let backend = ScriptedBackend::new([
            response(
                Content::ToolCalls(vec![
                    call("echo-1", "test_echo", "{}".to_string()),
                    call("finish-1", "test_finish", test_echo_arguments("done")),
                ]),
                "",
            ),
            response(
                Content::ToolCalls(vec![call(
                    "finish-2",
                    "test_finish",
                    test_echo_arguments("done"),
                )]),
                "",
            ),
        ]);
        let tools = [tools::test_echo(), tools::test_finish()];
        complete(
            &store,
            &backend,
            &Budget::new(Limits::default()),
            scripted_turn(store.agent_chat(agent_id).await.unwrap(), &tools),
            |_| {},
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(store.inference_count().await.unwrap(), 2);
        let entries = history(&store, agent_id).await;
        let MessageContent::ToolResult { content, .. } = &entries[3].content else {
            panic!("the terminal call after a rejection must be answered");
        };
        assert!(
            content.contains("an earlier call in the response was rejected"),
            "got {content}"
        );
    }

    #[tokio::test]
    async fn rejected_terminal_tool_arguments_do_not_end_the_turn() {
        let (store, _db, agent_id) = test_store().await;
        let backend = ScriptedBackend::new([
            response(
                Content::ToolCalls(vec![call("finish-1", "test_finish", "{}".to_string())]),
                "",
            ),
            response(
                Content::ToolCalls(vec![call(
                    "finish-2",
                    "test_finish",
                    test_echo_arguments("done"),
                )]),
                "",
            ),
        ]);
        let tools = [tools::test_finish()];
        complete(
            &store,
            &backend,
            &Budget::new(Limits::default()),
            scripted_turn(store.agent_chat(agent_id).await.unwrap(), &tools),
            |_| {},
            |_| {},
        )
        .await
        .unwrap();

        assert_eq!(store.inference_count().await.unwrap(), 2);
    }

    #[tokio::test]
    async fn multiple_tool_results_keep_their_call_ids() {
        let (store, _db, agent_id) = test_store().await;
        let backend = ScriptedBackend::new([
            response(
                Content::ToolCalls(vec![
                    ToolCall {
                        id: "rook-echo".to_string(),
                        name: "test_echo".to_string(),
                        arguments: test_echo_arguments("Rook"),
                    },
                    ToolCall {
                        id: "mara-echo".to_string(),
                        name: "test_echo".to_string(),
                        arguments: test_echo_arguments("Mara"),
                    },
                ]),
                "",
            ),
            response(Content::Text("Both saves are resolved.".to_string()), ""),
        ]);
        complete(
            &store,
            &backend,
            &Budget::new(Limits::default()),
            scripted_turn(
                store.agent_chat(agent_id).await.unwrap(),
                &[tools::test_echo()],
            ),
            |_| {},
            |_| {},
        )
        .await
        .unwrap();

        let entries = history(&store, agent_id).await;
        let MessageContent::ToolResult {
            tool_call_id,
            content,
        } = &entries[2].content
        else {
            panic!("first tool result should be stored");
        };
        // Each result must remain paired with its own call rather than a
        // positional assumption.
        assert_eq!(tool_call_id, "rook-echo");
        assert!(content.contains("Rook"), "got {content}");
        let MessageContent::ToolResult {
            tool_call_id,
            content,
        } = &entries[3].content
        else {
            panic!("second tool result should be stored");
        };
        assert_eq!(tool_call_id, "mara-echo");
        assert!(content.contains("Mara"), "got {content}");
    }

    /// A delivery failure after a call's result already committed (design.md:
    /// "One awaited batch boundary covers tool execution, result persistence
    /// and result delivery") must not re-record that call as failed or leave
    /// its result unset. Deliveries run once every call of the batch has its
    /// result, so the sibling still runs, and the failure surfaces as the
    /// turn's failure.
    #[tokio::test]
    async fn a_delivery_failure_after_commit_does_not_undo_any_result() {
        let (store, _db, agent_id) = test_store().await;
        let delivers_then_fails = Tool::new(
            ToolDefinition {
                name: "delivers_then_fails".to_string(),
                description: "Completes its result, then fails delivering it.".to_string(),
                schema: serde_json::json!({"type": "object", "properties": {}}),
            },
            |_context| {
                Box::pin(async move {
                    Ok(tools::ToolOutcome::CompletedAfter {
                        content: "delivered".to_string(),
                        after_result: Box::pin(
                            async move { anyhow::bail!("delivery channel closed") },
                        ),
                    })
                }) as tools::ToolFuture
            },
        );
        let backend = ScriptedBackend::new([response(
            Content::ToolCalls(vec![
                ToolCall {
                    id: "first-call".to_string(),
                    name: "delivers_then_fails".to_string(),
                    arguments: "{}".to_string(),
                },
                ToolCall {
                    id: "second-call".to_string(),
                    name: "test_echo".to_string(),
                    arguments: test_echo_arguments("never reached"),
                },
            ]),
            "",
        )]);
        let error = complete(
            &store,
            &backend,
            &Budget::new(Limits::default()),
            scripted_turn(
                store.agent_chat(agent_id).await.unwrap(),
                &[delivers_then_fails, tools::test_echo()],
            ),
            |_| {},
            |_| {},
        )
        .await
        .expect_err("a delivery failure must surface as the turn's own error");
        assert!(
            format!("{error:#}").contains("delivery channel closed"),
            "{error:#}"
        );
        let (first_status, second_status): (String, String) = sqlx::query_as(
            "SELECT \
                (SELECT status FROM tool_execution WHERE ordinal = 0), \
                (SELECT status FROM tool_execution WHERE ordinal = 1)",
        )
        .fetch_one(&store.pool())
        .await
        .unwrap();
        assert_eq!(
            first_status, "completed",
            "the first call's own result committed before delivery failed and must stand"
        );
        assert_eq!(
            second_status, "completed",
            "deliveries wait for the whole batch, so the sibling ran before the delivery failed"
        );
    }

    /// A system failure aborts the turn, but history must still show the
    /// agent exactly what happened: the real error as the failed call's
    /// result, and the calls that never ran as not executed.
    #[tokio::test]
    async fn a_failing_call_leaves_its_error_and_unrun_siblings_in_history() {
        let (store, _db, agent_id) = test_store().await;
        let explodes = Tool::new(
            ToolDefinition {
                name: "explodes".to_string(),
                description: "Always fails.".to_string(),
                schema: serde_json::json!({"type": "object", "properties": {}}),
            },
            |_context| Box::pin(async move { anyhow::bail!("disk full") }) as tools::ToolFuture,
        );
        let backend = ScriptedBackend::new([response(
            Content::ToolCalls(vec![
                ToolCall {
                    id: "boom".to_string(),
                    name: "explodes".to_string(),
                    arguments: "{}".to_string(),
                },
                ToolCall {
                    id: "after".to_string(),
                    name: "test_echo".to_string(),
                    arguments: test_echo_arguments("never reached"),
                },
            ]),
            "",
        )]);
        let error = complete(
            &store,
            &backend,
            &Budget::new(Limits::default()),
            scripted_turn(
                store.agent_chat(agent_id).await.unwrap(),
                &[explodes, tools::test_echo()],
            ),
            |_| {},
            |_| {},
        )
        .await
        .expect_err("a failing tool must fail the turn");
        assert!(format!("{error:#}").contains("disk full"), "{error:#}");

        let entries = history(&store, agent_id).await;
        let results: Vec<(&str, &str)> = entries
            .iter()
            .filter_map(|entry| match &entry.content {
                MessageContent::ToolResult {
                    tool_call_id,
                    content,
                } => Some((tool_call_id.as_str(), content.as_str())),
                _ => None,
            })
            .collect();
        assert!(
            matches!(results.as_slice(), [("boom", failed), ("after", skipped)]
                if failed.contains("disk full") && skipped.starts_with("Not executed")),
            "every call needs a result before the next inference: {results:?}"
        );
    }

    /// A model that keeps calling a tool must be stopped by the budget rather
    /// than looping forever.
    #[tokio::test]
    async fn a_model_that_never_settles_is_stopped_by_the_chat_limit() {
        let (store, _db, agent_id) = test_store().await;
        let limits = Limits {
            max_concurrent_inferences: 4,
            max_inferences_per_chat: 3,
            max_inferences_total: 64,
            max_context_tokens: 33_792,
            max_output_tokens: 1_024,
            compact_before_next_input_tokens: 32_768,
            keep_raw_messages: 32,
            merge_chat_messages: 64,
            presence_departure_seconds: 60,
        };
        let repeat = || {
            response(
                Content::ToolCalls(vec![ToolCall {
                    id: "again".to_string(),
                    name: "test_echo".to_string(),
                    arguments: test_echo_arguments("Rook"),
                }]),
                "",
            )
        };
        let backend = ScriptedBackend::new([repeat(), repeat(), repeat(), repeat(), repeat()]);
        let budget = Budget::new(limits);
        let error = complete(
            &store,
            &backend,
            &budget,
            scripted_turn(
                store.agent_chat(agent_id).await.unwrap(),
                &[tools::test_echo()],
            ),
            |_| {},
            |_| {},
        )
        .await
        .expect_err("an endless tool loop must be stopped");

        let message = format!("{error:#}");
        assert!(message.contains("max_inferences_per_chat"), "got {message}");
        assert_eq!(
            budget.spent(),
            limits.max_inferences_per_chat,
            "the loop must stop at the limit, not after it"
        );
    }

    /// The total bound is shared across agents, so a chat that stays under its
    /// own limit still stops once the whole action has spent its budget.
    #[tokio::test]
    async fn the_total_limit_stops_a_chat_that_is_within_its_own_limit() {
        let (store, _db, agent_id) = test_store().await;
        let budget = Budget::new(Limits {
            max_concurrent_inferences: 4,
            max_inferences_per_chat: 100,
            max_inferences_total: 2,
            max_context_tokens: 33_792,
            max_output_tokens: 1_024,
            compact_before_next_input_tokens: 32_768,
            keep_raw_messages: 32,
            merge_chat_messages: 64,
            presence_departure_seconds: 60,
        });
        let repeat = || {
            response(
                Content::ToolCalls(vec![ToolCall {
                    id: "again".to_string(),
                    name: "test_echo".to_string(),
                    arguments: test_echo_arguments("Rook"),
                }]),
                "",
            )
        };
        let backend = ScriptedBackend::new([repeat(), repeat(), repeat(), repeat()]);
        let error = complete(
            &store,
            &backend,
            &budget,
            scripted_turn(
                store.agent_chat(agent_id).await.unwrap(),
                &[tools::test_echo()],
            ),
            |_| {},
            |_| {},
        )
        .await
        .expect_err("the shared budget must stop the action");

        let message = format!("{error:#}");
        assert!(message.contains("max_inferences_total"), "got {message}");
    }

    #[test]
    fn nested_calls_share_one_budget() {
        let budget = Budget::new(Limits::default());
        let nested = budget.clone();
        budget.spend(0).unwrap();
        nested.spend(0).unwrap();
        assert_eq!(budget.spent(), 2);
    }

    #[test]
    fn call_context_rejects_an_agent_already_on_the_call_stack() {
        let call = CallContext::root(Some(12));
        let active = call.enter(4).unwrap();
        let error = match call.child(99).enter(4) {
            Ok(_) => panic!("an agent must not recursively invoke itself"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("recursively call itself"));
        drop(active);
        call.child(99)
            .enter(4)
            .expect("the agent is callable again after its prior turn ends");
    }

    /// Every real exit path (Agent turnGuard::settle) explicitly
    /// finishes the guard before it drops. If a future edit adds a return
    /// path that skips that, this must fail the build/test that exercises
    /// it rather than silently self-heal at runtime - see Agent turnGuard's
    /// Drop impl.
    #[tokio::test]
    #[should_panic(expected = "dropped without an explicit outcome")]
    async fn agent_turn_guard_panics_in_debug_if_dropped_unfinished() {
        let (store, _db, agent_id) = test_store().await;
        let guard = AgentTurnGuard::start(
            &store,
            None,
            store.agent_chat(agent_id).await.unwrap(),
            None,
        )
        .await
        .unwrap();
        drop(guard);
    }

    /// A merge source chat whose own uncovered messages exceed
    /// `merge_chat_messages` must be compacted before the merge commits;
    /// one that stays under the threshold must be left alone (design.md:
    /// "each incoming chat's unique suffix is eligible for compaction if
    /// its raw-message count exceeds merge_chat_messages").
    #[tokio::test]
    async fn compact_merge_sources_compacts_only_chats_over_the_threshold() {
        let TestWorld {
            db: _db,
            store,
            installed,
            ..
        } = TestWorld::hut("agent-test", "warden@example.test", "Warden").await;
        let original_interaction_group_id = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let toma_id: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
            .fetch_one(&store.pool())
            .await
            .unwrap();

        // Split the player off from Toma so each side gets its own chat:
        // the player's side is seeded with raw messages (over threshold),
        // Toma's stays empty (under threshold).
        let split_trigger = store
            .begin_chat_turn(installed.world_id, "split")
            .await
            .unwrap();
        let gm_history = store
            .interaction_group_chat(original_interaction_group_id)
            .await
            .unwrap();
        let split_agent_turn = store
            .start_agent_turn(
                Some(split_trigger.id),
                store.chat(gm_history.chat_id()).await.unwrap(),
                None,
                None,
            )
            .await
            .unwrap();
        let split_inference = store
            .start_inference(crate::store::InferenceInput {
                agent_id: gm_history.agent_id(),
                chat_turn_id: Some(split_trigger.id),
                agent_turn_id: split_agent_turn,
                prompt_parts: &[],
                request: &crate::llm::Request {
                    messages: vec![Message::text(crate::llm::Role::User, "split")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test-model",
            })
            .await
            .unwrap();
        let executions = store
            .create_tool_executions(split_inference, 1)
            .await
            .unwrap();
        let changes = store
            .resolve_membership_changes(
                split_inference,
                vec![(
                    "split-1".to_string(),
                    executions[0],
                    tools::MembershipChange {
                        interaction_group_id: original_interaction_group_id,
                        target_interaction_group_id: None,
                        split: tools::SplitInteractionGroup {
                            character_ids: vec![toma_id],
                            current_name: "player side".into(),
                            target_name: "Toma side".into(),
                            continue_with_character_id: Some(installed.member.character_id),
                        },
                    },
                )],
            )
            .await
            .unwrap();

        let mut accepted = crate::store::AcceptedInteractionGroupChanges::default();
        store
            .record_membership_proposals(&mut accepted, changes)
            .await
            .unwrap();
        store
            .apply_accepted_membership(
                accepted,
                installed.world_id,
                Limits::default().presence_departure_seconds,
            )
            .await
            .unwrap();

        let over_interaction_group_id = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let under_interaction_group_id =
            store.character_interaction_group_id(toma_id).await.unwrap();
        let over_history = store
            .interaction_group_chat(over_interaction_group_id)
            .await
            .unwrap();
        let under_history = store
            .interaction_group_chat(under_interaction_group_id)
            .await
            .unwrap();

        // Seed the player's side with two raw messages - over a
        // merge_chat_messages threshold of 1; Toma's side stays empty.
        for text in ["The room creaks.", "A shadow moves."] {
            let trigger = store
                .begin_chat_turn(installed.world_id, "seed")
                .await
                .unwrap();
            let agent_turn = store
                .start_agent_turn(
                    Some(trigger.id),
                    store.chat(over_history.chat_id()).await.unwrap(),
                    None,
                    None,
                )
                .await
                .unwrap();
            let inference = store
                .start_inference(crate::store::InferenceInput {
                    agent_id: over_history.agent_id(),
                    chat_turn_id: Some(trigger.id),
                    agent_turn_id: agent_turn,
                    prompt_parts: &[],
                    request: &crate::llm::Request {
                        messages: vec![Message::text(crate::llm::Role::User, "narrate")],
                        tools: Vec::new(),
                        sampling: Sampling::default(),
                    },
                    model: "test-model",
                })
                .await
                .unwrap();
            store
                .finish_chat_inference(
                    inference,
                    over_history.agent_id(),
                    crate::store::InferenceOutcome::Response(response(
                        Content::Text(text.into()),
                        "",
                    )),
                    1,
                    crate::store::CompactionPolicy {
                        chat_turn_id: Some(trigger.id),
                        compact_before_next_input_tokens: usize::MAX,
                        sampling: &Sampling::default(),
                        model: "test-model",
                        ending_tools: &[],
                    },
                )
                .await
                .unwrap();
        }

        let limits = Limits {
            merge_chat_messages: 1,
            ..Limits::default()
        };
        // A plain ScriptedBackend's before_agent is a no-op (only
        // ScheduledBackend actually resolves a pending job) - the same
        // wrapping real production code always uses, so the enqueued merge
        // compaction is actually run rather than silently left pending.
        let inner = ScriptedBackend::new([response(
            Content::Text("Earlier: the room and the shadow.".into()),
            "",
        )]);
        let scheduler = crate::inference::InferenceScheduler::new(inner, limits).unwrap();
        let backend = scheduler.foreground();
        let turn = AgentTurn {
            events: tokio::sync::broadcast::channel(256).0,
            chat: store
                .interaction_group_chat(over_interaction_group_id)
                .await
                .unwrap(),
            static_messages: &[],
            dynamic_context: DynamicContext::Fixed(&[]),
            tools: &[],
            terminal_reminder: None,
            sampling: Sampling::default(),
            model: "test-model",
            perceiver: None,
        };
        let merge_agent_turn = store
            .start_agent_turn(
                Some(split_trigger.id),
                store.chat(over_history.chat_id()).await.unwrap(),
                None,
                None,
            )
            .await
            .unwrap();
        let merge_inference = store
            .start_inference(crate::store::InferenceInput {
                agent_id: over_history.agent_id(),
                chat_turn_id: Some(split_trigger.id),
                agent_turn_id: merge_agent_turn,
                prompt_parts: &[],
                request: &crate::llm::Request {
                    messages: vec![Message::text(crate::llm::Role::User, "merge")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "test-model",
            })
            .await
            .unwrap();
        let merge_executions = store
            .create_tool_executions(merge_inference, 1)
            .await
            .unwrap();
        let changes = vec![(
            "merge-1".to_string(),
            merge_executions[0],
            tools::MembershipChange {
                interaction_group_id: over_interaction_group_id,
                target_interaction_group_id: Some(under_interaction_group_id),
                split: tools::SplitInteractionGroup {
                    character_ids: vec![installed.member.character_id],
                    current_name: "merged".into(),
                    target_name: "merged".into(),
                    continue_with_character_id: None,
                },
            },
        )];
        let changes = store
            .resolve_membership_changes(merge_inference, changes)
            .await
            .unwrap();
        let mut accepted = crate::store::AcceptedInteractionGroupChanges::default();
        store
            .record_membership_proposals(&mut accepted, changes)
            .await
            .unwrap();
        compact_merge_sources(&store, &backend, accepted.joined_chats(), limits, &turn)
            .await
            .unwrap();

        assert!(
            store
                .latest_summary_for_chat(over_history.chat_id())
                .await
                .unwrap()
                .is_some(),
            "the over-threshold source chat must be compacted before the merge commits"
        );
        assert!(
            store
                .latest_summary_for_chat(under_history.chat_id())
                .await
                .unwrap()
                .is_none(),
            "an empty chat has nothing eligible and must be left untouched"
        );
    }
}
