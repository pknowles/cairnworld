//! NPC response steps (design.md's NPC speech and responses). The world
//! worker runs one finite step at a time between foreground events: collect one
//! NPC's decision, select the winners, or take their words to the GM. Each step
//! shares the discussion's budget and either completes whole or fails the
//! discussion visibly.

use std::sync::Arc;

use anyhow::{Context, Result, ensure};

use super::{Budget, CallContext, Game};
use crate::{
    context::{self, RecordedCompletion},
    inspection::DevEvent,
    llm::{Backend, Message, Role, ToolCall},
    prompts,
    store::{AgentChat, Decision, NpcResponseStep, ResponseCollection, with_eagerness},
    world::{ChatChange, World},
};

/// How many times an NPC asked what to do may call `do_nothing` before its turn fails.
const MAX_REFUSALS: u32 = 3;

impl<B> Game<B>
where
    B: Backend + Send + Sync + 'static,
{
    /// Run one finite step of NPC work. A failure is recorded on the
    /// discussion, announced to the players it concerns and logged; it is
    /// never retried, and the world stays usable.
    pub(super) async fn run_npc_step_logged(
        self: &Arc<Self>,
        world: &Arc<World>,
        step: NpcResponseStep,
    ) {
        let collection = *step.collection();
        let result = match step {
            NpcResponseStep::Refresh(collection) => {
                self.store.recollect_responses(&collection).await
            }
            NpcResponseStep::Select(collection) => {
                self.store.select_winning_responses(&collection).await
            }
            NpcResponseStep::Decide {
                collection,
                character_id,
            } => self.decide(world, collection, character_id).await,
            NpcResponseStep::Execute(collection) => {
                self.execute_selected_response(world, collection).await
            }
        };
        let Err(error) = result else { return };
        let message = format!("{error:#}");
        // A turn that failed must not come round again at the same time.
        if let Err(failure) = self.store.end_failed_npc_turns(&collection).await {
            tracing::error!(world_id = world.id, error = %format!("{failure:#}"), "ending the turn of an NPC whose turn failed");
        }
        tracing::error!(world_id = world.id, collection_id = collection.id, interaction_group_id = collection.interaction_group_id, error = %message, "NPC step failed");
        // A step that failed before it had a chat turn of its own (or whose
        // own failure could not be recorded) must still stop the discussion,
        // or the same step would run again.
        match self
            .store
            .ensure_discussion_failed(&collection, &message)
            .await
        {
            Ok(Some(chat_turn_id)) => {
                let _no_live_viewers = world.broadcasts.send(ChatChange::Failed { chat_turn_id });
            }
            Ok(None) => {}
            Err(failure) => {
                tracing::error!(world_id = world.id, error = %format!("{failure:#}"), "recording a failed NPC discussion")
            }
        }
    }

    async fn decide(
        self: &Arc<Self>,
        world: &Arc<World>,
        collection: ResponseCollection,
        character_id: i64,
    ) -> Result<()> {
        let claim = self
            .store
            .claim_npc_decision(&collection, character_id)
            .await?;
        let budget = Budget::restore(
            self.limits,
            self.store
                .discussion_spent(collection.root_chat_turn_id)
                .await?,
        );
        let mut inference_id = None;
        let result: Result<()> = async {
            budget.spend(0).context("the discussion's budget")?;
            // The last thing the NPC reads before it chooses: a question about what it
            // heard, or what it would like to do.
            let npc_prompts = &prompts::current()?.npc;
            let before_deciding = if claim.unprompted {
                &npc_prompts.what_to_do
            } else {
                &npc_prompts.before_deciding
            };
            self.store
                .append_instruction(
                    claim.chat,
                    &Message::text(Role::User, before_deciding),
                    claim.chat_turn_id,
                )
                .await?;
            // do_nothing answers an event; asked what to do, the NPC must act or pass time.
            // The refusal is the call's result and the NPC is asked again.
            let mut refusals = 0;
            let (decision_inference, call, decision) = loop {
                let (inference, call, decision) = self
                    .ask_npc(
                        world,
                        claim.chat,
                        (claim.chat_turn_id, claim.agent_turn_id),
                        character_id,
                        &mut inference_id,
                    )
                    .await?;
                if !(claim.unprompted && matches!(decision, Decision::Nothing)) {
                    break (inference, call, decision);
                }
                refusals += 1;
                ensure!(
                    refusals < MAX_REFUSALS,
                    "the NPC called do_nothing {refusals} times when asked what to do"
                );
                self.store
                    .reject_npc_decision(&claim, inference, &call, &npc_prompts.cannot_do_nothing)
                    .await?;
            };
            self.store
                .finish_npc_decision(
                    &claim,
                    decision_inference,
                    &call,
                    decision_result(&decision),
                    budget.spent(),
                )
                .await
        }
        .await;
        self.finish_npc_step(
            world,
            (claim.root_chat_turn_id, claim.chat_turn_id),
            Some((claim.agent_turn_id, inference_id)),
            result,
        )
        .await
    }

    /// Ask an NPC for one decision from its own history: exactly one
    /// `do_nothing`, `end_turn` or action. `end_turn` takes effect here, once, as the
    /// decision is made; an action is only proposed. `inference_id` is set as soon as the
    /// model has answered, so a caller can close a call that then fails.
    pub(super) async fn ask_npc(
        self: &Arc<Self>,
        world: &Arc<World>,
        chat: AgentChat,
        (chat_turn_id, agent_turn_id): (i64, i64),
        character_id: i64,
        inference_id: &mut Option<i64>,
    ) -> Result<(i64, ToolCall, Decision)> {
        self.backend
            .before_agent(&self.store, chat, &world.events)
            .await
            .context("waiting for earlier deferred work for this NPC")?;
        let scene = serde_json::to_string(&self.store.npc_scene(character_id).await?)
            .context("serializing the NPC's scene")?;
        let prompts = prompts::current()?;
        let facts = prompts::fill(&prompts.npc.situation, &[("scene", &scene)])?;
        let kinds = super::action_kinds()?;
        let busy = self.store.is_busy(character_id).await?;
        let tools = decision_tools(&prompts, &kinds, busy)?;
        let completion = context::complete_recorded(
            &self.store,
            &self.backend,
            RecordedCompletion {
                events: world.events.clone(),
                chat,
                chat_turn_id: Some(chat_turn_id),
                agent_turn_id,
                static_messages: &[Message::text(Role::System, &prompts.npc.role)],
                dynamic_context: &[facts.as_str()],
                tools: &tools,
                ending_tools: &[],
                sampling: self.sampling.clone(),
                model: &self.model,
                compact_before_next_input_tokens: self.limits.compact_before_next_input_tokens,
                perceiver: None,
            },
            |_| {},
        )
        .await
        .context("running the NPC's decision inference")?;
        *inference_id = Some(completion.inference_id);
        let (call, decision) = Decision::parse(&completion.response.content)?;
        check_offered(&call, &decision, &tools, &kinds)?;
        if matches!(decision, Decision::EndTurn) {
            self.store.end_turn(character_id).await?;
        }
        Ok((completion.inference_id, call, decision))
    }

    /// Publish the step's outcome: a failure is recorded on the discussion
    /// (ending the step's own records, including an `unfinished` decision
    /// agent turn) and announced to the players it concerns.
    async fn finish_npc_step(
        &self,
        world: &World,
        (root, chat_turn_id): (i64, i64),
        unfinished: Option<(i64, Option<i64>)>,
        result: Result<()>,
    ) -> Result<()> {
        match result {
            Ok(()) => {
                world.publish(DevEvent::Changed {
                    chat_turn_id: Some(chat_turn_id),
                    inference_id: None,
                });
                let _no_live_viewers = world.broadcasts.send(ChatChange::Entries);
                Ok(())
            }
            Err(error) => {
                let message = format!("{error:#}");
                self.store
                    .fail_npc_discussion(root, chat_turn_id, unfinished, &message)
                    .await
                    .with_context(|| format!("also failed to record the failure: {message}"))?;
                let _no_live_viewers = world.broadcasts.send(ChatChange::Failed { chat_turn_id });
                Err(error)
            }
        }
    }

    async fn execute_selected_response(
        self: &Arc<Self>,
        world: &Arc<World>,
        collection: ResponseCollection,
    ) -> Result<()> {
        let claim = self.store.claim_npc_execution(&collection).await?;
        let budget = Budget::restore(
            self.limits,
            self.store
                .discussion_spent(collection.root_chat_turn_id)
                .await?,
        );
        let result = async {
            let narration = self
                .arbitrate(
                    claim.pending.clone(),
                    budget.clone(),
                    CallContext::root(Some(claim.chat_turn_id)),
                    claim
                        .tied
                        .then_some(prompts::current()?.gm.tied_note.as_str()),
                )
                .await?;
            // Nothing to deliver while the GM waits for players it asked.
            if let Some(narration) = narration {
                self.deliver_narration(collection.world_id, &narration)
                    .await?;
            }
            self.store
                .finish_npc_execution(&claim, budget.spent())
                .await
        }
        .await;
        self.finish_npc_step(
            world,
            (claim.root_chat_turn_id, claim.chat_turn_id),
            None,
            result,
        )
        .await
    }
}

/// What an NPC is told once its decision is recorded.
/// What an NPC decides with: `do_nothing`, `end_turn` and the actions it may take.
fn decision_tools(
    prompts: &prompts::Prompts,
    kinds: &[super::ActionKind],
    busy: bool,
) -> Result<Vec<crate::llm::ToolDefinition>> {
    let mut tools = vec![
        prompts
            .npc
            .tools
            .tool("do_nothing", prompts::no_arguments())?,
        prompts
            .shared_tools
            .tool("end_turn", prompts::no_arguments())?,
    ];
    tools.extend(offered_actions(kinds, busy, &prompts.npc.eagerness));
    Ok(tools)
}

/// The decision must be a tool the NPC was offered, and an action must be valid.
fn check_offered(
    call: &ToolCall,
    decision: &Decision,
    tools: &[crate::llm::ToolDefinition],
    kinds: &[super::ActionKind],
) -> Result<()> {
    ensure!(
        tools.iter().any(|tool| tool.name == call.name),
        "the NPC called `{}`, which it was not offered",
        call.name
    );
    if let Decision::Propose(proposal) = decision {
        let kind = kinds
            .iter()
            .find(|kind| kind.definition.name == proposal.tool)
            .with_context(|| format!("`{}` is not an action", proposal.tool))?;
        (kind.validate)(&proposal.arguments)?;
    }
    Ok(())
}

/// The actions an NPC is offered, each with its eagerness. A busy NPC can only speak or ask the
/// GM, so it is not offered what it would be refused.
fn offered_actions(
    kinds: &[super::ActionKind],
    busy: bool,
    eagerness: &str,
) -> Vec<crate::llm::ToolDefinition> {
    kinds
        .iter()
        .filter(|kind| !busy || matches!(kind.definition.name.as_str(), "speak" | "ask_gm"))
        .map(|kind| {
            let mut definition = kind.definition.clone();
            definition.schema = with_eagerness(definition.schema, eagerness);
            definition
        })
        .collect()
}

pub(super) fn decision_result(decision: &Decision) -> &'static str {
    match decision {
        Decision::Nothing => "You stay silent.",
        Decision::EndTurn => super::TURN_ENDED,
        Decision::Propose(_) => {
            "Your words are recorded. They are said only if the GM allows it and nobody wants to act more."
        }
    }
}
