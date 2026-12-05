use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI64, Ordering},
};

mod activity;
mod arbitration;
mod chat_turn;
mod generation;
mod narration;
mod npc;
mod object_tools;
mod rules;
mod worker;

use arbitration::{ArbitrationRequest, GmEvent};
use chat_turn::ChatTurn;
use narration::{NarrationScope, NarrationTools, PresentedActions};

use anyhow::{Context, Result, ensure};
use schemars::{JsonSchema, schema_for};
use serde::Deserialize;
use tokio::{
    sync::{broadcast, oneshot, watch},
    task::JoinSet,
};

use crate::{
    agent::{self, Budget, CallContext},
    inference::ScheduledBackend,
    llm::{Backend, Content, Message, Response, Role, Sampling, ToolDefinition},
    prompts,
    settings::{GameSettings, Limits},
    store::{
        AFK_AFTER_MISSES, DescribedArguments, GmScene, Narration, NarrationText, PendingAction,
        PlayerAgent, PresenceNarration, SpeakAction, Store,
    },
    tools::{Tool, ToolFuture, ToolOutcome, reject, rejection},
    world::{ChatChange, OpeningState, World, WorldEvent, Worlds},
};

/// The one game service that a browser event will invoke. It derives the player
/// history from a previously authenticated membership; no tool accepts a
/// client-selected agent or character id.
pub struct Game<B> {
    store: Store,
    backend: ScheduledBackend<B>,
    limits: Limits,
    model: String,
    sampling: Sampling,
    rules: GameSettings,
    worlds: Worlds,
    /// One worker per world, each returning its world id. Dropping the set
    /// aborts them: the last resort for abnormal teardown, since `shutdown`
    /// joins them first.
    tasks: Mutex<JoinSet<i64>>,
    /// Becomes true once and stays true. World workers close their input
    /// queue on seeing it, which is the single admission boundary for
    /// browser input (and future MCP callers): a request is either already
    /// queued, and so drained, or rejected as stopping.
    stopping: watch::Sender<bool>,
    /// Process-local, never restored after restart (design.md's Membership
    /// and presence: "Live connection IDs are process-local").
    next_connection_id: AtomicI64,
}

/// What a character is told once it has ended its ten-second turn, player or NPC.
const TURN_ENDED: &str = "Your turn is over.";

/// What a player's character can do on their next turn.
#[derive(Clone, Copy, PartialEq)]
enum PlayerInterface {
    Creating,
    Acting,
    /// The GM asked whether they intervene in this action and awaits their answer.
    Replying {
        action_id: i64,
    },
}

/// A turn failed and its chat turn recorded the error, which player chat
/// delivers from storage. Attached as context so a caller that would otherwise
/// report the error itself can tell it is already delivered.
#[derive(Debug)]
pub struct FailedTurn {
    pub chat_turn_id: i64,
}

impl std::fmt::Display for FailedTurn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "turn {} failed", self.chat_turn_id)
    }
}

/// Everything a player-facing action tool needs to submit one action to its
/// location GM. The tool owns this agent turn scope until a model calls it.
/// A character action as a model sees it: the tool and the check of its
/// arguments. Players and NPCs are offered the same actions, so a character
/// has one set of verbs whoever controls it.
struct ActionKind {
    definition: ToolDefinition,
    validate: fn(&str) -> Result<()>,
}

/// The actions any character can take, in the order they are offered. Speech
/// comes first: offered after `attempt`, models spoke through `attempt` (kind
/// `ask`, or a kind that does not exist) in about one decision in ten, and not
/// once when speech was first (experiments/0008-attempt-misuse.md).
fn action_kinds() -> Result<Vec<ActionKind>> {
    let prompts = prompts::current()?;
    Ok(vec![
        ActionKind {
            definition: prompts.shared_tools.tool(
                "speak",
                serde_json::to_value(schema_for!(SpeakAction))
                    .expect("speak action schema should serialize"),
            )?,
            validate: validate_speak_action,
        },
        ActionKind {
            definition: prompts.player.tools.tool(
                "ask_gm",
                serde_json::to_value(schema_for!(AskGmAction))
                    .expect("ask_gm action schema should serialize"),
            )?,
            validate: validate_ask_gm_action,
        },
        ActionKind {
            definition: prompts.player.tools.tool(
                "attempt",
                serde_json::to_value(schema_for!(AttemptAction))
                    .expect("attempt action schema should serialize"),
            )?,
            validate: validate_attempt_action,
        },
        ActionKind {
            definition: prompts.player.tools.tool(
                "take",
                serde_json::to_value(schema_for!(TakeAction))
                    .expect("take action schema should serialize"),
            )?,
            validate: validate_take_action,
        },
        ActionKind {
            definition: prompts.player.tools.tool(
                "wait",
                serde_json::to_value(schema_for!(WaitAction))
                    .expect("wait action schema should serialize"),
            )?,
            validate: validate_wait_action,
        },
    ])
}

struct PlayerActionTool {
    member: PlayerAgent,
    chat_turn_id: i64,
    definition: ToolDefinition,
    validate: fn(&str) -> Result<()>,
    budget: Budget,
    call: CallContext,
}

impl<B> Game<B>
where
    B: Backend + Send + Sync + 'static,
{
    /// A game with the default rules of play.
    #[cfg(test)]
    pub fn new(
        store: Store,
        worlds: Worlds,
        backend: ScheduledBackend<B>,
        limits: Limits,
        model: String,
        sampling: Sampling,
    ) -> Arc<Self> {
        Self::with_rules(
            store,
            worlds,
            backend,
            limits,
            model,
            sampling,
            GameSettings::default(),
        )
    }

    /// As `new`, with the rules of play configured for this deployment.
    pub fn with_rules(
        store: Store,
        worlds: Worlds,
        backend: ScheduledBackend<B>,
        limits: Limits,
        model: String,
        sampling: Sampling,
        rules: GameSettings,
    ) -> Arc<Self> {
        let game = Arc::new(Self {
            store,
            backend,
            limits,
            model,
            sampling,
            rules,
            worlds,
            tasks: Mutex::new(JoinSet::new()),
            stopping: watch::channel(false).0,
            next_connection_id: AtomicI64::new(1),
        });
        for world in game.worlds.read().expect("worlds lock poisoned").values() {
            game.start_world(Arc::clone(world));
        }
        game
    }

    pub fn start_world(self: &Arc<Self>, world: Arc<World>) {
        self.tasks
            .lock()
            .expect("world tasks lock poisoned")
            .spawn(Self::process_world(
                Arc::downgrade(self),
                world,
                self.stopping.subscribe(),
            ));
    }

    /// Routine shutdown (design.md's Server shutdown and crashes): close
    /// admission, then wait for every accepted turn - queued, active, nested
    /// calls and delivery - and every admitted deferred job. Independent
    /// automatic work (presence narration, new compactions) is not started;
    /// its durable obligations stay pending for the next startup. There is no
    /// timeout: forcing the process to stop is a crash, handled at startup.
    pub async fn shutdown(&self) -> Result<()> {
        self.stopping.send_replace(true);
        self.backend.stop_independent_work();
        let mut workers =
            std::mem::take(&mut *self.tasks.lock().expect("world tasks lock poisoned"));
        let mut waiting = Vec::new();
        for world in self.worlds.read().expect("worlds lock poisoned").values() {
            waiting.push(world.id);
        }
        waiting.sort_unstable();
        tracing::info!(worlds = ?waiting, "shutting down: finishing accepted turns");
        // One world's failure must not abort the others' accepted turns, so
        // keep draining and report every failure afterwards.
        let mut failures = Vec::new();
        while let Some(stopped) = workers.join_next().await {
            match stopped {
                Ok(world_id) => {
                    waiting.retain(|id| *id != world_id);
                    tracing::info!(world_id, remaining = ?waiting, "world finished its accepted turns");
                }
                Err(error) => failures.push(
                    anyhow::Error::new(error).context("world worker failed while shutting down"),
                ),
            }
        }
        tracing::info!("shutting down: finishing admitted deferred jobs");
        failures.extend(self.backend.finish_deferred_jobs().await.err());
        match failures.len() {
            0 => Ok(()),
            1 => Err(failures.remove(0)),
            count => Err(anyhow::anyhow!(
                "{count} failures while shutting down:
{}",
                failures
                    .iter()
                    .map(|failure| format!("{failure:#}"))
                    .collect::<Vec<_>>()
                    .join(
                        "
"
                    )
            )),
        }
    }

    fn world(&self, id: i64) -> Result<Arc<World>> {
        World::get(&self.worlds, id)
    }

    /// Interrupt: raise this player's hand in their interaction group. NPC steps stop
    /// starting there until the player sends, says Never mind or leaves.
    /// Nothing running is cancelled.
    pub async fn interrupt(&self, member: &PlayerAgent) -> Result<()> {
        ensure!(
            !*self.stopping.borrow(),
            "world {} is no longer accepting input because the server is stopping",
            member.world_id
        );
        let world = self.world(member.world_id)?;
        let interaction_group_id = self
            .store
            .character_interaction_group_id(member.character_id)
            .await?;
        world.raise_hand(interaction_group_id, member.character_id);
        Ok(())
    }

    /// Never mind: lower this player's hand. It runs no inference, and without
    /// a raised hand it does nothing.
    pub fn never_mind(&self, member: &PlayerAgent) -> Result<()> {
        self.world(member.world_id)?.lower_hand(member.character_id);
        Ok(())
    }

    /// Whether this player's hand is up in their current interaction group.
    pub async fn hand_raised(&self, member: &PlayerAgent) -> Result<bool> {
        let interaction_group_id = self
            .store
            .character_interaction_group_id(member.character_id)
            .await?;
        Ok(self
            .world(member.world_id)?
            .hand_raised(interaction_group_id, member.character_id))
    }

    /// Wakes whenever any hand in this world goes up or down.
    pub fn hands_changed(&self, member: &PlayerAgent) -> Result<watch::Receiver<u64>> {
        Ok(self.world(member.world_id)?.hands_changed())
    }

    /// Queue a player's message and wait for the turn's result.
    #[cfg(test)]
    pub async fn player_message(
        self: &Arc<Self>,
        member: PlayerAgent,
        text: &str,
    ) -> Result<Response> {
        self.queue_player_message(member, text)
            .await?
            .await
            .context("world stopped processing player message")?
    }

    /// Queue a player message behind all earlier events in this world, returning
    /// where the turn's result will arrive. From here the worker owns the turn: a caller that
    /// stops waiting, such as a closed browser connection, cancels nothing.
    pub async fn queue_player_message(
        self: &Arc<Self>,
        member: PlayerAgent,
        text: &str,
    ) -> Result<oneshot::Receiver<Result<Response>>> {
        let world = self.world(member.world_id)?;
        let (reply, receive) = oneshot::channel();
        // The message is queued first and the hands lowered after, so NPC work
        // cannot overtake it.
        ensure!(
            !*self.stopping.borrow(),
            "world {} is no longer accepting input because the server is stopping",
            world.id
        );
        self.ensure_world_ready(world.id).await?;
        let permit = world
            .sender
            .reserve()
            .await
            .with_context(|| format!("world {} is not accepting input", world.id))
            .context("queueing player message")?;
        let sender = member.character_id;
        permit.send(WorldEvent::PlayerMessage {
            member,
            text: text.to_string(),
            reply,
        });
        // Only the sender's own hand comes down; another player's stays up so
        // they can finish typing.
        world.lower_hand(sender);
        Ok(receive)
    }

    /// Queue opening a world behind all earlier events in that world.
    pub async fn enter(self: &Arc<Self>, member: PlayerAgent) -> Result<Option<Response>> {
        let world = self.world(member.world_id)?;
        let (reply, receive) = oneshot::channel();
        self.admit(&world, WorldEvent::Enter { member, reply })
            .await
            .context("queueing world entry")?;
        receive
            .await
            .context("world stopped processing world entry")?
    }

    /// Players can open a world that is still being created, but nothing they do
    /// reaches it until it is ready.
    async fn ensure_world_ready(&self, world_id: i64) -> Result<()> {
        ensure!(
            self.world_is_ready(world_id).await?,
            "world {world_id} is still being created"
        );
        Ok(())
    }

    pub async fn world_is_ready(&self, world_id: i64) -> Result<bool> {
        self.store.world_is_ready(world_id).await
    }

    /// The one admission point for external game input. Shutdown refuses new
    /// input at once; the world's queue then closes, so input that raced the
    /// refusal is either queued ahead of the close and finished, or refused.
    async fn admit(&self, world: &World, event: WorldEvent) -> Result<()> {
        ensure!(
            !*self.stopping.borrow(),
            "world {} is no longer accepting input because the server is stopping",
            world.id
        );
        self.ensure_world_ready(world.id).await?;
        world
            .sender
            .send(event)
            .await
            .with_context(|| format!("world {} is not accepting input", world.id))
    }

    /// Wait for the one server-owned opening turn for a blank Adventurer.
    /// Multiple viewers share this operation; only its first observer queues
    /// game work. Once the player agent has a stored reply, reconnects return
    /// immediately and merely view that history.
    pub async fn wait_for_opening(self: &Arc<Self>, member: PlayerAgent) -> Result<()> {
        if self.opening_complete(&member).await? {
            return Ok(());
        }
        let character_id = member.character_id;
        let world = self.world(member.world_id)?;
        let mut receiver = {
            let mut openings = world.openings.lock().await;
            if let Some(receiver) = openings.get(&character_id) {
                receiver.clone()
            } else {
                let (sender, receiver) = watch::channel(OpeningState::Pending);
                openings.insert(character_id, receiver.clone());
                let game = Arc::clone(self);
                let world = Arc::clone(&world);
                tokio::spawn(async move {
                    tracing::info!(
                        world_id = member.world_id,
                        user_id = member.user_id,
                        "starting server-owned player agent opening turn"
                    );
                    let state = match game.enter(member).await {
                        Ok(_) => OpeningState::Ready,
                        Err(error) => OpeningState::Failed(format!("{error:#}")),
                    };
                    let _ = sender.send(state);
                    world.openings.lock().await.remove(&character_id);
                });
                receiver
            }
        };
        loop {
            let state = receiver.borrow_and_update().clone();
            match state {
                OpeningState::Pending => receiver
                    .changed()
                    .await
                    .context("opening player agent ended before completing")?,
                OpeningState::Ready => return Ok(()),
                OpeningState::Failed(error) => anyhow::bail!(error),
            }
        }
    }

    /// A stable subscription follows the character through interaction group changes.
    /// Notifications carry no private chat content; readers query their own history.
    pub async fn subscribe(
        self: &Arc<Self>,
        member: &PlayerAgent,
    ) -> Result<broadcast::Receiver<ChatChange>> {
        Ok(self.world(member.world_id)?.broadcasts.subscribe())
    }

    pub async fn player_chat_error(
        &self,
        member: &PlayerAgent,
        chat_turn_id: i64,
    ) -> Result<Option<crate::store::PlayerChatEntry>> {
        self.store.player_chat_error(member, chat_turn_id).await
    }

    /// Register one live connection for a character, returning its id for the
    /// matching `disconnect` call. A durable zero/one transition (design.md's
    /// Membership and presence) persists `character_presence` and wakes the
    /// world's coalesced changed-character set; this never waits for an
    /// ongoing model turn or space in the action queue.
    pub async fn connect(self: &Arc<Self>, member: &PlayerAgent) -> Result<i64> {
        let connection_id = self.next_connection_id.fetch_add(1, Ordering::Relaxed);
        let world = self.world(member.world_id)?;
        let mut presence = world.presence.lock().await;
        if !presence.connections.contains_key(&member.character_id) {
            self.store
                .mark_character_present(member.character_id)
                .await
                .context("recording character presence")?;
            presence.changed.insert(member.character_id);
            world.changed.notify_one();
        }
        presence
            .connections
            .entry(member.character_id)
            .or_default()
            .insert(connection_id);
        Ok(connection_id)
    }

    /// Release one live connection, reversing `connect`. A connection's owner
    /// releases it exactly once; disconnecting an id already removed (e.g. a
    /// double-release race) is a no-op rather than an error, matching a
    /// one/zero set membership check rather than a counter.
    pub async fn disconnect(
        self: &Arc<Self>,
        member: &PlayerAgent,
        connection_id: i64,
    ) -> Result<()> {
        let world = self.world(member.world_id)?;
        let mut presence = world.presence.lock().await;
        let Some(characters) = presence.connections.get(&member.character_id) else {
            return Ok(());
        };
        if !characters.contains(&connection_id) {
            return Ok(());
        }
        if characters.len() == 1 {
            self.store
                .mark_character_absent(member.character_id)
                .await
                .context("recording character absence")?;
            presence.connections.remove(&member.character_id);
            presence.changed.insert(member.character_id);
            world.changed.notify_one();
            world.lower_hand(member.character_id);
        } else {
            presence
                .connections
                .get_mut(&member.character_id)
                .expect("connection exists")
                .remove(&connection_id);
        }
        Ok(())
    }

    /// A reply was not given in time: do-nothing is applied for the character and
    /// the miss counted. A player who has missed too many in a row is away, which
    /// ends their connections.
    async fn handle_reply_deadline(
        self: &Arc<Self>,
        world_id: i64,
        action_id: i64,
        character_id: i64,
    ) -> Result<()> {
        let Some(missed) = self
            .store
            .time_out_reply(world_id, action_id, character_id)
            .await?
        else {
            return Ok(());
        };
        if missed >= AFK_AFTER_MISSES {
            let _no_live_viewers = self
                .world(world_id)?
                .broadcasts
                .send(ChatChange::Away { character_id });
        }
        if self.store.has_open_replies(world_id, action_id).await? {
            return Ok(());
        }
        let turn = self.begin_chat_turn(world_id, "reply deadline").await?;
        let result = self
            .decide_after_replies(
                world_id,
                action_id,
                turn.chat_turn.id,
                &turn.budget,
                &turn.call,
            )
            .await;
        turn.finish(result).await
    }

    /// What each character asked about the action answered, or that they did
    /// not answer in time.
    async fn reply_answers(&self, world_id: i64, action_id: i64) -> Result<String> {
        let prompts = prompts::current()?;
        let mut answers = Vec::new();
        for reply in self.store.replies(world_id, action_id).await? {
            let name = self.store.character_name(reply.character_id).await?;
            answers.push(if reply.timed_out {
                prompts::fill(&prompts.gm.reply_timed_out, &[("name", &name)])?
            } else {
                prompts::fill(
                    &prompts.gm.reply_answered,
                    &[("name", &name), ("response", &reply.response)],
                )?
            });
        }
        Ok(answers.join(" "))
    }

    /// Once every character asked about an action has answered or timed out, the
    /// GM decides it with all the answers in front of it, as one turn of
    /// `chat_turn_id`. Does nothing while a reply is still open or the action was
    /// already decided.
    async fn decide_after_replies(
        self: &Arc<Self>,
        world_id: i64,
        action_id: i64,
        chat_turn_id: i64,
        budget: &Budget,
        call: &CallContext,
    ) -> Result<()> {
        if self.store.has_open_replies(world_id, action_id).await? {
            return Ok(());
        }
        if self
            .store
            .pending_action(world_id, action_id)
            .await?
            .is_none()
        {
            return Ok(());
        }
        self.store
            .move_question_to_chat_turn(world_id, action_id, chat_turn_id)
            .await?;
        let Some(pending) = self.store.pending_action(world_id, action_id).await? else {
            return Ok(());
        };
        let answers = self.reply_answers(world_id, action_id).await?;
        // A failure fails this chat turn, which closes the actions it now owns.
        let narration = self
            .arbitrate_request(
                pending.clone(),
                budget.clone(),
                call.clone(),
                ArbitrationRequest::Answers { answers: &answers },
            )
            .await?;
        let Some(mut narration) = narration else {
            return Ok(());
        };
        // The actor's own call had already returned, so what it would have
        // been told of a failure reaches them as part of the narration.
        if let Some(reason) = self
            .store
            .failed_action_reason(pending.requesting_tool_execution_id)
            .await?
        {
            narration.texts.push(NarrationText {
                text: format!("The action could not be applied: {reason}"),
                only: Some(vec![pending.character_id]),
                except: Vec::new(),
            });
        }
        self.store
            .show_speech_with_result(pending.requesting_tool_execution_id)
            .await?;
        self.deliver_narration(world_id, &narration).await
    }

    /// React to a character's connect/disconnect: on first arrival into an
    /// occupied interaction group, narrate immediately; on a departure, or first arrival
    /// after an empty period, schedule (or leave already-scheduled) a
    /// 60-second deadline. Reads current presence/interaction group state rather than
    /// trusting the event's own payload, since further changes may have
    /// queued behind it (design.md's Membership and presence).
    async fn handle_presence_changed(self: &Arc<Self>, interaction_group_id: i64) -> Result<()> {
        let online = self
            .store
            .interaction_group_ready_online_character_ids(interaction_group_id)
            .await?;
        let narration = self.store.presence_narration(interaction_group_id).await?;
        if narration.due_at.is_some() && (!narration.waiting_for_return || online.is_empty()) {
            return Ok(());
        }
        if !narration.waiting_for_return
            && online
                .iter()
                .any(|id| !narration.last_announced_character_ids.contains(id))
        {
            return self
                .narrate_presence_transition(interaction_group_id, &narration, &online)
                .await;
        }
        let needs_window = if narration.waiting_for_return {
            !online.is_empty()
        } else {
            online != narration.last_announced_character_ids
        };
        if needs_window {
            self.store
                .schedule_presence_deadline(
                    interaction_group_id,
                    i64::try_from(self.limits.presence_departure_seconds)?,
                    narration.generation,
                )
                .await?;
        }
        Ok(())
    }

    /// Act on a scheduled deadline if it is still current. A stale deadline
    /// (superseded by a later change that already rescheduled or resolved
    /// it) does nothing (design.md: "stale timer events do nothing").
    async fn handle_presence_deadline(
        self: &Arc<Self>,
        interaction_group_id: i64,
        generation: i64,
    ) -> Result<()> {
        let Some(narration) = self
            .store
            .consume_presence_deadline(interaction_group_id, generation)
            .await?
        else {
            return Ok(());
        };
        let online = self
            .store
            .interaction_group_ready_online_character_ids(interaction_group_id)
            .await?;
        self.narrate_presence_transition(interaction_group_id, &narration, &online)
            .await
    }

    /// Who arrived and who left between the last announced set and the online set.
    async fn presence_change(&self, announced: &[i64], online: &[i64]) -> Result<String> {
        let arrived_ids: Vec<i64> = online
            .iter()
            .copied()
            .filter(|id| !announced.contains(id))
            .collect();
        let left_ids: Vec<i64> = announced
            .iter()
            .copied()
            .filter(|id| !online.contains(id))
            .collect();
        let arrived = self.store.character_names(&arrived_ids).await?;
        let left = self.store.character_names(&left_ids).await?;
        let mut change = String::new();
        if !arrived.is_empty() {
            change.push_str(&format!("{} arrived. ", arrived.join(", ")));
        }
        if !left.is_empty() {
            change.push_str(&format!("{} left.", left.join(", ")));
        }
        Ok(change)
    }

    /// Ask the interaction group's GM to narrate the difference between the last
    /// announced set and the current online set, deliver it to the interaction group,
    /// and persist the new announced set with that narration (design.md:
    /// "persist the new announced set with the narration").
    async fn narrate_presence_transition(
        self: &Arc<Self>,
        interaction_group_id: i64,
        narration: &PresenceNarration,
        online: &[i64],
    ) -> Result<()> {
        if online.is_empty() || online == narration.last_announced_character_ids {
            self.store
                .announce_presence(interaction_group_id, online, narration.generation)
                .await?;
            return Ok(());
        }
        let world_id = self
            .store
            .world_id_for_interaction_group(interaction_group_id)
            .await?;
        let change = self
            .presence_change(&narration.last_announced_character_ids, online)
            .await?;
        let request = prompts::fill(
            &prompts::current()?.gm.presence_request,
            &[("change", &change)],
        )?;
        let turn = self
            .begin_chat_turn(world_id, "presence transition")
            .await?;
        let result: Result<()> = async {
            let spoken = self
                .event_turn(
                    GmEvent {
                        world_id,
                        interaction_group_id,
                        chat_turn_id: turn.chat_turn.id,
                        actor: None,
                        moved: None,
                    },
                    &request,
                    (turn.budget.clone(), &turn.call),
                )
                .await?;
            self.store
                .append_presence_narration(world_id, narration, online, &spoken)
                .await
                .context("storing presence narration")
        }
        .await;
        // Like a player's turn, it may have given NPCs something to respond to.
        turn.finish(result).await
    }

    /// Resolve one player message through its membership-owned player agent.
    async fn resolve_player_message(
        self: &Arc<Self>,
        member: PlayerAgent,
        text: &str,
    ) -> Result<Response> {
        let turn = self
            .begin_chat_turn(member.world_id, "player message")
            .await?;
        let chat_turn_id = turn.chat_turn.id;
        // Everything from here on must finish the chat turn on every exit,
        // including a failure in setup before the agent ever runs - not only
        // agent::complete_with_call_context's own result - so the whole body
        // is captured as one Result rather than using `?` directly.
        let result: Result<Response> = async {
            self.store
                .append_message_with_chat_turn(
                    member.agent_id,
                    &Message::text(Role::User, text),
                    chat_turn_id,
                )
                .await
                .context("storing player message")?;
            // Show the player their own message now, with its inspection
            // link, not when the whole reply is ready.
            let _no_live_viewers = turn.world.broadcasts.send(ChatChange::Entries);
            let interface = self.player_interface(&member).await?;
            let tools = self.player_tools(&member, interface, &turn)?;
            let prompt = self
                .player_prompt(&member, interface != PlayerInterface::Creating)
                .await
                .context("building player prompt")?;
            let settled = self
                .complete_turn(
                    &turn.budget,
                    &turn.call,
                    agent::AgentTurn {
                        events: turn.world.events.clone(),
                        chat: self.store.agent_chat(member.agent_id).await?,
                        static_messages: &[prompt],
                        dynamic_context: agent::DynamicContext::Fixed(&[]),
                        tools: &tools,
                        terminal_reminder: None,
                        sampling: self.sampling.clone(),
                        model: &self.model,
                        perceiver: None,
                    },
                )
                .await
                .context("resolving player agent")?;
            self.warn_unexpected_silent_player_completion(&member, chat_turn_id, &settled);
            if let PlayerInterface::Replying { action_id } = interface {
                self.decide_after_replies(
                    member.world_id,
                    action_id,
                    chat_turn_id,
                    &turn.budget,
                    &turn.call,
                )
                .await?;
            }
            Ok(settled.response)
        }
        .await;
        turn.finish(result)
            .await
            .map_err(|error| error.context(FailedTurn { chat_turn_id }))
    }

    /// The player agent starts the character-creation conversation when the
    /// browser opens a new Adventurer, before the player needs a special
    /// command. Its complete creation interface is visible from the start;
    /// the agent uses the conversation to wait for the player's choice to
    /// roll.
    async fn resolve_enter(self: &Arc<Self>, member: PlayerAgent) -> Result<Option<Response>> {
        let ready = self
            .store
            .is_ready_to_begin(&member)
            .await
            .context("checking character creation state")?;
        if ready {
            return Ok(None);
        }
        if self.opening_complete(&member).await? {
            return Ok(None);
        }
        let turn = self
            .begin_chat_turn(member.world_id, "player entered world")
            .await?;
        let chat_turn_id = turn.chat_turn.id;
        // Everything from here on must finish the chat turn on every exit,
        // including a failure building the tools or prompt before the agent
        // ever runs - not only agent::complete_with_call_context's own result.
        let result: Result<Response> = async {
            let tools = self.creation_tools(
                member.clone(),
                chat_turn_id,
                turn.budget.clone(),
                turn.call.clone(),
            )?;
            let chat = self.store.agent_chat(member.agent_id).await?;
            let prompt = self
                .player_prompt(&member, false)
                .await
                .context("building player prompt")?;
            let entered = Message::text(Role::User, &prompts::current()?.player.entered);
            // This starts the conversation: later player turns and a
            // compaction summary need the same ordinary history event, while
            // inspection must distinguish it from human input.
            self.store
                .append_instruction(chat, &entered, chat_turn_id)
                .await
                .context("storing opening player instruction")?;
            let settled = self
                .complete_turn(
                    &turn.budget,
                    &turn.call,
                    agent::AgentTurn {
                        events: turn.world.events.clone(),
                        chat,
                        static_messages: &[prompt],
                        dynamic_context: agent::DynamicContext::Fixed(&[]),
                        tools: &tools,
                        terminal_reminder: None,
                        sampling: self.sampling.clone(),
                        model: &self.model,
                        perceiver: None,
                    },
                )
                .await
                .context("opening player-agent conversation")?;
            self.warn_unexpected_silent_player_completion(&member, chat_turn_id, &settled);
            Ok(settled.response)
        }
        .await;
        let response = turn.finish(result).await?;
        ensure!(
            matches!(response.content, Content::Text(_)),
            "player agent did not settle while opening the conversation"
        );
        Ok(Some(response))
    }

    /// Whether the player agent has already produced its stored opening reply.
    pub async fn opening_complete(&self, member: &PlayerAgent) -> Result<bool> {
        self.store
            .player_agent_has_assistant_reply(member.agent_id)
            .await
            .context("checking stored player-agent opening reply")
    }

    /// Return the stored player-visible delta a browser missed after rendering
    /// its page snapshot and before its websocket became available.
    pub async fn player_chat_after(
        &self,
        member: &PlayerAgent,
        after_message_id: Option<i64>,
    ) -> Result<Vec<crate::store::PlayerChatEntry>> {
        self.store.player_chat_after(member, after_message_id).await
    }

    /// What a player's character can do on their next turn: still creating,
    /// acting, or answering the GM's question about an action.
    async fn player_interface(&self, member: &PlayerAgent) -> Result<PlayerInterface> {
        let ready = self
            .store
            .is_ready_to_begin(member)
            .await
            .context("checking character creation state")?;
        if !ready {
            return Ok(PlayerInterface::Creating);
        }
        Ok(
            match self.store.open_reply_action(member.character_id).await? {
                Some(action_id) => PlayerInterface::Replying { action_id },
                None => PlayerInterface::Acting,
            },
        )
    }

    fn player_tools(
        self: &Arc<Self>,
        member: &PlayerAgent,
        interface: PlayerInterface,
        turn: &ChatTurn,
    ) -> Result<Vec<Tool>> {
        let (member, chat_turn_id) = (member.clone(), turn.chat_turn.id);
        let (budget, call) = (turn.budget.clone(), turn.call.clone());
        match interface {
            PlayerInterface::Creating => self.creation_tools(member, chat_turn_id, budget, call),
            PlayerInterface::Acting => self.action_tools(member, chat_turn_id, budget, call),
            PlayerInterface::Replying { action_id } => {
                self.reply_tools(member, action_id, chat_turn_id)
            }
        }
    }

    /// One agent turn with this game's store and backend, its live output unused.
    async fn complete_turn(
        &self,
        budget: &Budget,
        call: &CallContext,
        turn: agent::AgentTurn<'_>,
    ) -> Result<agent::FinalResponse> {
        agent::complete_with_call_context(
            &self.store,
            &self.backend,
            budget,
            turn,
            call,
            |_| {},
            |_| {},
        )
        .await
    }

    async fn player_prompt(&self, member: &PlayerAgent, ready: bool) -> Result<Message> {
        let prompts = prompts::current()?;
        let text = if ready {
            let scene = self
                .store
                .player_scene(member)
                .await
                .context("loading player scene for prompt")?;
            let json =
                serde_json::to_string(&scene).context("serializing player scene for prompt")?;
            prompts::fill(
                &prompts.player.scene,
                &[("character", &scene.character_name), ("scene", &json)],
            )?
        } else {
            prompts.player.creation.clone()
        };
        Ok(Message::text(
            Role::System,
            format!(
                "{text}

{}",
                prompts.player.turn_end
            ),
        ))
    }

    fn warn_unexpected_silent_player_completion(
        &self,
        member: &PlayerAgent,
        chat_turn_id: i64,
        settled: &agent::FinalResponse,
    ) {
        if !settled.used_tools
            && matches!(&settled.response.content, Content::Text(text) if text.is_empty())
        {
            tracing::warn!(
                world_id = member.world_id,
                character_id = member.character_id,
                chat_turn_id,
                inference_id = settled.inference_id,
                "player agent ended without text before making a tool call"
            );
        }
    }

    fn creation_tools(
        self: &Arc<Self>,
        member: PlayerAgent,
        chat_turn_id: i64,
        budget: Budget,
        call: CallContext,
    ) -> Result<Vec<Tool>> {
        let prompts = prompts::current()?;
        let game = Arc::clone(self);
        let hp_member = member.clone();
        let hit_protection = Tool::new(
            prompts
                .player
                .tools
                .tool("roll_hit_protection", prompts::no_arguments())?,
            move |context| {
                let arguments = context.arguments.to_string();
                let tool_execution_id = context.tool_execution_id;
                let game = Arc::clone(&game);
                let member = hp_member.clone();
                Box::pin(async move {
                    if let Err(error) = parse_no_arguments(&arguments) {
                        return Ok(ToolOutcome::rejected(error));
                    }
                    Ok(ToolOutcome::Completed(format!(
                        "Hit Protection: {}",
                        game.store
                            .roll_hit_protection(&member, chat_turn_id, Some(tool_execution_id))
                            .await?
                    )))
                }) as ToolFuture
            },
        );
        let game = Arc::clone(self);
        let attributes_member = member.clone();
        let attributes = Tool::new(
            prompts
                .player
                .tools
                .tool("roll_attributes", prompts::no_arguments())?,
            move |context| {
                let arguments = context.arguments.to_string();
                let tool_execution_id = context.tool_execution_id;
                let game = Arc::clone(&game);
                let member = attributes_member.clone();
                Box::pin(async move {
                    if let Err(error) = parse_no_arguments(&arguments) {
                        return Ok(ToolOutcome::rejected(error));
                    }
                    let (str, dex, wil) = game
                        .store
                        .roll_attributes(&member, chat_turn_id, Some(tool_execution_id))
                        .await?;
                    Ok(ToolOutcome::Completed(format!(
                        "Attributes: STR {str}, DEX {dex}, WIL {wil}"
                    )))
                }) as ToolFuture
            },
        );
        let game = Arc::clone(self);
        let ready_member = member;
        let ready_budget = budget;
        let ready_call = call;
        let ready = Tool::new(
            prompts
                .player
                .tools
                .tool("ready_to_begin", prompts::no_arguments())?,
            move |context| {
                let arguments = context.arguments.to_string();
                let tool_execution_id = context.tool_execution_id;
                let game = Arc::clone(&game);
                let member = ready_member.clone();
                let budget = ready_budget.clone();
                let call = ready_call.clone();
                Box::pin(async move {
                    if let Err(error) = parse_no_arguments(&arguments) {
                        return Ok(ToolOutcome::rejected(error));
                    }
                    game.store
                        .ready_to_begin(&member, chat_turn_id, Some(tool_execution_id))
                        .await?;
                    let narrations = game
                        .opening_narrations(
                            &member,
                            chat_turn_id,
                            budget,
                            call.child(tool_execution_id),
                        )
                        .await?;
                    let delivery_game = Arc::clone(&game);
                    Ok(ToolOutcome::CompletedAfter {
                        content: "Character creation complete.".to_string(),
                        after_result: Box::pin(async move {
                            for narration in &narrations {
                                delivery_game
                                    .deliver_narration(member.world_id, narration)
                                    .await?;
                            }
                            Ok(())
                        }),
                    })
                }) as ToolFuture
            },
        );
        Ok(vec![hit_protection, attributes, ready])
    }

    /// The tools a character the GM asked whether they intervene answers with:
    /// do nothing, or an action, which is proposed to the GM as a reaction.
    fn reply_tools(
        self: &Arc<Self>,
        member: PlayerAgent,
        action_id: i64,
        chat_turn_id: i64,
    ) -> Result<Vec<Tool>> {
        let prompts = prompts::current()?;
        let game = Arc::clone(self);
        let waiting_member = member.clone();
        let do_nothing = Tool::ending(
            prompts
                .player
                .tools
                .tool("do_nothing", prompts::no_arguments())?,
            move |context| {
                let arguments = context.arguments.to_string();
                let game = Arc::clone(&game);
                let member = waiting_member.clone();
                Box::pin(async move {
                    if let Err(error) = parse_no_arguments(&arguments) {
                        return Ok(ToolOutcome::rejected(error));
                    }
                    game.store
                        .answer_reply(
                            member.world_id,
                            action_id,
                            member.character_id,
                            "does nothing",
                        )
                        .await?;
                    Ok(ToolOutcome::Completed(
                        prompts::current()?.player.reply_sent.clone(),
                    ))
                }) as ToolFuture
            },
        );
        let mut tools = vec![do_nothing];
        for ActionKind {
            definition,
            validate,
        } in action_kinds()?
        {
            let game = Arc::clone(self);
            let member = member.clone();
            let tool_name = definition.name.clone();
            tools.push(Tool::ending(definition, move |context| {
                let arguments = context.arguments.to_string();
                let tool_execution_id = context.tool_execution_id;
                let game = Arc::clone(&game);
                let member = member.clone();
                let tool_name = tool_name.clone();
                Box::pin(async move {
                    if let Err(error) = validate(&arguments) {
                        return Ok(ToolOutcome::rejected(error));
                    }
                    let reaction = game
                        .store
                        .create_reaction_action(
                            member.world_id,
                            member.character_id,
                            chat_turn_id,
                            tool_execution_id,
                            (&tool_name, &arguments),
                            Some(action_id),
                        )
                        .await?;
                    game.store
                        .answer_reply(
                            member.world_id,
                            action_id,
                            member.character_id,
                            &format!(
                                "proposes action {}: a `{}` request with arguments {}.",
                                reaction.id, reaction.tool, reaction.args
                            ),
                        )
                        .await?;
                    Ok(ToolOutcome::Completed(
                        prompts::current()?.player.reply_sent.clone(),
                    ))
                }) as ToolFuture
            }));
        }
        Ok(tools)
    }

    fn action_tools(
        self: &Arc<Self>,
        member: PlayerAgent,
        chat_turn_id: i64,
        budget: Budget,
        call: CallContext,
    ) -> Result<Vec<Tool>> {
        let prompts = prompts::current()?;
        let game = Arc::clone(self);
        let presence_member = member.clone();
        let party_presence = Tool::new(
            prompts
                .player
                .tools
                .tool("party_presence", prompts::no_arguments())?,
            move |context| {
                let arguments = context.arguments.to_string();
                let game = Arc::clone(&game);
                let member = presence_member.clone();
                Box::pin(async move {
                    if let Err(error) = parse_no_arguments(&arguments) {
                        return Ok(ToolOutcome::rejected(error));
                    }
                    let party = game.store.party_presence(member.character_id).await?;
                    Ok(ToolOutcome::Completed(
                        serde_json::to_string(&party).context("serializing party presence")?,
                    ))
                }) as ToolFuture
            },
        );
        let game = Arc::clone(self);
        let end_turn_member = member.clone();
        // Not an action for the GM to judge: it only moves the character's own ready times.
        let end_turn = Tool::ending(
            prompts
                .shared_tools
                .tool("end_turn", prompts::no_arguments())?,
            move |context| {
                let arguments = context.arguments.to_string();
                let game = Arc::clone(&game);
                let member = end_turn_member.clone();
                Box::pin(async move {
                    if let Err(error) = parse_no_arguments(&arguments) {
                        return Ok(ToolOutcome::rejected(error));
                    }
                    // The membership is checked now, so a removed player cannot act.
                    let actor = game.store.player_actor(&member).await?;
                    game.store.end_turn(actor.character_id()).await?;
                    Ok(ToolOutcome::Completed(TURN_ENDED.to_string()))
                }) as ToolFuture
            },
        );
        let mut tools = vec![party_presence, end_turn];
        for ActionKind {
            definition,
            validate,
        } in action_kinds()?
        {
            tools.push(self.action_tool(PlayerActionTool {
                member: member.clone(),
                chat_turn_id,
                definition,
                validate,
                budget: budget.clone(),
                call: call.clone(),
            }));
        }
        Ok(tools)
    }

    fn action_tool(self: &Arc<Self>, action: PlayerActionTool) -> Tool {
        let definition = action.definition.clone();
        let game = Arc::clone(self);
        let action = Arc::new(action);
        // Acting ends the player agent's turn: the game shows the player what
        // happened, so the agent has nothing to add.
        Tool::checked(definition, move |arguments, tool_execution_id| {
            let (game, action) = (Arc::clone(&game), Arc::clone(&action));
            async move {
                game.submit_action(&action, &arguments, tool_execution_id)
                    .await
            }
        })
        .into_ending()
    }

    /// Submit one call of a player's action tool to the location GM and, when
    /// the GM has decided, report what happened to the player's agent.
    async fn submit_action(
        self: &Arc<Self>,
        action: &PlayerActionTool,
        arguments: &str,
        tool_execution_id: i64,
    ) -> Result<ToolOutcome> {
        let tool_name = &action.definition.name;
        (action.validate)(arguments).map_err(|error| rejection(format!("{error:#}")))?;
        // The membership is checked now, so a removed player cannot act.
        let actor = self.store.player_actor(&action.member).await?;
        self.check_named_hearers(actor.character_id(), tool_name, arguments)
            .await?;
        let pending = self
            .store
            .create_pending_action(
                &actor,
                action.chat_turn_id,
                tool_execution_id,
                tool_name,
                arguments,
            )
            .await
            .with_context(|| format!("submitting {tool_name} to location GM"))?;
        let requesting_tool_execution_id = pending.requesting_tool_execution_id;
        let decided = self
            .arbitrate(pending, action.budget.clone(), action.call.clone(), None)
            .await?;
        let Some(narration) = decided else {
            return Ok(ToolOutcome::Completed(
                prompts::current()?.player.action_waiting.clone(),
            ));
        };
        let content = self.action_result(requesting_tool_execution_id).await?;
        let game = Arc::clone(self);
        let world_id = action.member.world_id;
        Ok(ToolOutcome::CompletedAfter {
            content,
            after_result: Box::pin(async move {
                game.store
                    .show_speech_with_result(requesting_tool_execution_id)
                    .await?;
                game.deliver_narration(world_id, &narration).await
            }),
        })
    }

    /// A speech's named listeners must be in the speaker's interaction group; a mistake
    /// is returned to the model before anything is submitted.
    async fn check_named_hearers(
        &self,
        character_id: i64,
        tool_name: &str,
        arguments: &str,
    ) -> Result<()> {
        let named = named_hearers(tool_name, arguments);
        if named.is_empty() {
            return Ok(());
        }
        let names: Vec<&str> = named.iter().map(String::as_str).collect();
        match self
            .store
            .check_speech_targets(character_id, &names)
            .await?
        {
            Ok(()) => Ok(()),
            Err(reason) => reject(reason),
        }
    }

    /// What the acting player's agent is told once the GM has decided. An
    /// approved action that could not happen is this call's result in place of
    /// the usual one; the GM's narration is still delivered and the agent
    /// continues.
    async fn action_result(&self, requesting_tool_execution_id: i64) -> Result<String> {
        if let Some(reason) = self
            .store
            .failed_action_reason(requesting_tool_execution_id)
            .await?
        {
            return Ok(format!("The action could not be applied: {reason}"));
        }
        // Approved speech: the words are in the call, so say who heard them.
        Ok(match self
            .store
            .speech_outcome(requesting_tool_execution_id)
            .await?
        {
            Some(outcome) => outcome,
            None => "The GM's narration reached the player as its own entry. Respond to the player's next choice.".to_string(),
        })
    }

    /// What the GM is shown of the scene it judges and narrates, without the
    /// fields that hold nothing.
    fn gm_packet(scene: &GmScene) -> Result<String> {
        let mut scene = serde_json::to_value(scene).context("serializing the GM scene")?;
        prompts::drop_blanks(&mut scene);
        Ok(format!(
            "Current scene packet:
{scene}"
        ))
    }

    /// The location GM, not the player agent, introduces a character who has
    /// just completed creation. The opening is a world transition, so it runs
    /// immediately from ready_to_begin instead of waiting for another player
    /// message to select normal scene tools. An interaction group's initial scene is
    /// narrated first, to the NPCs in it, so they know it before the first
    /// player is; then the character's entrance is narrated with them as the
    /// actor, receiving the scene while everyone else is told they arrive.
    async fn opening_narrations(
        self: &Arc<Self>,
        member: &PlayerAgent,
        chat_turn_id: i64,
        budget: Budget,
        call: CallContext,
    ) -> Result<Vec<Narration>> {
        let interaction_group_id = self
            .store
            .character_interaction_group_id(member.character_id)
            .await?;
        let prompts = prompts::current()?;
        let character = self.store.character_name(member.character_id).await?;
        let mut narrations = Vec::new();
        if !self
            .store
            .interaction_group_scene_narrated(interaction_group_id)
            .await?
        {
            let mut scene = self
                .opening_turn(
                    member,
                    chat_turn_id,
                    &budget,
                    &call,
                    prompts::fill(&prompts.gm.scene_request, &[("character", &character)])?,
                    false,
                )
                .await?;
            scene.opens_scene = true;
            scene.restrict_to(
                self.store
                    .interaction_group_npc_ids(interaction_group_id)
                    .await?,
            );
            narrations.push(scene);
        }
        narrations.push(
            self.opening_turn(
                member,
                chat_turn_id,
                &budget,
                &call,
                prompts::fill(&prompts.gm.entrance_request, &[("character", &character)])?,
                true,
            )
            .await?,
        );
        Ok(narrations)
    }

    /// One GM turn of the opening, ended by a narrate tool. `entering` makes
    /// the entering character the actor of the narration.
    async fn opening_turn(
        self: &Arc<Self>,
        member: &PlayerAgent,
        chat_turn_id: i64,
        budget: &Budget,
        call: &CallContext,
        request: String,
        entering: bool,
    ) -> Result<Narration> {
        let interaction_group_id = self
            .store
            .character_interaction_group_id(member.character_id)
            .await?;
        let event = GmEvent {
            world_id: member.world_id,
            interaction_group_id,
            chat_turn_id,
            actor: entering.then_some(member.character_id),
            moved: None,
        };
        self.event_turn(event, &request, (budget.clone(), call))
            .await
    }
}

// `attempt` is not an action in the game. It is one tool definition that carries the real
// actions (look, investigate, open, gesture: `AttemptKind`) as a `kind` argument, purely so
// the model sees one short definition instead of four near-identical ones (four tools cost
// 21% more NPC tool text). The game actions are the kinds; the GM reads the kind, and
// nothing in Rust branches on `attempt` as a thing to do.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AttemptAction {
    // The GM reads it in the request; Rust does not act on it.
    #[serde(rename = "kind")]
    _kind: AttemptKind,
    // What the character does, and to what.
    description: String,
}

// The ways to attempt something; they differ only in the intent the GM reads.
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
enum AttemptKind {
    Move,
    Look,
    Investigate,
    Open,
    Gesture,
}

// Wait, rest or otherwise spend a stretch of time. Once the GM approves it the character is
// busy until it ends, and the GM then narrates what happened meanwhile.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WaitAction {
    // What the character does while waiting.
    description: String,
    // How long, in seconds: more than 10.
    seconds: i64,
}

fn validate_wait_action(arguments: &str) -> Result<()> {
    let action: WaitAction =
        serde_json::from_str(arguments).context("parsing wait action arguments")?;
    ensure!(
        !action.description.trim().is_empty(),
        "what the character does while waiting is empty"
    );
    ensure!(
        action.seconds > 10,
        "a wait lasts more than 10 seconds; to wait just 10 seconds, end the turn"
    );
    Ok(())
}

// A question for the GM. It takes no time and is answered to the asker alone.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AskGmAction {
    question: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TakeAction {
    // The exact item name from the current scene.
    item: String,
    // Whether the character takes it despite any objection. The GM reads it in
    // the request; Rust does not act on it.
    #[serde(default, rename = "committed")]
    _committed: bool,
}

/// The question, when this action is an `ask_gm`.
fn asked_question(pending: &PendingAction) -> Option<String> {
    if pending.tool != "ask_gm" {
        return None;
    }
    let action: AskGmAction = serde_json::from_str(&pending.args).ok()?;
    Some(action.question)
}

fn validate_ask_gm_action(arguments: &str) -> Result<()> {
    let action: AskGmAction =
        serde_json::from_str(arguments).context("parsing ask_gm action arguments")?;
    ensure!(!action.question.trim().is_empty(), "the question is empty");
    Ok(())
}

fn validate_attempt_action(arguments: &str) -> Result<()> {
    let action: AttemptAction =
        serde_json::from_str(arguments).context("parsing attempt action arguments")?;
    ensure!(
        !action.description.trim().is_empty(),
        "action description is empty"
    );
    Ok(())
}

fn validate_speak_action(arguments: &str) -> Result<()> {
    let action: SpeakAction =
        serde_json::from_str(arguments).context("parsing speak action arguments")?;
    ensure!(!action.words.trim().is_empty(), "words are empty");
    if action.private {
        ensure!(
            !action.to.is_empty(),
            "a private speech needs at least one listener in `to`"
        );
    }
    Ok(())
}

/// The characters a speech action names, already validated as JSON.
fn named_hearers(tool: &str, arguments: &str) -> Vec<String> {
    match tool {
        "speak" => serde_json::from_str::<SpeakAction>(arguments)
            .map(|speak| if speak.private { speak.to } else { Vec::new() })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// What a move action says: where the character goes, and how.
fn moved_description(pending: &PendingAction) -> Result<String> {
    let action: DescribedArguments =
        serde_json::from_str(&pending.args).context("parsing stored move action arguments")?;
    Ok(action.description)
}

fn validate_take_action(arguments: &str) -> Result<()> {
    let action: TakeAction =
        serde_json::from_str(arguments).context("parsing take action arguments")?;
    ensure!(!action.item.trim().is_empty(), "item name is empty");
    Ok(())
}

fn parse_no_arguments(arguments: &str) -> Result<()> {
    let arguments: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(arguments).context("parsing empty tool arguments")?;
    ensure!(
        arguments.is_empty(),
        "empty tool arguments must be an empty object"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    use super::*;
    use crate::{
        inference::InferenceScheduler,
        llm::{ContextCapacityExceeded, MessageContent, Response, ToolCall, Usage},
        mistralrs_backend::MistralRsBackend,
        scenario::Scenario,
        settings::Settings,
        store::TestWorld,
        world,
    };

    struct ScriptedBackend {
        responses: Arc<Mutex<VecDeque<Response>>>,
        requests: Arc<Mutex<Vec<crate::llm::Request>>>,
        /// When set, an inference with no scripted response never returns,
        /// as if the process were stopped mid-inference.
        hang_when_empty: Arc<AtomicBool>,
        /// Holds the numbered (1-based) request until released, telling
        /// `reached` when it arrives.
        gate: Arc<Mutex<Option<Gate>>>,
        /// Rejects a request over a size the way the fixed-size model does.
        fixed_context: Arc<FixedContext>,
    }

    /// A stand-in for the model's fixed context: requests bigger than
    /// `max_chars` (0 for no limit) are rejected as over capacity, and
    /// compaction's summary request is answered without using the script.
    #[derive(Default)]
    struct FixedContext {
        max_chars: AtomicUsize,
        rejections: AtomicUsize,
    }

    struct Gate {
        request: usize,
        reached: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    impl ScriptedBackend {
        fn recording(
            responses: impl IntoIterator<Item = Response>,
        ) -> (Self, Arc<Mutex<Vec<crate::llm::Request>>>) {
            let requests = Arc::new(Mutex::new(vec![]));
            (
                Self {
                    responses: Arc::new(Mutex::new(responses.into_iter().collect())),
                    requests: Arc::clone(&requests),
                    hang_when_empty: Arc::new(AtomicBool::new(false)),
                    gate: Arc::new(Mutex::new(None)),
                    fixed_context: Arc::new(FixedContext::default()),
                },
                requests,
            )
        }
    }

    impl Backend for ScriptedBackend {
        async fn complete(
            &self,
            request: crate::llm::Request,
            _on_token: impl FnMut(&str) + Send,
        ) -> Result<Response> {
            let max_chars = self.fixed_context.max_chars.load(Ordering::SeqCst);
            if max_chars > 0 {
                let text = |message: &Message| match &message.content {
                    MessageContent::Text(text) => text.clone(),
                    MessageContent::ToolCalls(calls) => {
                        calls.iter().map(|call| call.arguments.as_str()).collect()
                    }
                    MessageContent::ToolResult { content, .. } => content.clone(),
                    MessageContent::Speech(speech) => speech.text.clone(),
                };
                let size: usize = request
                    .messages
                    .iter()
                    .map(|message| text(message).len())
                    .sum();
                let summary_request = crate::prompts::current()
                    .unwrap()
                    .compaction
                    .summary_request
                    .clone();
                let asks_for_summary = request.messages.last().is_some_and(
                    |message| matches!(&message.content, MessageContent::Text(text) if *text == summary_request),
                );
                self.requests.lock().unwrap().push(request);
                if asks_for_summary {
                    return Ok(response(Content::Text("Summary of earlier play.".into())));
                }
                if size > max_chars {
                    self.fixed_context.rejections.fetch_add(1, Ordering::SeqCst);
                    return Err(ContextCapacityExceeded::FixedKv {
                        requested_tokens: size,
                        max_context_tokens: max_chars,
                    }
                    .into());
                }
                return self
                    .responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .context("scripted backend received an unexpected inference");
            }
            let number = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request);
                requests.len()
            };
            let gate = self
                .gate
                .lock()
                .unwrap()
                .as_ref()
                .filter(|gate| gate.request == number)
                .map(|gate| (Arc::clone(&gate.reached), Arc::clone(&gate.release)));
            if let Some((reached, release)) = gate {
                reached.notify_one();
                release.notified().await;
            }
            let next = self.responses.lock().unwrap().pop_front();
            if next.is_none() && self.hang_when_empty.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            next.context("scripted backend received an unexpected inference")
        }
    }

    fn response(content: Content) -> Response {
        Response {
            content,
            reasoning: String::new(),
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        }
    }

    /// Everything the model was shown in one request: each message's text, its
    /// own earlier tool calls and their results, and the names of the tools it
    /// could call.
    fn shown(request: &crate::llm::Request) -> String {
        let mut shown = String::new();
        for message in &request.messages {
            match &message.content {
                MessageContent::Text(text) => shown.push_str(text),
                MessageContent::ToolCalls(calls) => {
                    for call in calls {
                        shown.push_str(&format!("[called {} {}]", call.name, call.arguments));
                    }
                }
                MessageContent::ToolResult { content, .. } => {
                    shown.push_str(&format!("[result {content}]"))
                }
                MessageContent::Speech(speech) => shown.push_str(&speech.text),
            }
            shown.push('\n');
        }
        for tool in &request.tools {
            shown.push_str(&tool.name);
            shown.push('\n');
        }
        shown
    }

    /// The replies a scripted Storyteller and Questioner give while a world is generated, in
    /// the order the game asks for them.
    fn generation_script() -> Vec<Response> {
        let call = |name: &str, arguments: &str| {
            response(Content::ToolCalls(vec![ToolCall {
                id: name.into(),
                name: name.into(),
                arguments: arguments.into(),
            }]))
        };
        let text = |text: &str| response(Content::Text(text.into()));
        let calls = |calls: &[(&str, &str)]| {
            response(Content::ToolCalls(
                calls
                    .iter()
                    .map(|(name, arguments)| ToolCall {
                        id: (*name).into(),
                        name: (*name).into(),
                        arguments: (*arguments).into(),
                    })
                    .collect(),
            ))
        };
        vec![
            text("Meta answers."),
            call(
                "ask_questions",
                r#"{"questions":["Who rules?","What is feared?"]}"#,
            ),
            text("The tide-wardens rule."),
            text("The drowned bell."),
            text("Summary: a city ruled by tide-wardens. [[Ysolde]] guards the [[Drowned Bell]]."),
            text("Added who rules and what is feared."),
            call("world_summary_complete", "{}"),
            text("  The Drowned Bell \n"),
            // Creation runs in stages: the locations, the connections that make
            // them all reachable, NPCs one at a time until the Storyteller says
            // none are left, then the items.
            calls(&[
                (
                    "create_object",
                    r#"{"object":"location","name":"Belfry","location_kind":"tower","description":"A tower above the water."}"#,
                ),
                (
                    "create_object",
                    r#"{"object":"location","name":"Harbor","location_kind":"quay","description":"Boats below the tower."}"#,
                ),
            ]),
            text("The locations exist."),
            calls(&[(
                "create_object",
                r#"{"object":"connection","name":"Stair","from_id":1,"to_id":2,"travel_time":5,"description":"Steps down to the quay."}"#,
            )]),
            text("They are connected."),
            calls(&[
                (
                    "create_object",
                    r#"{"object":"npc","name":"Ysolde","location_id":1,"position":"by the bell","description":"A stern warden.","background":"Lost her brother to the tide.","motive":"Keep the bell silent."}"#,
                ),
                (
                    "create_object",
                    r#"{"object":"location","name":"Belfry","location_kind":"tower","description":"Again."}"#,
                ),
            ]),
            text("Ysolde exists."),
            text("No NPCs are left."),
            text("No items are needed."),
            // The first review asks a question instead of completing...
            calls(&[
                ("read_object", r#"{"object":"npc","id":2}"#),
                (
                    "ask_questions",
                    r#"{"questions":["Who stands against Ysolde?"]}"#,
                ),
            ]),
            // ...the Storyteller adds an object for it...
            calls(&[(
                "create_object",
                r#"{"object":"npc","name":"Corvin","location_id":1,"position":"in the doorway","description":"A rival warden.","background":"Wants her post.","motive":"Replace Ysolde."}"#,
            )]),
            text("Added Corvin."),
            // ...and the second review marks everything and completes.
            calls(&[
                (
                    "mark_object_reviewed",
                    r#"{"object":"location","id":1,"reviewed":true}"#,
                ),
                (
                    "mark_object_reviewed",
                    r#"{"object":"location","id":2,"reviewed":true}"#,
                ),
                (
                    "mark_object_reviewed",
                    r#"{"object":"connection","id":1,"reviewed":true}"#,
                ),
                (
                    "mark_object_reviewed",
                    r#"{"object":"group","id":1,"reviewed":true}"#,
                ),
                (
                    "mark_object_reviewed",
                    r#"{"object":"group","id":2,"reviewed":true}"#,
                ),
                (
                    "mark_object_reviewed",
                    r#"{"object":"npc","id":2,"reviewed":true}"#,
                ),
                (
                    "mark_object_reviewed",
                    r#"{"object":"npc","id":3,"reviewed":true}"#,
                ),
                ("core_objects_created", "{}"),
            ]),
        ]
    }

    /// Wait until the world is ready; a failed world never becomes ready.
    async fn wait_until_generated(
        store: &Store,
        world_id: i64,
        events: &mut tokio::sync::broadcast::Receiver<crate::inspection::DevEvent>,
        requests: &Arc<Mutex<Vec<crate::llm::Request>>>,
    ) {
        // Five steps (meta, ask, name, create objects, review) run until the world is
        // ready; a failed world never becomes ready.
        while !store.world_is_ready(world_id).await.unwrap() {
            let waited =
                tokio::time::timeout(std::time::Duration::from_secs(10), events.recv()).await;
            let failure = store.world(world_id).await.unwrap().unwrap().failure;
            if failure.is_some() {
                let seen = requests.lock().unwrap();
                panic!(
                    "the world failed after {} requests: {failure:?}\nlast: {}",
                    seen.len(),
                    seen.last()
                        .map(|request| {
                            let text = shown(request);
                            text[text.len().saturating_sub(1800)..].to_string()
                        })
                        .unwrap_or_default()
                );
            }
            waited.expect("a generation step did not finish").unwrap();
        }
    }

    /// The generated world is ready, named, reviewed and has its player.
    async fn assert_generated_world(store: &Store, member: &PlayerAgent) {
        assert!(
            store
                .next_generation(member.world_id)
                .await
                .unwrap()
                .is_none(),
            "no step is left once the core objects are created"
        );
        let world = store.world(member.world_id).await.unwrap().unwrap();
        assert_eq!(world.name, "The Drowned Bell");
        assert!(world.ready, "reviewed core objects open play");
        assert!(world.failure.is_none());
        let objects = store.review_list(member.world_id).await.unwrap();
        assert_eq!(objects.len(), 7);
        assert!(objects.iter().all(|object| object.reviewed));
        store
            .character_interaction_group_id(member.character_id)
            .await
            .unwrap();
    }

    /// The Questioner's questions, the Storyteller's answers and the summary they make.
    fn assert_generation_questions(
        shown: &[String],
        requests: &Arc<Mutex<Vec<crate::llm::Request>>>,
    ) {
        assert_eq!(shown.len(), 20);
        assert!(shown[0].contains("A drowned city"));
        let prompts = crate::prompts::current().unwrap();
        let sampled = |questions: &[String]| {
            questions
                .iter()
                .filter(|question| shown[0].contains(question.as_str()))
                .count()
        };
        assert_eq!(
            sampled(&prompts.questioner.meta_questions),
            prompts.questioner.sample_size
        );
        assert_eq!(
            sampled(&prompts.questioner.example_questions),
            prompts.questioner.sample_size
        );
        assert!(shown[1].contains("ask_questions") && shown[1].contains("world_summary_complete"));
        // The Storyteller never sees the Questioner's meta-questions.
        assert!(shown[2].contains("Who rules?"));
        assert!(
            prompts
                .questioner
                .meta_questions
                .iter()
                .all(|question| !shown[2].contains(question.as_str()))
        );
        assert!(shown[3].contains("What is feared?"));
        // Only the summary reaches the Questioner, not the Storyteller's answers.
        assert!(shown[6].contains("Summary: a city ruled by tide-wardens."));
        assert!(
            !shown[6].contains("The tide-wardens rule.") && !shown[6].contains("The drowned bell.")
        );

        // Only the Storyteller's first round of answers runs at its own temperature.
        let temperatures: Vec<f32> = requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.sampling.temperature)
            .collect();
        let hot = prompts.storyteller.first_round_temperature;
        assert_eq!(temperatures[..4], [0.0, 0.0, hot, hot]);
        assert!(
            temperatures[4..]
                .iter()
                .all(|temperature| *temperature == 0.0)
        );
    }

    /// The Storyteller creates the objects in stages, seeing what exists.
    fn assert_generation_creation(shown: &[String]) {
        // The Storyteller creates the locations first with creation tools, seeing
        // the one summary and that nothing exists yet.
        assert!(
            shown[8].contains("Use create_object to create each location")
                && shown[8].contains("a city ruled by tide-wardens")
                && shown[8].contains("The world so far (locations: 0, connections: 0, npcs: 0"),
            "{}",
            shown[8]
        );
        // The locations were made apart, so the Storyteller is told exactly which
        // cannot be reached and asked for connections.
        assert!(
            shown[10].contains("These locations cannot be reached from Belfry: Harbor.")
                && shown[10].contains("create connections"),
            "{}",
            shown[10]
        );
        // Then NPCs one at a time, with the marked names without an object as a
        // reminder, until the Storyteller says none are left, then the items.
        assert!(
            shown[12].contains("create the next NPC")
                && shown[12].contains("no object has them yet: Ysolde, Drowned Bell")
                && shown[12].contains("- location 1 Belfry"),
            "{}",
            shown[12]
        );
        assert!(
            shown[14].contains("create the next NPC") && shown[14].contains("- npc 2 Ysolde"),
            "{}",
            shown[14]
        );
        assert!(
            shown[15].contains("create the item types and items"),
            "{}",
            shown[15]
        );
        // A refused call reaches the Storyteller as a tool result it can act on.
        assert!(shown[13].contains("called `Belfry`"), "{}", shown[13]);
    }

    /// The Questioner reviews the objects and its question brings a change back.
    fn assert_generation_review(shown: &[String]) {
        // The Questioner reviews the objects, not the Storyteller's answers.
        assert!(shown[16].contains("- [ ] npc 2 Ysolde") && shown[16].contains("read_object"));
        assert!(!shown[16].contains("The tide-wardens rule."));
        // It is told which marked name has no object, and not the one that has.
        assert!(
            shown[16].contains("no object has them yet: Drowned Bell"),
            "{}",
            shown[16]
        );
        // The Questioner's question sends the Storyteller back to create objects, and it
        // is shown what already exists (a fact, not kept in its chat).
        assert!(
            shown[17].contains("Who stands against Ysolde?"),
            "{}",
            shown[17]
        );
        assert!(
            shown[17].contains("The world so far (locations: 2, connections: 1, npcs: 1")
                && shown[17].contains("- location 1 Belfry")
                && shown[17].contains("- npc 2 Ysolde"),
            "{}",
            shown[17]
        );
        // Interaction groups are implicit: an NPC line shows where it is and who it interacts with.
        assert!(
            shown[17]
                .lines()
                .any(|line| line.starts_with("- npc 2 Ysolde: at Belfry, ")
                    && line.ends_with("interacting with nobody"))
                && !shown[17].contains("- group ")
                && shown[17].contains("- connection 1 Stair: Belfry to Harbor, travel time 5\n"),
            "{}",
            shown[17]
        );
        // The Storyteller's change comes back to the Questioner as the result
        // of its own question, in the same turn.
        assert!(
            shown[19].contains("Added Corvin.")
                && shown[19].contains("Changes to the world:")
                && shown[19].contains("- added npc 3 Corvin")
                && !shown[19].contains("create_object"),
            "{}",
            shown[19]
        );
        // The result is the Storyteller's note of the change; the summary itself
        // is the Questioner's context.
        assert!(
            shown[6].contains("Added who rules and what is feared.")
                && shown[6].contains("The world summary:"),
            "{}",
            shown[6]
        );
        // It is the new summary, once, in the request after the change and not
        // in the request before it.
        assert_eq!(shown[6].matches("a city ruled by tide-wardens").count(), 1);
        assert!(!shown[1].contains("a city ruled by tide-wardens"));
    }

    #[tokio::test]
    async fn a_world_is_generated_from_a_seed_into_reviewed_objects_and_then_opens_play() {
        let db = crate::store::TestDatabase::new("generation-test");
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("maker@example.test", "Maker")
            .await
            .unwrap();
        let member = store
            .create_world_to_generate(&owner, "A drowned city")
            .await
            .unwrap();
        let (scripted, requests) = ScriptedBackend::recording(generation_script());
        let backend = InferenceScheduler::new(scripted, Limits::default()).unwrap();
        // Listen before the worker starts so no step goes unseen.
        let worlds = World::load(&store).await.unwrap();
        let mut events = World::get(&worlds, member.world_id)
            .unwrap()
            .events
            .subscribe();
        let _game = Game::new(
            store.clone(),
            worlds,
            backend.foreground(),
            Limits::default(),
            "scripted".into(),
            Sampling {
                temperature: 0.0,
                ..Default::default()
            },
        );

        wait_until_generated(&store, member.world_id, &mut events, &requests).await;
        assert_generated_world(&store, &member).await;
        let shown: Vec<String> = requests.lock().unwrap().iter().map(shown).collect();
        assert_generation_questions(&shown, &requests);
        assert_generation_creation(&shown);
        assert_generation_review(&shown);
    }

    #[tokio::test]
    async fn a_player_can_open_a_world_being_created_but_nothing_reaches_it() {
        let db = crate::store::TestDatabase::new("generation-refusal");
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("maker@example.test", "Maker")
            .await
            .unwrap();
        let member = store
            .create_world_to_generate(&owner, "A drowned city")
            .await
            .unwrap();
        // No model response is scripted, so the first step fails the world.
        let (scripted, requests) = ScriptedBackend::recording([]);
        let backend = InferenceScheduler::new(scripted, Limits::default()).unwrap();
        let worlds = World::load(&store).await.unwrap();
        let game = Game::new(
            store.clone(),
            worlds,
            backend.foreground(),
            Limits::default(),
            "scripted".into(),
            Sampling::default(),
        );

        let entered = game.enter(member.clone()).await.unwrap_err();
        assert!(format!("{entered:#}").contains("still being created"));
        let spoke = game
            .player_message(member.clone(), "hello")
            .await
            .unwrap_err();
        assert!(format!("{spoke:#}").contains("still being created"));
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .all(|request| { !shown(request).contains("hello") }),
            "refused input reached no model"
        );
    }

    /// Runs a world's generation steps one after another, each an ordinary call that returns when
    /// the step is done, until generation ends (ready or failed) or `stop` refuses the next step.
    /// The game has no worker of its own, so nothing else runs the world's steps and nothing is
    /// left running when this returns.
    async fn run_generation_by_hand<B: Backend + Send + Sync + 'static>(
        store: &Store,
        backend: ScheduledBackend<B>,
        (limits, model, sampling): (Limits, String, Sampling),
        world_id: i64,
        stop: impl Fn(&crate::store::Generation) -> bool,
    ) {
        let world = World::get(&World::load(store).await.unwrap(), world_id).unwrap();
        let no_worlds = Arc::new(std::sync::RwLock::new(std::collections::HashMap::new()));
        let game = Game::new(store.clone(), no_worlds, backend, limits, model, sampling);
        while let Some(generation) = store.next_generation(world_id).await.unwrap() {
            if stop(&generation) {
                break;
            }
            game.run_generation_step(&world, generation).await.unwrap();
        }
    }

    /// A world whose summary is finished and named, ready for the Storyteller
    /// to create its objects.
    async fn saltgate_ready_for_objects(
        name: &str,
    ) -> (crate::store::TestDatabase, Store, crate::store::PlayerAgent) {
        use crate::store::FinishedStep;
        const SALTGATE_SUMMARY: &str = "Saltgate is a smuggler town on an estuary whose tide has stopped             coming in. The Harbor Guild, led by Warden [[Ysolde Varn]] and her clerk [[Tamsin Reed]], blames the smugglers and             wants the channel dredged. The smugglers, led by [[Captain Brannoch]] and his boatswain [[Old Pell]], hide their             cargo in the [[Bell Cellar]] below [[Saltgate Quay]], where a drowned bell rings             against the tide; Brannoch wants the tide to stay wrong because it hides his boats.             Ysolde's brother drowned near the bell and she will not let the cellar stay hidden.             The bell is tended by [[Mother Wick]], who answers to neither side. Players arrive at the quay with a [[Guild writ]] from a distant client who wants the             bell silenced, and must choose between the Guild, the smugglers and their own aims.";
        let db = crate::store::TestDatabase::new(name);
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("maker@example.test", "Maker")
            .await
            .unwrap();
        let member = store
            .create_world_to_generate(
                &owner,
                "A smuggler's port town where something is wrong with the tide.",
            )
            .await
            .unwrap();
        store
            .save_world_summary(member.world_id, SALTGATE_SUMMARY)
            .await
            .unwrap();
        for advance in [
            FinishedStep::MetaQuestionsAnswered,
            FinishedStep::WorldSummaryComplete,
            FinishedStep::Name("Saltgate".into()),
        ] {
            store
                .advance_generation(member.world_id, advance, 0)
                .await
                .unwrap();
        }
        (db, store, member)
    }

    /// How many create and update calls the recorded Storyteller made, and how many creates
    /// named an ID of their own kind: the invented-ID failure.
    async fn count_object_calls(pool: &sqlx::SqlitePool) -> (i64, i64, i64) {
        let bodies: Vec<String> = sqlx::query_scalar("SELECT body FROM recorded_content")
            .fetch_all(pool)
            .await
            .unwrap();
        let (mut creates, mut changes, mut invented) = (0, 0, 0);
        for (name, arguments) in recorded_calls(&bodies) {
            match name.as_str() {
                "update_object" => changes += 1,
                "create_object" => {
                    creates += 1;
                    if names_own_id(&arguments) {
                        invented += 1;
                        println!("INVENTED {name} {arguments}");
                    }
                }
                _ => {}
            }
        }
        (creates, changes, invented)
    }

    /// Every tool call in the recorded contents, as its name and its parsed arguments.
    fn recorded_calls(bodies: &[String]) -> Vec<(String, serde_json::Value)> {
        let mut found = Vec::new();
        for body in bodies {
            let Ok(body) = serde_json::from_str::<serde_json::Value>(body) else {
                continue;
            };
            let Some(calls) = body["content"]["value"].as_array() else {
                continue;
            };
            for call in calls {
                let name = call["name"].as_str().unwrap_or_default().to_string();
                let arguments = call["arguments"]
                    .as_str()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
                if let Some(arguments) = arguments {
                    found.push((name, arguments));
                }
            }
        }
        found
    }

    /// A creation that names an ID of its own: `id`, or its own kind's.
    fn names_own_id(arguments: &serde_json::Value) -> bool {
        let kind = arguments["object"].as_str().unwrap_or_default();
        arguments.get("id").is_some() || arguments.get(format!("{kind}_id")).is_some()
    }

    /// Prints every refused call with its reason, every call, and each plain-text reply.
    async fn print_calls_and_replies(pool: &sqlx::SqlitePool) {
        let reasons: Vec<(i64, String)> = sqlx::query_as(
            "SELECT tool_execution.inference_id, recorded_content.body FROM tool_execution              JOIN recorded_content ON recorded_content.id = tool_execution.result_content_id              WHERE tool_execution.status = 'rejected'",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        for (inference, reason) in reasons {
            println!("REJECTED in inference {inference}: {reason}");
        }
        let calls: Vec<(i64, i64, String, String)> = sqlx::query_as(
            "SELECT tool_execution.inference_id, tool_execution.ordinal, tool_execution.status, recorded_content.body FROM tool_execution              JOIN inference ON inference.id = tool_execution.inference_id              JOIN recorded_content ON recorded_content.id = inference.output",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        for (inference, ordinal, status, body) in calls {
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            let arguments =
                body["content"]["value"][usize::try_from(ordinal).unwrap()]["arguments"]
                    .to_string();
            println!(
                "CALL {inference}/{ordinal} {status}: {}",
                arguments.chars().take(160).collect::<String>()
            );
        }
        let outputs: Vec<(i64, String)> = sqlx::query_as(
            "SELECT inference.id, recorded_content.body FROM inference              JOIN recorded_content ON recorded_content.id = inference.output ORDER BY inference.id",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        for (inference, body) in outputs {
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            if body["content"]["type"] == "Text" {
                println!("TEXT {inference}: {}", body["content"]["value"]);
            }
        }
    }

    /// The Storyteller creating objects on the real model, nothing else: counts what
    /// its create and update calls did. Prints one METRIC line; a creation that names an ID of its own
    /// kind is the invented-ID failure.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU; takes a few minutes"]
    async fn the_real_storyteller_creates_objects_without_naming_ids_of_its_own() {
        let model = DeviceModel::load().await;
        let (shared, name, sampling, limits) = model.parts();
        let observed = model.observed();
        let (db, store, member) = saltgate_ready_for_objects("real-objects").await;
        let backend = InferenceScheduler::new(shared, limits).unwrap();
        run_generation_by_hand(
            &store,
            backend.foreground(),
            (limits, name, sampling),
            member.world_id,
            |generation| generation.stage != crate::store::GenerationStage::CreateObjects,
        )
        .await;

        if let Some(first) = observed.lock().unwrap().first() {
            println!(
                "FIRST OBJECT PROMPT ({} tokens)
{}",
                first.tokens.len(),
                first.prompt
            );
        }
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.path().display()))
            .await
            .unwrap();
        let (creates, changes, invented) = count_object_calls(&pool).await;
        let (replies, capped, output_tokens): (i64, i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(output_tokens >= 1000), 0), COALESCE(SUM(output_tokens), 0)              FROM inference WHERE output_tokens IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let rejected: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_execution WHERE status = 'rejected'")
                .fetch_one(&pool)
                .await
                .unwrap();
        print_calls_and_replies(&pool).await;
        let world = store.world(member.world_id).await.unwrap().unwrap();
        let objects = store.review_list(member.world_id).await.unwrap();
        let count = |kind: &str| objects.iter().filter(|entry| entry.kind == kind).count();
        println!(
            "METRIC replies={replies} capped={capped} output_tokens={output_tokens} creates={creates} changes={changes} invented_own_id={invented} rejected_calls={rejected} locations={} connections={} groups={} npcs={} item_types={} items={} failure={:?}",
            count("location"),
            count("connection"),
            count("group"),
            count("npc"),
            count("item_type"),
            count("item"),
            world.failure
        );
        assert!(world.failure.is_none(), "{:?}", world.failure);
        assert!(count("location") > 0 && count("group") > 0 && count("npc") > 0);
        // A refused call, including an update that changes nothing, is the model writing
        // invalid output; the metrics above are printed first so the run can be read.
        assert_no_rejected_output(&store).await;
    }

    /// The object phases on the real model: from a finished summary the
    /// Storyteller creates the objects with its tools and the Questioner
    /// reviews them. Prints what was made and both chats. Not part of the
    /// device suite: a run takes several minutes.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU; takes several minutes"]
    async fn the_real_model_creates_and_reviews_core_objects_from_a_summary() {
        real_core_object_phases(false).await;
    }

    /// The Questioner's review on the real model: part of the world is already
    /// built and the rest is missing, so the review has to notice that and ask
    /// the Storyteller to add it before it can complete the phase.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU; takes several minutes"]
    async fn the_real_model_questioner_catches_what_the_storyteller_left_out() {
        real_core_object_phases(true).await;
    }

    /// With `leave_gaps` the Storyteller's creating of objects is replaced by a partial
    /// world, so the first thing that happens is the Questioner's review.
    async fn real_core_object_phases(leave_gaps: bool) {
        use crate::store::{Fields, FinishedStep, ObjectKind};
        let model = DeviceModel::load().await;
        let (shared, name, sampling, limits) = model.parts();
        let observed = model.observed();
        let (_db, store, member) = saltgate_ready_for_objects("real-generation").await;
        if leave_gaps {
            let quay = store
                .create_object(
                    member.world_id,
                    ObjectKind::Location,
                    &Fields {
                        name: Some("Saltgate Quay".into()),
                        location_kind: Some("village".into()),
                        description: Some("A smuggler town on a still estuary.".into()),
                        ..Fields::default()
                    },
                )
                .await
                .unwrap()
                .id;
            store
                .create_object(
                    member.world_id,
                    ObjectKind::Npc,
                    &Fields {
                        name: Some("Ysolde Varn".into()),
                        location_id: Some(quay),
                        description: Some("A stern Guild warden.".into()),
                        background: Some("Her brother drowned near the bell.".into()),
                        motive: Some("Dredge the channel.".into()),
                        ..Fields::default()
                    },
                )
                .await
                .unwrap();
            store
                .advance_generation(member.world_id, FinishedStep::ObjectsCreated, 0)
                .await
                .unwrap();
        }
        let backend = InferenceScheduler::new(shared, limits).unwrap();
        run_generation_by_hand(
            &store,
            backend.foreground(),
            (limits, name, sampling),
            member.world_id,
            |_| false,
        )
        .await;

        let world = store.world(member.world_id).await.unwrap().unwrap();
        println!(
            "WORLD {} ready={} failure={:?}",
            world.name, world.ready, world.failure
        );
        for entry in store.review_list(member.world_id).await.unwrap() {
            println!(
                "OBJECT [{}] {} {}",
                if entry.reviewed { "x" } else { " " },
                entry.kind,
                entry.name
            );
        }
        for role in ["questioner", "storyteller"] {
            let agent = store.role_agent(member.world_id, role).await.unwrap();
            let chat = store.agent_chat(agent).await.unwrap();
            let prompt_parts = store.history_live_prompt_parts(chat, None).await.unwrap();
            let request = store
                .request_for_prompt_parts(agent, &prompt_parts, Sampling::default())
                .await
                .unwrap();
            println!(
                "CHAT {role}
{}",
                shown(&request)
            );
        }
        // What the model was actually sent in the review: the first and last
        // prompts that carry the Questioner's review tools.
        {
            let prompts = observed.lock().unwrap();
            let review: Vec<_> = prompts
                .iter()
                .filter(|seen| seen.prompt.contains("core_objects_created"))
                .collect();
            println!("REVIEW PROMPTS {}", review.len());
            for (label, seen) in [("FIRST", review.first()), ("LAST", review.last())] {
                if let Some(seen) = seen {
                    println!(
                        "{label} REVIEW PROMPT ({} tokens)
{}",
                        seen.tokens.len(),
                        seen.prompt
                    );
                }
            }
            if let Some(seen) = prompts
                .iter()
                .rev()
                .find(|seen| seen.prompt.contains("\"name\": \"create_object\""))
            {
                println!(
                    "LAST STORYTELLER PROMPT ({} tokens)
{}",
                    seen.tokens.len(),
                    seen.prompt
                );
            }
        }
        assert!(world.failure.is_none(), "{:?}", world.failure);
        assert!(world.ready);
        assert_no_rejected_output(&store).await;
        if leave_gaps {
            let agent = store
                .role_agent(member.world_id, "storyteller")
                .await
                .unwrap();
            let chat = store.agent_chat(agent).await.unwrap();
            let prompt_parts = store.history_live_prompt_parts(chat, None).await.unwrap();
            let chat = shown(
                &store
                    .request_for_prompt_parts(agent, &prompt_parts, Sampling::default())
                    .await
                    .unwrap(),
            );
            assert!(
                chat.contains("The Questioner reviewed the world and asks"),
                "the review should have sent the Storyteller back to add what was missing"
            );
        }
    }

    /// A world generated from a seed by the real model, start to finish. Stops
    /// early if the Questioner keeps asking through 24 requests, and prints every
    /// request the Questioner received so a stuck loop can be read as the model
    /// saw it. Not part of the device suite: a run takes many minutes.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU; takes many minutes"]
    async fn a_world_is_generated_from_a_seed_by_the_real_model() {
        let model = DeviceModel::load().await;
        let (shared, name, sampling, limits) = model.parts();
        let db = crate::store::TestDatabase::new("real-generation-seed");
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("maker@example.test", "Maker")
            .await
            .unwrap();
        let member = store
            .create_world_to_generate(
                &owner,
                "A smuggler's port town where something is wrong with the tide.",
            )
            .await
            .unwrap();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recording = Recording {
            model: shared,
            requests: Arc::clone(&requests),
        };
        let backend = InferenceScheduler::new(recording, limits).unwrap();
        let asks = |requests: &[crate::llm::Request]| {
            requests
                .iter()
                .filter(|request| {
                    request
                        .tools
                        .iter()
                        .any(|tool| tool.name == "world_summary_complete")
                })
                .count()
        };
        // A step that never ends the summary phase is stopped after 24 asks rather than run on.
        run_generation_by_hand(
            &store,
            backend.foreground(),
            (limits, name, sampling),
            member.world_id,
            |_| asks(&requests.lock().unwrap()) >= 24,
        )
        .await;

        let world = store.world(member.world_id).await.unwrap().unwrap();
        println!(
            "WORLD {} ready={} failure={:?}",
            world.name, world.ready, world.failure
        );
        for entry in store.review_list(member.world_id).await.unwrap() {
            println!(
                "OBJECT [{}] {} {}",
                if entry.reviewed { "x" } else { " " },
                entry.kind,
                entry.name
            );
        }
        for role in ["questioner", "storyteller"] {
            let agent = store.role_agent(member.world_id, role).await.unwrap();
            let chat = store.agent_chat(agent).await.unwrap();
            let prompt_parts = store.history_live_prompt_parts(chat, None).await.unwrap();
            let request = store
                .request_for_prompt_parts(agent, &prompt_parts, Sampling::default())
                .await
                .unwrap();
            println!("CHAT {role}\n{}", shown(&request));
        }
        assert!(world.failure.is_none(), "{:?}", world.failure);
        assert!(
            world.ready,
            "the Questioner never finished the summary phase"
        );
        assert_no_rejected_output(&store).await;
    }

    /// Real-model check of what a summary keeps. The history is the Questioner's
    /// stuck turn from a recorded world generation: its instruction, then
    /// repeated `ask_questions` calls the game rejected. The summary replaces
    /// the older part of the turn, so it has to carry the task in progress, not
    /// treat the rejected drafts as questions already asked.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn a_summary_of_a_stuck_tool_loop_keeps_the_task_in_progress() {
        let model = DeviceModel::load().await;
        let summary = summarize_a_stuck_tool_loop(&model).await;
        assert!(
            summary.to_lowercase().contains("question"),
            "the summary must carry the questions the agent still has to ask"
        );
    }

    /// A Storyteller fixing the objects the Questioner asked about, part way through its turn
    /// (captured from a real world generation): the request, then object changes, the last of
    /// which was cut off by the length limit.
    /// The Questioner's five questions of the captured Saltgate response to questions.
    fn saltgate_fix_questions() -> Vec<String> {
        [
            "How exactly do players get from the Bell Cellar to The Stagnant Pool? Is there a specific mechanism, such as the drowned bell or a hidden passage, that connects them?",
            "What specific actions or consequences does the 'Guild writ' have when used? Does it grant immediate authority, trigger an investigation, or require a specific ritual to activate?",
            "How does the 'Smuggler's Boat' function in the game mechanics? Is it a physical object players can use to travel, a tool for stealth, or a plot device that appears only under certain conditions?",
            "Where exactly do the six groups (Harbor Guild, Brannoch's crew, Mother Wick's congregation, Quay workers, Corrupt Official's entourage, and Scavengers) congregate or operate? Do they have specific locations or interaction points that players must visit?",
            "How does the 'Corrupt Official' interact with the other groups, and what specific role do they play in the conflict between the Guild and the smugglers?",
        ]
        .map(String::from)
        .to_vec()
    }

    fn the_storytellers_captured_response_to_questions() -> Vec<Message> {
        use crate::llm::{MessageContent, ToolCall};
        use crate::store::MessageOrigin;
        let questions = saltgate_fix_questions()
            .iter()
            .map(|question| format!("- {question}"))
            .collect::<Vec<_>>()
            .join("\n");
        let request = crate::prompts::current()
            .unwrap()
            .storyteller
            .fix_request
            .replace("{questions}", &questions);
        let call = |id: &str, arguments: &str| Message {
            role: Role::Assistant,
            origin: MessageOrigin::Conversation,
            content: MessageContent::ToolCalls(vec![ToolCall {
                id: id.into(),
                name: "update_object".into(),
                arguments: arguments.into(),
            }]),
            reasoning: String::new(),
        };
        let result = |id: &str, content: &str| Message {
            role: Role::Tool,
            origin: MessageOrigin::Conversation,
            content: MessageContent::ToolResult {
                tool_call_id: id.into(),
                content: content.into(),
            },
            reasoning: String::new(),
        };
        vec![
            Message::text(Role::User, &request),
            call(
                "c1",
                r#"{"object":"connection","id":2,"description":"A submerged, rusted iron pipe runs from the Bell Cellar down into The Stagnant Pool. The drowned bell hangs at the bottom of this pipe. To travel from the Cellar to the Pool, one must ring the bell. The sound creates a vacuum that pulls the oily water up the pipe, forming a temporary, unstable bridge. The bridge lasts only 10 minutes and collapses if the bell is not rung again."}"#,
            ),
            result("c1", "Changed connection 2."),
            call(
                "c2",
                r#"{"object":"item_type","id":1,"description":"A Guild Writ is a legal document from a distant client authorizing the bearer to command the Harbor Guild's workers to clear debris, repair docks, move cargo or cut through non-magical barriers. It cannot force the bearer to fight the smugglers; if used to attack them the workers refuse and the Guild names the bearer a traitor. Using it to defend against smugglers is read as provocation and the Guild raids the Bell Cellar."}"#,
            ),
            result("c2", "Changed item_type 1."),
            call(
                "c3",
                r#"{"object":"item_type","id":2,"description":"A Smuggler's Boat is a small, flat-bottomed vessel built to cross the stagnant, oily water of the estuary. It is a physical object players can use to travel, but it cannot be launched from the sludge unless the bell has been rung or its owner's key is used."}"#,
            ),
            result(
                "c3",
                "The reply reached its length limit before this call was complete, so it was not run.",
            ),
        ]
    }

    /// The objects of that world that the captured turn refers to, by the ids it uses.
    async fn create_saltgate_objects(store: &Store, world_id: i64) {
        use crate::store::{Fields, ObjectKind};
        let location = async |name: &str, kind: &str, description: &str| {
            store
                .create_object(
                    world_id,
                    ObjectKind::Location,
                    &Fields {
                        name: Some(name.into()),
                        location_kind: Some(kind.into()),
                        description: Some(description.into()),
                        ..Fields::default()
                    },
                )
                .await
                .unwrap()
                .id
        };
        // The name the summary marks, so no marked name lacks an object.
        let town = location(
            "Saltgate Quay",
            "town",
            "A smuggler town on a still estuary.",
        )
        .await;
        let cellar = location("Bell Cellar", "cellar", "A damp cellar below the quay.").await;
        let pool = location(
            "The Stagnant Pool",
            "pool",
            "An oily pool beyond the cellar.",
        )
        .await;
        for (name, from, to) in [
            ("Path to Bell Cellar", town, cellar),
            ("Bell to Pool", cellar, pool),
        ] {
            store
                .create_object(
                    world_id,
                    ObjectKind::Connection,
                    &Fields {
                        name: Some(name.into()),
                        from_id: Some(from),
                        to_id: Some(to),
                        travel_time: Some(10),
                        description: Some("A way between the two.".into()),
                        ..Fields::default()
                    },
                )
                .await
                .unwrap();
        }
        // Six NPCs, each in an interaction group of its own, as in the captured world.
        for (name, at, position) in [
            ("Ysolde Varn", town, "on the quay steps"),
            ("Tamsin Reed", town, "at the Guild desk on the quay"),
            ("Captain Brannoch", cellar, "by the stacked cargo"),
            ("Old Pell", cellar, "at the cellar stairs"),
            ("Mother Wick", cellar, "beside the drowned bell"),
            ("Corrupt Official", town, "by the quay gate"),
        ] {
            store
                .create_object(
                    world_id,
                    ObjectKind::Npc,
                    &Fields {
                        name: Some(name.into()),
                        location_id: Some(at),
                        position: Some(position.into()),
                        description: Some("A person of Saltgate.".into()),
                        background: Some("Born in Saltgate.".into()),
                        motive: Some("Get through the week.".into()),
                        ambition: Some("A quieter life.".into()),
                        sheet: Some(serde_json::json!({
                            "hp": "4/4",
                            "str": "10/10",
                            "dex": "10/10",
                            "wil": "10/10",
                        })),
                        ..Fields::default()
                    },
                )
                .await
                .unwrap();
        }
        for name in ["Guild writ", "Smuggler's Boat"] {
            store
                .create_object(
                    world_id,
                    ObjectKind::ItemType,
                    &Fields {
                        name: Some(name.into()),
                        description: Some("To be described.".into()),
                        stats: Some(serde_json::json!({"weight": 1})),
                        ..Fields::default()
                    },
                )
                .await
                .unwrap();
        }
    }

    /// Only the summary of its history is left when the Storyteller carries on with the captured
    /// response to the Questioner's questions. It must still end as it was told, with a note on what it changed instead of an
    /// essay (seen: 700 words, no changes made). Counts the closing replies by length.
    /// `CAIRNWORLD_REPEATS` varies the seed. Known failing; see plans/agent-tuning.md.
    #[tokio::test]
    #[ignore = "open requirement: after compaction the Storyteller ends its response to the Questioner's questions with a short note (plans/agent-tuning.md); needs a CUDA GPU"]
    async fn after_compaction_the_storyteller_ends_its_response_to_questions_with_a_short_note() {
        let model = DeviceModel::load().await;
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let mut lengths = Vec::new();
        for repeat in 0..repeats {
            let (_db, store, member) = saltgate_ready_for_objects("compaction-continue").await;
            create_saltgate_objects(&store, member.world_id).await;
            let agent = store
                .role_agent(member.world_id, "storyteller")
                .await
                .unwrap();
            compact_history(
                &model,
                &store,
                agent,
                the_storytellers_captured_response_to_questions(),
                repeat,
            )
            .await;
            let (_backend, game, world) =
                storyteller_game(&model, &store, member.world_id, repeat).await;
            // A turn that never settles on a reply (the chat's inference limit) is a failure to
            // count, not a reason to stop measuring. The game's own refusal of a cut-off call is
            // not a note the Storyteller wrote.
            let words = match game.storyteller_continues_objects(&world).await {
                Ok(reply) if !reply.starts_with("The reply reached its length limit") => {
                    println!("===== CLOSING REPLY\n{reply}");
                    reply.split_whitespace().count()
                }
                Ok(reply) => {
                    println!("===== CLOSING REPLY (cut off)\n{reply}");
                    usize::MAX
                }
                Err(error) => {
                    println!("===== NO REPLY: {error:#}");
                    usize::MAX
                }
            };
            // Repeating an update that changes nothing is a refused call: a failed run too.
            if let Some(problem) = rejected_output(&store).await {
                println!("===== INVALID OUTPUT: {problem}");
                lengths.push(usize::MAX);
            } else {
                lengths.push(words);
            }
        }
        let short = lengths
            .iter()
            .filter(|words| (10..=60).contains(*words))
            .count();
        println!("CLOSING REPLY WORDS {lengths:?}: {short}/{repeats} of 10 to 60 words");
        assert_eq!(
            short as u64, repeats,
            "the closing replies were not short notes"
        );
    }

    /// A game over the real model for one world, with the sampling seed moved by `repeat`.
    async fn storyteller_game(
        model: &DeviceModel,
        store: &Store,
        world_id: i64,
        repeat: u64,
    ) -> (
        InferenceScheduler<impl Backend>,
        Arc<Game<impl Backend + Send + Sync + 'static>>,
        Arc<World>,
    ) {
        let (shared, name, sampling, limits) = model.parts();
        let backend = InferenceScheduler::new(shared, limits).unwrap();
        let sampling = Sampling {
            seed: sampling.seed.map(|seed| seed + repeat),
            ..sampling
        };
        let world = World::get(&World::load(store).await.unwrap(), world_id).unwrap();
        let game = Game::new(
            store.clone(),
            Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            backend.foreground(),
            limits,
            name,
            sampling,
        );
        (backend, game, world)
    }

    /// The Storyteller responding to the Questioner's questions in one turn on the Saltgate
    /// world: no compaction, no Questioner, so a change to `fix_request` is tested by itself.
    /// Each case is a fresh world. A good turn ends with a note of 10 to 60 words and makes no
    /// call the game refuses. Prints what each case changed and every refusal.
    /// `CAIRNWORLD_REPEATS` varies the seed.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU; about a minute per case"]
    async fn the_storyteller_responds_to_the_questioners_questions_in_one_turn() {
        let model = DeviceModel::load().await;
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        // The small cases first: they show quickly whether a turn can end with no change.
        let cases: [(&str, Vec<String>); 3] = [
            (
                "where groups are",
                vec!["Where exactly do the six groups congregate?".into()],
            ),
            (
                "stats of groups",
                vec!["What are the stats of each group?".into()],
            ),
            ("the five questions", saltgate_fix_questions()),
        ];
        let mut failures = Vec::new();
        for repeat in 0..repeats {
            for (label, questions) in &cases {
                let (_db, store, member) =
                    saltgate_ready_for_objects("response-to-questions").await;
                create_saltgate_objects(&store, member.world_id).await;
                let (_backend, game, world) =
                    storyteller_game(&model, &store, member.world_id, repeat).await;
                let reply = game.storyteller_answers(&world, questions).await;
                let made: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM tool_execution WHERE status = 'completed'",
                )
                .fetch_one(&store.pool())
                .await
                .unwrap();
                let refused = rejected_output(&store).await;
                let words = reply.as_ref().map(|text| text.split_whitespace().count());
                println!(
                    "===== CASE {label} (seed +{repeat}): {made} calls done, reply {words:?} words\n{}",
                    match &reply {
                        Ok(text) => text.clone(),
                        Err(error) => format!("NO REPLY: {error:#}"),
                    }
                );
                if let Some(problem) = &refused {
                    println!("===== REFUSED in {label}: {problem}");
                }
                if refused.is_some() || !matches!(words, Ok(10..=60)) {
                    failures.push(format!("{label} (seed +{repeat})"));
                }
            }
        }
        println!("STORYTELLER RESPONSES NOT GOOD: {failures:?}");
        assert!(failures.is_empty(), "turns not good: {failures:?}");
    }

    /// What a compaction summary of that turn keeps of how to answer, read from the summary
    /// alone. A cheap look at the summaries; the test above is the requirement.
    #[tokio::test]
    #[ignore = "a measurement; needs a CUDA GPU"]
    async fn a_summary_of_the_storytellers_response_to_questions_mentions_a_note() {
        let model = DeviceModel::load().await;
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let mut mentions = 0;
        for repeat in 0..repeats {
            let summary = summarize_history(
                &model,
                "compaction-response-to-questions",
                the_storytellers_captured_response_to_questions(),
                repeat,
            )
            .await;
            if summary.to_lowercase().contains("note") {
                mentions += 1;
            }
        }
        println!("SUMMARIES mentioning a note: {mentions}/{repeats}");
    }

    /// The Questioner's role and tools lead its normal requests. The summary
    /// request is built from them, and has to come back as text: given the
    /// tools, the model calls one instead of summarizing.
    async fn summarize_a_stuck_tool_loop(model: &DeviceModel) -> String {
        use crate::llm::{MessageContent, ToolCall};
        use crate::store::MessageOrigin;
        let ask = crate::prompts::current()
            .unwrap()
            .questioner
            .ask_request
            .clone();
        let say = |role, text: &str| Message::text(role, text);
        let mut history = vec![
            say(
                Role::User,
                "Seed prompt for the world: A smuggler's port town where something is wrong with \
                 the tide.\n\nBefore you ask anything, answer each of these briefly:\n- What does \
                 each involved party want, fear, and refuse to sacrifice?\n- What makes the \
                 central conflict arise from incompatible goals?",
            ),
            say(
                Role::Assistant,
                "Each party wants the tide back to normal for a different reason. The smugglers \
                 fear losing their hidden channels, the harbor guild fears losing its monopoly, \
                 and the cult wants the tide to stay wrong. The conflict is real because no two \
                 of them can be satisfied at once.",
            ),
            say(Role::User, &ask),
        ];
        let questions = r#"{"questions":"[\"What is the specific nature of the 'wrong' tide?\"]\n[\"Who stands to gain or lose the most if the tide returns to normal?\"]"}"#;
        for attempt in 0..6 {
            let id = format!("attempt-{attempt}");
            history.push(Message {
                role: Role::Assistant,
                origin: MessageOrigin::Conversation,
                content: MessageContent::ToolCalls(vec![ToolCall {
                    id: id.clone(),
                    name: "ask_questions".into(),
                    arguments: questions.into(),
                }]),
                reasoning: String::new(),
            });
            history.push(Message {
                role: Role::Tool,
                origin: MessageOrigin::Conversation,
                content: MessageContent::ToolResult {
                    tool_call_id: id,
                    content: "Tool arguments were rejected: parsing ask_questions arguments: \
                              invalid type: string \"[\\\"What is the specific nature of the \
                              'wrong' tide?\\\"]\", expected a sequence at line 1 column 96"
                        .into(),
                },
                reasoning: String::new(),
            });
        }
        summarize_history(model, "compaction-stuck-loop", history, 0).await
    }

    /// The summary the real model writes when `history` has to be compacted because a request
    /// overflowed the context. `repeat` varies the seed.
    async fn summarize_history(
        model: &DeviceModel,
        name: &str,
        history: Vec<Message>,
        repeat: u64,
    ) -> String {
        let db = crate::store::TestDatabase::new(name);
        let store = Store::open(db.path()).await.unwrap();
        let world = store.create_world("test").await.unwrap();
        let agent = store.create_agent(world).await.unwrap();
        compact_history(model, &store, agent, history, repeat).await
    }

    /// Puts `history` into the agent's chat and compacts it as the game does after a request
    /// overflowed; returns the summary the real model wrote.
    async fn compact_history(
        model: &DeviceModel,
        store: &Store,
        agent: i64,
        history: Vec<Message>,
        repeat: u64,
    ) -> String {
        let (shared, _, sampling, limits) = model.parts();
        let sampling = Sampling {
            seed: sampling.seed.map(|seed| seed + repeat),
            ..sampling
        };
        for message in &history {
            store.append_message(agent, message).await.unwrap();
        }
        let chat = store.agent_chat(agent).await.unwrap();
        store
            .enqueue_capacity_compaction(
                chat,
                4255,
                None,
                crate::store::CompactionPolicy {
                    chat_turn_id: None,
                    compact_before_next_input_tokens: limits.compact_before_next_input_tokens,
                    sampling: &sampling,
                    model: "dev-qwen35",
                    ending_tools: &[],
                },
            )
            .await
            .unwrap();
        let job = store.pending_compaction(agent).await.unwrap().unwrap();
        crate::compaction::run(
            store,
            &shared,
            &job,
            Limits {
                keep_raw_messages: 8,
                ..limits
            },
            tokio::sync::broadcast::channel(256).0,
        )
        .await
        .unwrap();
        let summary = store.latest_summary(agent).await.unwrap().unwrap();
        println!(
            "===== SUMMARY (raw messages kept: {})\n{}",
            summary.retained_messages, summary.content
        );
        summary.content
    }

    #[tokio::test]
    async fn the_storyteller_never_sees_a_replaced_summary_and_developer_mode_labels_the_side_inference()
     {
        let db = crate::store::TestDatabase::new("generation-aside-test");
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("maker@example.test", "Maker")
            .await
            .unwrap();
        let member = store
            .create_world_to_generate(&owner, "A drowned city")
            .await
            .unwrap();
        store
            .set_developer_mode(owner.id, member.world_id, true)
            .await
            .unwrap();
        let call = |name: &str, arguments: &str| {
            response(Content::ToolCalls(vec![ToolCall {
                id: name.into(),
                name: name.into(),
                arguments: arguments.into(),
            }]))
        };
        let text = |text: &str| response(Content::Text(text.into()));
        let (scripted, requests) = ScriptedBackend::recording([
            text("Meta answers."),
            call("ask_questions", r#"{"questions":["Q one?"]}"#),
            text("Answer one."),
            text("SUMMARY-ONE"),
            text("NOTE-ONE"),
            call("ask_questions", r#"{"questions":["Q two?"]}"#),
            text("Answer two."),
            text("SUMMARY-TWO"),
            text("NOTE-TWO"),
            call("world_summary_complete", "{}"),
            text("The Drowned Bell"),
        ]);
        let backend = InferenceScheduler::new(scripted, Limits::default()).unwrap();
        let worlds = World::load(&store).await.unwrap();
        let mut events = World::get(&worlds, member.world_id)
            .unwrap()
            .events
            .subscribe();
        let _game = Game::new(
            store.clone(),
            worlds,
            backend.foreground(),
            Limits::default(),
            "scripted".into(),
            Sampling {
                temperature: 0.0,
                ..Default::default()
            },
        );
        // The scripted responses end with the name; the world fails after that.
        while store.world(member.world_id).await.unwrap().unwrap().name == "Unnamed world" {
            tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
                .await
                .expect("a generation step did not finish")
                .unwrap();
        }

        let summary_request = crate::prompts::current()
            .unwrap()
            .storyteller
            .summary_request
            .clone();
        let shown: Vec<String> = requests.lock().unwrap().iter().map(shown).collect();
        assert_eq!(shown.len(), 11);
        // Request 3 is the first summary, asked beside the chat; request 6 is
        // the second round's answer and sees only the first summary, once.
        assert!(shown[3].contains(&summary_request));
        assert!(shown[6].contains("Q two?") && shown[6].contains("Answer one."));
        assert_eq!(shown[6].matches("SUMMARY-ONE").count(), 1);
        assert!(!shown[6].contains(&summary_request));
        // The second summary sees the first, once, and none of the second.
        assert_eq!(shown[7].matches("SUMMARY-ONE").count(), 1);
        assert!(!shown[7].contains("SUMMARY-TWO"));
        // The note of the change sees the new summary.
        assert_eq!(shown[8].matches("SUMMARY-TWO").count(), 1);
        // The name sees only the latest.
        assert_eq!(shown[10].matches("SUMMARY-TWO").count(), 1);
        assert!(!shown[10].contains("SUMMARY-ONE"));

        // Developer Mode lists each side inference in the Storyteller's history.
        let storyteller = store
            .world_agents(owner.id, member.world_id)
            .await
            .unwrap()
            .into_iter()
            .find(|agent| agent.role == "storyteller")
            .unwrap();
        let entries = store
            .chat_entries(owner.id, member.world_id, storyteller.chat_id, 100)
            .await
            .unwrap();
        let asides: Vec<String> = entries
            .iter()
            .filter_map(|entry| match entry {
                crate::inspection::RawHistoryEntry::Inference {
                    aside: Some(MessageContent::Text(text)),
                    ..
                } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            asides,
            ["SUMMARY-ONE", "NOTE-ONE", "SUMMARY-TWO", "NOTE-TWO"]
        );
    }

    #[tokio::test]
    async fn player_prompt_allows_a_silent_finish_after_a_player_visible_result() {
        let (backend, _) = ScriptedBackend::recording([]);
        let (game, _store, _db, member) = blank_opening_game(backend).await;
        let prompt = game.player_prompt(&member, false).await.unwrap();
        let MessageContent::Text(text) = prompt.content else {
            panic!("player prompt must be text")
        };
        assert!(
            text.contains("An empty response ends the turn"),
            "the player agent needs the general silent-finish rule: {text}"
        );
        assert!(
            !text.contains("Ask what the player wants to do next"),
            "the prompt must not force filler after a player-visible result: {text}"
        );
        assert!(
            text.contains("explicitly asks to roll that exact step"),
            "beginning play must not be interpreted as an omitted character-creation roll: {text}"
        );
    }

    #[tokio::test]
    async fn ready_to_begin_delivers_narration_then_allows_a_silent_player_finish() {
        let (backend, requests) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "ready-1".into(),
                name: "ready_to_begin".into(),
                arguments: "{}".into(),
            }])),
            // The scene goes to the NPCs; the entrance gives the character the
            // scene and everyone else their arrival.
            narrate("The hut stands silent."),
            tool_call(
                "narrate_actor_and_others",
                serde_json::json!({
                    "actor_text": "The charcoal hut is quiet.",
                    "others_text": "The Adventurer ducks inside.",
                }),
            ),
            // The player's agent, finishing its creation turn.
            response(Content::Text(String::new())),
            // Mara and Toma hear both and have nothing to add.
            do_nothing(),
            do_nothing(),
        ]);
        let (game, store, _db, member) = blank_opening_game(backend).await;
        let creation = store
            .begin_chat_turn(member.world_id, "complete creation")
            .await
            .unwrap();
        store
            .roll_hit_protection(&member, creation.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&member, creation.id, None)
            .await
            .unwrap();
        let _connection = game.connect(&member).await.unwrap();

        game.player_message(member.clone(), "Begin play.")
            .await
            .unwrap();
        wait_for_npc_work_of(&game, &store, &member).await;

        let chat = store.player_chat(&member).await.unwrap();
        let narrations: Vec<&str> = chat
            .iter()
            .filter(|entry| entry.role == Role::Narration)
            .map(|entry| entry.text.as_str())
            .collect();
        assert_eq!(
            narrations,
            ["The charcoal hut is quiet."],
            "the entering character gets the scene, not the NPCs' copy or the arrival"
        );
        for npc in ["Mara", "Toma"] {
            assert_eq!(
                narrated_to_npc(&store, npc).await,
                ["The hut stands silent.", "The Adventurer ducks inside."],
                "{npc} was told the scene, then the arrival"
            );
        }
        let interaction_group = store
            .character_interaction_group_id(member.character_id)
            .await
            .unwrap();
        assert!(
            store
                .interaction_group_scene_narrated(interaction_group)
                .await
                .unwrap()
        );
        assert!(
            !chat
                .iter()
                .any(|entry| entry.role == Role::Assistant && entry.text.is_empty()),
            "the silent completion must not become a blank player-chat entry"
        );
        {
            let requests = requests.lock().unwrap();
            // The player's call, two GM turns, then the player settling.
            let final_request = &requests[3];
            assert!(matches!(
                final_request.messages.as_slice(),
                messages if messages.windows(2).any(|pair| matches!(
                    pair,
                    [
                        Message { content: MessageContent::ToolResult { content, .. }, .. },
                        Message { role: Role::Narration, content: MessageContent::Text(narration), .. },
                    ] if content == "Character creation complete."
                        && narration == "The charcoal hut is quiet."
                ))
            ));
        }
        assert!(
            game.opening_complete(&member).await.unwrap(),
            "a durable silent completion must prevent reopening character creation"
        );
    }

    /// The GM is not told about the setting and its tools work as described;
    /// delivery shares the account among the player characters.
    #[tokio::test]
    async fn sharing_gives_every_player_the_detailed_account_and_leaves_private_narration_alone() {
        for (shares, second_hears) in [
            (true, "From the rock you see three guards."),
            (false, "The adventurer climbs the rock."),
        ] {
            let scene = speech_scene_with_rules(
                Limits::default(),
                GameSettings {
                    characters_share_narration: shares,
                    ..GameSettings::default()
                },
            )
            .await;
            look_and_narrate(
                &scene,
                tool_call(
                    "narrate_actor_and_others",
                    serde_json::json!({
                        "actor_text": "From the rock you see three guards.",
                        "others_text": "The adventurer climbs the rock.",
                    }),
                ),
                quiet(2),
            )
            .await;
            assert_eq!(
                narrations(&scene.store, &scene.first).await,
                ["From the rock you see three guards."]
            );
            assert_eq!(
                narrations(&scene.store, &scene.second).await,
                [second_hears],
                "sharing {shares}"
            );
            // The NPCs are not players: they keep the briefer account.
            for npc in ["Mara", "Toma"] {
                assert_eq!(
                    narrated_to_npc(&scene.store, npc).await,
                    ["The adventurer climbs the rock."]
                );
            }
            let request = scene
                .requests
                .lock()
                .unwrap()
                .iter()
                .find(|request| {
                    request
                        .tools
                        .iter()
                        .any(|tool| tool.name == "approve_action")
                })
                .map(|request| serde_json::to_string(&request.messages).unwrap())
                .unwrap();
            assert!(
                !request.contains("same detailed narration") && !request.contains("more briefly"),
                "the GM is not told about the setting: {request}"
            );
        }

        // Narration addressed to chosen characters stays with them.
        let scene = speech_scene().await;
        look_and_narrate(
            &scene,
            tool_call(
                "narrate_characters",
                serde_json::json!({
                    "character_ids": [scene.first.character_id],
                    "text": "Only you notice the draught.",
                }),
            ),
            quiet(0),
        )
        .await;
        assert_eq!(
            narrations(&scene.store, &scene.first).await,
            ["Only you notice the draught."]
        );
        assert!(narrations(&scene.store, &scene.second).await.is_empty());
        assert!(
            crate::settings::Settings::load()
                .unwrap()
                .game
                .characters_share_narration,
            "characters share the narration unless configured otherwise"
        );
    }

    #[tokio::test]
    async fn a_character_entering_a_interaction_group_whose_scene_is_known_is_only_introduced() {
        let (backend, requests) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "ready-1".into(),
                name: "ready_to_begin".into(),
                arguments: "{}".into(),
            }])),
            tool_call(
                "narrate_actor_and_others",
                serde_json::json!({
                    "actor_text": "The charcoal hut is quiet.",
                    "others_text": "The Adventurer ducks inside.",
                }),
            ),
            response(Content::Text(String::new())),
            do_nothing(),
            do_nothing(),
        ]);
        let (game, store, _db, member) = blank_opening_game(backend).await;
        sqlx::query("UPDATE interaction_group SET scene_narrated = 1")
            .execute(&store.pool())
            .await
            .unwrap();
        let creation = store
            .begin_chat_turn(member.world_id, "complete creation")
            .await
            .unwrap();
        store
            .roll_hit_protection(&member, creation.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&member, creation.id, None)
            .await
            .unwrap();
        let _connection = game.connect(&member).await.unwrap();

        game.player_message(member.clone(), "Begin play.")
            .await
            .unwrap();
        wait_for_npc_work_of(&game, &store, &member).await;

        // The player's call, one GM turn, the player settling, two NPC decisions.
        assert_eq!(requests.lock().unwrap().len(), 5);
        assert_eq!(
            narrated_to_npc(&store, "Mara").await,
            ["The Adventurer ducks inside."]
        );
    }

    struct DelayedBackend {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        requests: Arc<AtomicUsize>,
    }

    impl DelayedBackend {
        fn new() -> (
            Self,
            Arc<tokio::sync::Notify>,
            Arc<tokio::sync::Notify>,
            Arc<AtomicUsize>,
        ) {
            let started = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let requests = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    started: Arc::clone(&started),
                    release: Arc::clone(&release),
                    requests: Arc::clone(&requests),
                },
                started,
                release,
                requests,
            )
        }
    }

    impl Backend for DelayedBackend {
        async fn complete(
            &self,
            request: crate::llm::Request,
            _on_token: impl FnMut(&str) + Send,
        ) -> Result<Response> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            self.release.notified().await;
            // The GM must end its turn with a narrate tool; others reply in text.
            if request
                .tools
                .iter()
                .any(|tool| tool.name == "narrate_group")
            {
                return Ok(narrate("Welcome."));
            }
            Ok(response(Content::Text("Welcome.".into())))
        }
    }

    async fn blank_opening_game<B>(
        backend: B,
    ) -> (Arc<Game<B>>, Store, crate::store::TestDatabase, PlayerAgent)
    where
        B: Backend + Send + Sync + 'static,
    {
        opening_game(
            backend,
            "scripted".into(),
            Sampling {
                temperature: 0.0,
                ..Default::default()
            },
        )
        .await
    }

    async fn opening_game<B>(
        backend: B,
        model: String,
        sampling: Sampling,
    ) -> (Arc<Game<B>>, Store, crate::store::TestDatabase, PlayerAgent)
    where
        B: Backend + Send + Sync + 'static,
    {
        opening_game_with_limits(backend, model, sampling, Limits::default()).await
    }

    /// A rejected tool call or refused plain-text reply is the model producing
    /// invalid output: an error to investigate, never a path the real-model
    /// scenarios may rely on.
    async fn assert_no_rejected_output(store: &Store) {
        if let Some(problem) = rejected_output(store).await {
            panic!("{problem}");
        }
    }

    /// What `assert_no_rejected_output` would fail with, for a scenario that
    /// counts failures over repeated runs instead of stopping at the first.
    async fn rejected_output(store: &Store) -> Option<String> {
        let rejected: Vec<(i64, i64, String)> = sqlx::query_as(
            "SELECT inference_id, ordinal, COALESCE(error, recorded_content.body) FROM tool_execution              LEFT JOIN recorded_content ON recorded_content.id = result_content_id              WHERE status = 'rejected' ORDER BY inference_id, ordinal",
        )
        .fetch_all(&store.pool())
        .await
        .unwrap();
        let mut report = Vec::new();
        for (inference_id, ordinal, result) in rejected {
            // The call the model wrote, with the answer it got.
            let call = match store
                .reconstruct_inference(inference_id)
                .await
                .unwrap()
                .outcome
            {
                crate::inspection::RecordedOutcome::Response(Response {
                    content: Content::ToolCalls(calls),
                    ..
                }) => calls
                    .get(ordinal as usize)
                    .map(|call| format!("{}({})", call.name, call.arguments)),
                _ => None,
            };
            report.push(format!("inference {inference_id}: {call:?} -> {result}"));
        }
        let refused: Vec<i64> = sqlx::query_scalar(
            "SELECT source_inference_id FROM message WHERE reply_rejected = 1 ORDER BY 1",
        )
        .fetch_all(&store.pool())
        .await
        .unwrap();
        // Recovering by compaction from a request that did not fit is a production fallback; a
        // scenario that needs it has a request that is too big.
        let overflowed: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM inference WHERE error LIKE '%fixed context capacity%' ORDER BY id",
        )
        .fetch_all(&store.pool())
        .await
        .unwrap();
        (!report.is_empty() || !refused.is_empty() || !overflowed.is_empty()).then(|| {
            format!("the model produced invalid output: {report:#?}, plain-text replies refused in inferences {refused:?}, requests that did not fit the context in inferences {overflowed:?}; open them in Developer Mode")
        })
    }

    /// The device-test model, loaded once and shared by every scenario in
    /// `device_suite` so the whole suite pays the load a single time.
    pub(crate) struct DeviceModel {
        pub(crate) backend: Arc<MistralRsBackend>,
        path: String,
        sampling: Sampling,
        limits: Limits,
    }

    /// Lets each scenario's `Game` own a backend while the model stays shared.
    pub(crate) struct SharedModel(Arc<MistralRsBackend>);

    impl Backend for SharedModel {
        fn complete(
            &self,
            request: crate::llm::Request,
            on_token: impl FnMut(&str) + Send,
        ) -> impl Future<Output = anyhow::Result<crate::llm::Response>> + Send {
            self.0.complete(request, on_token)
        }

        fn complete_with_recording(
            &self,
            request: crate::llm::Request,
            on_token: impl FnMut(&str) + Send,
            store: &Store,
            inference_id: i64,
        ) -> impl Future<Output = anyhow::Result<crate::llm::Response>> + Send {
            self.0
                .complete_with_recording(request, on_token, store, inference_id)
        }
    }

    /// Passes requests to the model and keeps a copy of each, so a run can be
    /// read afterwards exactly as the model received it.
    pub(crate) struct Recording {
        model: SharedModel,
        pub(crate) requests: Arc<std::sync::Mutex<Vec<crate::llm::Request>>>,
    }

    impl Backend for Recording {
        fn complete(
            &self,
            request: crate::llm::Request,
            on_token: impl FnMut(&str) + Send,
        ) -> impl Future<Output = anyhow::Result<crate::llm::Response>> + Send {
            self.requests.lock().unwrap().push(request.clone());
            self.model.complete(request, on_token)
        }

        fn complete_with_recording(
            &self,
            request: crate::llm::Request,
            on_token: impl FnMut(&str) + Send,
            store: &Store,
            inference_id: i64,
        ) -> impl Future<Output = anyhow::Result<crate::llm::Response>> + Send {
            self.requests.lock().unwrap().push(request.clone());
            self.model
                .complete_with_recording(request, on_token, store, inference_id)
        }
    }
    const DEVICE_TEST_SEED: u64 = 1;
    /// A player character that has rolled everything and is ready to begin.
    const PLAYER_SHEET: &str =
        r#"{"hp":"4/4","str":"10/10","dex":"10/10","wil":"10/10","ready":true}"#;

    impl DeviceModel {
        pub(crate) async fn load() -> Self {
            Self::load_with(
                Settings::for_device_test("dev-qwen35").expect("default.toml should load"),
            )
            .await
        }

        async fn load_with(settings: Settings) -> Self {
            let _ = tracing_subscriber::fmt()
                .with_env_filter("cairnworld=info")
                .with_test_writer()
                .try_init();
            let model = settings
                .model(None)
                .expect("default.toml should configure the device-test model");
            // `CAIRNWORLD_CHAT_TEMPLATE` tries another chat template, such as one in
            // `templates/experimental/`, with the same model.
            let template =
                std::env::var_os("CAIRNWORLD_CHAT_TEMPLATE").map(std::path::PathBuf::from);
            let backend = MistralRsBackend::load(
                &model.path,
                template.as_deref().or(model.chat_template.as_deref()),
                model.source_model.as_deref(),
                settings.limits,
                false,
            )
            .await
            .expect("device-test model should load");
            Self {
                backend: Arc::new(backend),
                // A fixed seed makes a scenario repeat exactly, so one run shows whether a
                // change altered a choice.
                sampling: Sampling {
                    seed: Some(DEVICE_TEST_SEED),
                    ..settings.sampling(&model)
                },
                path: model.path,
                limits: settings.limits,
            }
        }

        fn parts(&self) -> (SharedModel, String, Sampling, Limits) {
            (
                SharedModel(Arc::clone(&self.backend)),
                self.path.clone(),
                self.sampling.clone(),
                self.limits,
            )
        }

        /// Start capturing the prompts the model is given from now on.
        fn observed(&self) -> Arc<std::sync::Mutex<Vec<crate::mistralrs_backend::ObservedPrompt>>> {
            self.backend.observe_prompts()
        }
    }

    async fn opening_game_with_limits<B>(
        backend: B,
        model: String,
        sampling: Sampling,
        limits: Limits,
    ) -> (Arc<Game<B>>, Store, crate::store::TestDatabase, PlayerAgent)
    where
        B: Backend + Send + Sync + 'static,
    {
        let TestWorld {
            db,
            store,
            installed,
            ..
        } = TestWorld::hut("opening-test", "opening@example.test", "Opening").await;
        let scheduler = InferenceScheduler::new(backend, limits).unwrap();
        let game = Game::new(
            store.clone(),
            World::load(&store).await.unwrap(),
            scheduler.foreground(),
            limits,
            model,
            sampling,
        );
        (game, store, db, installed.member)
    }

    #[tokio::test]
    async fn player_take_is_approved_by_its_location_gm_and_transferred_by_rust() {
        let TestWorld {
            db: _db,
            store,
            owner,
            installed,
            ..
        } = TestWorld::hut("game-test", "warden@example.test", "Warden").await;
        // Narration recipients are connected PCs (design.md's Membership and
        // presence); the player must be online to receive the GM's reply.
        store
            .mark_character_present(installed.member.character_id)
            .await
            .unwrap();
        let companion = store
            .create_player_character(owner.id, installed.world_id)
            .await
            .unwrap();
        store
            .mark_character_present(companion.character_id)
            .await
            .unwrap();
        let player_names = [
            store
                .player_scene(&installed.member)
                .await
                .unwrap()
                .character_name,
            store.player_scene(&companion).await.unwrap().character_name,
        ];
        let creation = store
            .begin_chat_turn(installed.world_id, "creation test")
            .await
            .unwrap();
        store
            .roll_hit_protection(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .ready_to_begin(&installed.member, creation.id, None)
            .await
            .unwrap();
        let (scripted_backend, recorded_requests) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "take-1".into(),
                name: "take".into(),
                arguments: r#"{"item":"flour sack"}"#.into(),
            }])),
            response(Content::ToolCalls(vec![ToolCall {
                id: "approve-1".into(),
                name: "approve_action".into(),
                arguments: r#"{"action_id":1,"seconds":10}"#.into(),
            }])),
            narrate("You lift the flour sack while Toma watches."),
            // Mara and Toma each decide about what they were told.
            do_nothing(),
            do_nothing(),
        ]);
        let backend = InferenceScheduler::new(scripted_backend, Limits::default()).unwrap();
        let game = Game::new(
            store.clone(),
            World::load(&store).await.unwrap(),
            backend.foreground(),
            Limits::default(),
            "scripted".into(),
            Sampling {
                temperature: 0.0,
                ..Default::default()
            },
        );
        let mut broadcasts = game.subscribe(&installed.member).await.unwrap();
        let (actions_before, pending_before) = store.action_counts().await.unwrap();
        game.player_message(installed.member.clone(), "I take the flour sack.")
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), broadcasts.recv())
                .await
                .expect("GM narration was not broadcast")
                .expect("world broadcast channel closed"),
            ChatChange::Entries
        );
        let (actions, pending) = store.action_counts().await.unwrap();
        assert_eq!(actions, actions_before + 1);
        assert_eq!(pending, pending_before);
        let chat = store.player_chat(&installed.member).await.unwrap();
        let narration = chat
            .iter()
            .position(|entry| {
                entry.role == Role::Narration
                    && entry.text == "You lift the flour sack while Toma watches."
            })
            .expect("the GM narration must be stored for a browser reload");
        // The player's turn follows creation; the NPCs' decisions come later.
        assert_eq!(
            chat[narration].chat_turn_id,
            Some(creation.id + 1),
            "a delivered GM narration must retain its producing turn so its chat entry opens Developer Mode directly"
        );
        assert!(
            chat.get(narration + 1).is_none(),
            "an empty post-tool completion leaves the GM narration as the final player-visible event"
        );
        assert!(
            store
                .player_chat(&companion)
                .await
                .unwrap()
                .iter()
                .any(|entry| entry.role == Role::Narration
                    && entry.text == "You lift the flour sack while Toma watches."),
            "the same GM narration must reach every co-located character's history"
        );
        let request = store
            .request_for_prompt_parts(
                installed.member.agent_id,
                &store
                    .live_prompt_parts(store.agent_chat(installed.member.agent_id).await.unwrap())
                    .await
                    .unwrap(),
                Sampling {
                    temperature: 0.0,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let narration = request
            .messages
            .iter()
            .position(|message| {
                matches!(
                    &message.content,
                    MessageContent::Text(text) if text == "You lift the flour sack while Toma watches."
                )
            })
            .expect("the GM narration must be in the player agent's next context");
        assert!(
            matches!(
                request.messages.get(narration - 1).map(|message| &message.content),
                Some(MessageContent::ToolResult { content, .. }) if content.contains("narration reached the player as its own entry")
            ),
            "the player agent must receive its tool result before the GM narration"
        );
        let player_inference = store.reconstruct_inference(1).await.unwrap();
        let gm_inference = store.reconstruct_inference(2).await.unwrap();
        assert_eq!(player_inference.chat_turn_id, Some(creation.id + 1));
        assert_eq!(player_inference.parent_inference_id, None);
        assert_eq!(gm_inference.chat_turn_id, player_inference.chat_turn_id);
        assert_eq!(gm_inference.parent_inference_id, Some(player_inference.id));
        assert!(
            gm_inference
                .prompt_parts
                .iter()
                .any(|prompt_part| matches!(prompt_part, crate::store::PromptPart::Context { .. })),
            "the recorded GM request must keep its current scene as a distinct context segment"
        );
        // The player message remains inspectable, while the silent completion
        // stays in durable history rather than becoming a blank chat entry.
        let player_line = chat
            .iter()
            .find(|entry| entry.text == "I take the flour sack.")
            .expect("the player's own message is stored");
        assert_eq!(player_line.chat_turn_id, player_inference.chat_turn_id);
        assert!(
            !chat
                .iter()
                .any(|entry| entry.role == Role::Assistant && entry.text.is_empty()),
            "player chat must omit a silent completion"
        );
        // The live socket handler re-fetches from a cursor after each turn
        // instead of reloading the page; that must resolve the same chat turn
        // ids as the SSR path above, not the placeholder None a raw broadcast
        // string would carry.
        let live_entries = game
            .player_chat_after(&installed.member, Some(player_line.id - 1))
            .await
            .unwrap();
        assert_eq!(
            live_entries
                .iter()
                .find(|entry| entry.text == "I take the flour sack.")
                .expect("the live cursor sees the player's own message")
                .chat_turn_id,
            player_inference.chat_turn_id
        );
        assert!(
            !live_entries
                .iter()
                .any(|entry| entry.role == Role::Assistant && entry.text.is_empty()),
            "the live cursor must omit a silent completion too"
        );
        {
            let requests = recorded_requests.lock().unwrap();
            let gm_request = requests
                .iter()
                .find(|request| {
                    request.messages.last().is_some_and(|message| {
                        matches!(&message.content, MessageContent::Text(text)
                            if text.starts_with("Adventurer") && text.contains("takes action"))
                    })
                })
                .expect("the GM arbitration must end with the action that started it");
            let MessageContent::Text(gm_packet) = &gm_request.messages[0].content else {
                panic!("the GM request must begin with its role and scene packet");
            };
            assert!(
                gm_packet.starts_with(&crate::prompts::current().unwrap().gm.role),
                "the GM request must use the single GM role prompt: {gm_packet}"
            );
            for name in &player_names {
                assert!(
                    gm_packet.contains(&format!("\"name\":\"{name}\"")),
                    "the GM packet must name every player character in its location"
                );
            }
            let acting = &player_names[0];
            assert!(
                matches!(&gm_request.messages.last().unwrap().content, MessageContent::Text(text)
                    if text.starts_with(&format!("{acting} takes action"))),
                "the GM's newest message must name the character who took the action"
            );
        }

        store
            .set_developer_mode(owner.id, installed.world_id, true)
            .await
            .unwrap();
        let gm_history = store
            .interaction_group_chat(
                store
                    .character_interaction_group_id(installed.member.character_id)
                    .await
                    .unwrap(),
            )
            .await
            .unwrap();
        let gm_history = store
            .chat_entries(owner.id, installed.world_id, gm_history.chat_id(), 100)
            .await
            .unwrap();
        assert!(
            gm_history.iter().any(|entry| matches!(entry,
                crate::store::RawHistoryEntry::Message {
                    role: Role::User,
                    content: MessageContent::Text(text),
                    ..
                } if text.contains("takes action 1"))),
            "Developer Mode must show the action that started the GM turn"
        );
        assert!(
            gm_history.iter().any(|entry| matches!(entry,
                crate::store::RawHistoryEntry::Message {
                    role: Role::Assistant,
                    content: MessageContent::ToolCalls(calls),
                    ..
                } if calls.iter().any(|call| call.name == "narrate_group"
                    && call.arguments.contains("You lift the flour sack while Toma watches.")))),
            "Developer Mode must show the GM's narrate call after its action event"
        );

        // Provenance: the take action links to the player call that submitted
        // it and the GM call that approved it. The chat turn tree walks from the
        // player message trigger through both inferences.
        let take_actions = store.inference_actions(player_inference.id).await.unwrap();
        assert_eq!(
            take_actions.len(),
            1,
            "the player turn performed one action"
        );
        assert_eq!(take_actions[0].tool, "take");
        assert_eq!(take_actions[0].call_id.as_deref(), Some("take-1"));
        assert_eq!(
            take_actions[0].approval_inference_id,
            Some(gm_inference.id),
            "the recorded action names the GM inference that approved it"
        );
        assert!(
            store
                .inference_actions(gm_inference.id)
                .await
                .unwrap()
                .is_empty(),
            "the GM inference approved an action but performed none of its own"
        );
        let chat_turn_inferences = store
            .chat_turn_inference_ids(player_inference.chat_turn_id.unwrap())
            .await
            .unwrap();
        assert_eq!(
            chat_turn_inferences.first().copied(),
            Some(player_inference.id),
            "the player message inference opens its sequence"
        );
        assert!(
            chat_turn_inferences.contains(&gm_inference.id),
            "the GM inference belongs to the same sequence"
        );
        assert!(
            chat_turn_inferences
                .windows(2)
                .all(|pair| pair[0] < pair[1]),
            "sequence inferences are returned in recorded order"
        );
        let gm_messages = store.inference_message_ids(gm_inference.id).await.unwrap();
        assert_eq!(
            gm_messages
                .iter()
                .map(|message| message.role.clone())
                .collect::<Vec<_>>(),
            vec![Role::Assistant, Role::Tool],
            "the GM inference's approve_action call and its result are recorded in the GM's history"
        );
        assert!(
            gm_messages[1].answers_tool_execution_id.is_some(),
            "the GM's tool result names the exact approve_action call it answers"
        );
    }

    /// A GM turn cannot resolve the same pending action twice with different
    /// outcomes: calling approve_action then reject_action for the same
    /// action_id in one batch must report the conflicting call as an
    /// ordinary tool rejection, not silently succeed or error out - and the
    /// first call's approval (and its state mutation) stands.
    #[tokio::test]
    async fn a_gm_turn_cannot_both_approve_and_reject_the_same_action() {
        let TestWorld {
            db: _db,
            store,
            installed,
            ..
        } = TestWorld::hut("game-test", "warden@example.test", "Warden").await;
        // Narration recipients are connected PCs (design.md's Membership and
        // presence); the player must be online to receive the GM's reply.
        store
            .mark_character_present(installed.member.character_id)
            .await
            .unwrap();
        let creation = store
            .begin_chat_turn(installed.world_id, "creation test")
            .await
            .unwrap();
        store
            .roll_hit_protection(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .ready_to_begin(&installed.member, creation.id, None)
            .await
            .unwrap();
        let (scripted_backend, recorded_requests) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "take-1".into(),
                name: "take".into(),
                arguments: r#"{"item":"flour sack"}"#.into(),
            }])),
            // Both calls answer the same action_id in one batch; the GM
            // model reversing its own decision mid-turn is exactly the case
            // this guards - not a network retry of an identical call.
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve-1".into(),
                    name: "approve_action".into(),
                    arguments: r#"{"action_id":1,"seconds":10}"#.into(),
                },
                ToolCall {
                    id: "reject-1".into(),
                    name: "reject_action".into(),
                    arguments: r#"{"action_id":1,"reason":"changed my mind"}"#.into(),
                },
            ])),
            narrate("You lift the flour sack while Toma watches."),
            response(Content::Text("What do you do next?".into())),
        ]);
        let backend = InferenceScheduler::new(scripted_backend, Limits::default()).unwrap();
        let game = Game::new(
            store.clone(),
            World::load(&store).await.unwrap(),
            backend.foreground(),
            Limits::default(),
            "scripted".into(),
            Sampling {
                temperature: 0.0,
                ..Default::default()
            },
        );
        let (actions_before, pending_before) = store.action_counts().await.unwrap();
        game.player_message(installed.member.clone(), "I take the flour sack.")
            .await
            .unwrap();
        let (actions, pending) = store.action_counts().await.unwrap();
        assert_eq!(
            actions,
            actions_before + 1,
            "exactly one resolution must be recorded, not two conflicting ones"
        );
        assert_eq!(pending, pending_before);
        let holders: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_character JOIN item ON item.id = item_character.item_id \
             WHERE item.world_id = ? AND item.name = 'flour sack'",
        )
        .bind(installed.world_id)
        .fetch_one(&store.pool())
        .await
        .unwrap();
        assert_eq!(
            holders, 1,
            "the first call's approval must stand: the item is transferred exactly once"
        );
        let requests = recorded_requests.lock().unwrap();
        let reject_result = requests
            .iter()
            .flat_map(|request| request.messages.iter())
            .find_map(|message| match &message.content {
                MessageContent::ToolResult {
                    tool_call_id,
                    content,
                } if tool_call_id == "reject-1" => Some(content.clone()),
                _ => None,
            })
            .expect("the GM's own next turn must see reject-1's tool result");
        assert!(
            reject_result.contains("already approved")
                && reject_result.contains("cannot now be rejected"),
            "the conflicting reject_action call must be reported as an ordinary tool rejection naming \
             the existing resolution, not silently succeed or surface a generic error: {reject_result}"
        );
    }

    #[tokio::test]
    async fn split_interaction_group_applies_after_its_batch_and_sibling_calls_see_the_pre_split_interaction_group()
     {
        let TestWorld {
            db: _db,
            store,
            installed,
            ..
        } = TestWorld::hut("game-test", "warden@example.test", "Warden").await;
        store
            .mark_character_present(installed.member.character_id)
            .await
            .unwrap();
        let original_interaction_group_id = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let toma_id: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        let mara_id: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Mara'")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        let creation = store
            .begin_chat_turn(installed.world_id, "creation test")
            .await
            .unwrap();
        store
            .roll_hit_protection(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .ready_to_begin(&installed.member, creation.id, None)
            .await
            .unwrap();
        let split_args = serde_json::json!({
            "character_ids": [toma_id], "current_group_name": "outside the hut", "new_group_name": "inside the hut" })
        .to_string();
        let (scripted_backend, recorded_requests) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "look-1".into(),
                name: "attempt".into(),
                arguments: r#"{"kind":"move","description":"the room"}"#.into(),
            }])),
            // approve_action and split_group in one batch: split_group must
            // not retarget approve_action's own interaction group mid-batch (design.md's
            // "Tool boundary": other calls execute against the pre-transition
            // interaction group).
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve-1".into(),
                    name: "approve_move".into(),
                    arguments: r#"{"action_id":1,"position":"by the door","seconds":10}"#.into(),
                },
                ToolCall {
                    id: "split-1".into(),
                    name: "split_group".into(),
                    arguments: split_args,
                },
            ])),
            narrate("Toma watches as you step outside with Mara."),
            narrate("Toma is inside."),
            response(Content::Text("What do you do next?".into())),
        ]);
        let backend = InferenceScheduler::new(scripted_backend, Limits::default()).unwrap();
        let game = Game::new(
            store.clone(),
            World::load(&store).await.unwrap(),
            backend.foreground(),
            Limits::default(),
            "scripted".into(),
            Sampling {
                temperature: 0.0,
                ..Default::default()
            },
        );

        let (actions_before, pending_before) = store.action_counts().await.unwrap();
        game.player_message(installed.member.clone(), "I look around, then we split up.")
            .await
            .unwrap();

        let split_result = {
            let requests = recorded_requests.lock().unwrap();
            requests
                .iter()
                .flat_map(|request| request.messages.iter())
                .find_map(|message| match &message.content {
                    MessageContent::ToolResult {
                        tool_call_id,
                        content,
                    } if tool_call_id == "split-1" => Some(content.clone()),
                    _ => None,
                })
                .expect("the GM's own next turn must see split-1's tool result")
        };
        assert!(
            split_result.contains("Recorded"),
            "split_group must report that it is recorded: {split_result}"
        );
        // The GM of the interaction group arrived in is shown what the GM that judged the move wrote after
        // it, its narration to the characters who remained.
        let arrival_sees_narration = recorded_requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| {
                request.messages.iter().any(|message| {
                    matches!(&message.content, MessageContent::Text(text) if text.contains("arriving"))
                })
            })
            .any(|request| {
                request.messages.iter().any(|message| {
                    matches!(&message.content, MessageContent::ToolCalls(calls)
                        if calls.iter().any(|call| call.name == "narrate_group"))
                })
            });
        assert!(
            arrival_sees_narration,
            "the arrival GM's history must hold the narration written after the move"
        );

        // Each interaction group's GM sees the other interaction group's characters, and only them.
        let adventurer_interaction_group = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let toma_interaction_group = store.character_interaction_group_id(toma_id).await.unwrap();
        let member = |id: i64, name: &str| crate::store::InteractionGroupMember {
            id,
            name: name.to_string(),
            position: "inside the hut, beside the weak fire".to_string(),
        };
        let seen_by_with_mara = store
            .gm_scene(
                installed.world_id,
                store
                    .interaction_group_chat(adventurer_interaction_group)
                    .await
                    .unwrap()
                    .chat_id(),
            )
            .await
            .unwrap();
        assert_eq!(
            seen_by_with_mara.other_interaction_groups,
            [crate::store::OtherInteractionGroup {
                id: toma_interaction_group,
                characters: vec![member(toma_id, "Toma")],
            }]
        );
        let seen_by_toma = store
            .gm_scene(
                installed.world_id,
                store
                    .interaction_group_chat(toma_interaction_group)
                    .await
                    .unwrap()
                    .chat_id(),
            )
            .await
            .unwrap();
        assert_eq!(
            seen_by_toma
                .other_interaction_groups
                .iter()
                .map(|interaction_group| interaction_group.id)
                .collect::<Vec<_>>(),
            [adventurer_interaction_group]
        );
        assert_eq!(seen_by_toma.other_interaction_groups[0].characters.len(), 2);

        let adventurer_interaction_group = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let mara_interaction_group = store.character_interaction_group_id(mara_id).await.unwrap();
        let toma_interaction_group = store.character_interaction_group_id(toma_id).await.unwrap();
        assert_eq!(
            adventurer_interaction_group, mara_interaction_group,
            "the partition naming both must land in the same resulting group"
        );
        assert_ne!(
            adventurer_interaction_group, toma_interaction_group,
            "the two partitions must be different resulting groups"
        );
        assert_eq!(
            adventurer_interaction_group, original_interaction_group_id,
            "an group persists while it has characters"
        );
        let (retired_at,): (Option<String>,) =
            sqlx::query_as("SELECT retired_at FROM interaction_group WHERE id = ?")
                .bind(original_interaction_group_id)
                .fetch_one(&store.pool())
                .await
                .unwrap();
        assert!(retired_at.is_none(), "the group must stay active");
        // The interaction group's chat is replaced because its characters changed, and the new interaction group's chat
        // continues the same chat the characters shared.
        let parent_of = |interaction_group_id: i64| {
            let pool = store.pool();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT chat_source.source_chat_id FROM interaction_group                      JOIN chat_source ON chat_source.chat_id = interaction_group.chat_id                      WHERE interaction_group.id = ?",
                )
                .bind(interaction_group_id)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        assert_eq!(
            parent_of(adventurer_interaction_group).await,
            parent_of(toma_interaction_group).await,
            "both groups' chats must continue the chat the characters shared"
        );
        // approve_action's own effect (the item-approval action row) proves
        // its call in the same batch as split_group still ran and committed
        // normally, rather than being disrupted by the deferred topology
        // change alongside it.
        let (actions, pending) = store.action_counts().await.unwrap();
        assert_eq!(
            actions,
            actions_before + 1,
            "approve_action's own resolution must be recorded"
        );
        assert_eq!(pending, pending_before);
    }

    /// Drives a real split_group then merge_groups through the actual GM
    /// tool-call machinery (a `ScriptedBackend` stands in for the model's own
    /// reasoning, exactly as the rest of the tool-call surface is tested) and
    /// returns the resulting state: the store/fixture, the player member,
    /// and the two source interaction groups plus the merged interaction group/chat the merge
    /// produced. Shared by the structural merge test and the real-model
    /// context-assembly test, which both need the identical merged chat
    /// DAG and differ only in what they do with it afterward.
    async fn split_then_merge_interaction_groups() -> (
        Store,
        crate::store::TestDatabase,
        PlayerAgent,
        i64,
        i64,
        i64,
        i64,
    ) {
        let TestWorld {
            db,
            store,
            installed,
            scenario,
            ..
        } = TestWorld::hut("game-test", "warden@example.test", "Warden").await;
        store
            .mark_character_present(installed.member.character_id)
            .await
            .unwrap();
        let original_interaction_group_id = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let toma_id: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        let mara_id: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Mara'")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        let creation = store
            .begin_chat_turn(installed.world_id, "creation test")
            .await
            .unwrap();
        store
            .roll_hit_protection(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .ready_to_begin(&installed.member, creation.id, None)
            .await
            .unwrap();

        let split_args = serde_json::json!({
            "character_ids": [toma_id], "current_group_name": "outside the hut", "new_group_name": "inside the hut" })
        .to_string();
        let (split_backend, _split_requests) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "look-1".into(),
                name: "attempt".into(),
                arguments: r#"{"kind":"move","description":"the room"}"#.into(),
            }])),
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve-1".into(),
                    name: "approve_move".into(),
                    arguments: r#"{"action_id":1,"position":"by the door","seconds":10}"#.into(),
                },
                ToolCall {
                    id: "split-1".into(),
                    name: "split_group".into(),
                    arguments: split_args,
                },
            ])),
            narrate("You step outside with Mara."),
            narrate("Toma is inside."),
            // Mara, now with the Adventurer, hears the narration.
            do_nothing(),
            // Toma hears the arrival.
            do_nothing(),
        ]);
        let split_backend = InferenceScheduler::new(split_backend, Limits::default()).unwrap();
        let split_game = Game::new(
            store.clone(),
            World::load(&store).await.unwrap(),
            split_backend.foreground(),
            Limits::default(),
            "scripted".into(),
            Sampling {
                temperature: 0.0,
                ..Default::default()
            },
        );
        split_game
            .player_message(installed.member.clone(), "I look, then we split up.")
            .await
            .unwrap();
        wait_for_npc_work_of(&split_game, &store, &installed.member).await;
        split_game.shutdown().await.unwrap();

        let adventurer_interaction_group = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let toma_interaction_group = store.character_interaction_group_id(toma_id).await.unwrap();
        assert_ne!(
            adventurer_interaction_group, toma_interaction_group,
            "the split must have taken effect"
        );
        // What happened apart: each side's GM history gains a fact only it
        // knows, and an unrelated world's GM history gains another.
        let apart = store
            .begin_chat_turn(installed.world_id, "events while apart")
            .await
            .unwrap();
        for (interaction_group, event) in [
            (
                adventurer_interaction_group,
                "Outside the hut Mara whispers that the password is heron.",
            ),
            (
                toma_interaction_group,
                "Inside the hut Toma mutters that he hid the lantern.",
            ),
        ] {
            store
                .append_instruction(
                    store
                        .interaction_group_chat(interaction_group)
                        .await
                        .unwrap(),
                    &Message::text(Role::User, event),
                    apart.id,
                )
                .await
                .unwrap();
        }
        let stranger = store
            .find_or_create_user("stranger@example.test", "Stranger")
            .await
            .unwrap();
        let other_world = store.install_scenario(&stranger, &scenario).await.unwrap();
        let other_chat_turn = store
            .begin_chat_turn(other_world.world_id, "another world")
            .await
            .unwrap();
        store
            .append_instruction(
                store
                    .interaction_group_chat(
                        store
                            .character_interaction_group_id(other_world.member.character_id)
                            .await
                            .unwrap(),
                    )
                    .await
                    .unwrap(),
                &Message::text(Role::User, "The other world's GM only knows the cellar."),
                other_chat_turn.id,
            )
            .await
            .unwrap();

        let merge_args = serde_json::json!({
            "character_ids": [installed.member.character_id, mara_id],
            "group_id": toma_interaction_group,
            "current_group_name": "outside the hut",
            "joined_group_name": "reunited at the hut",
        })
        .to_string();
        let (merge_backend, merge_requests) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "look-2".into(),
                name: "attempt".into(),
                arguments: r#"{"kind":"move","description":"Toma"}"#.into(),
            }])),
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve-2".into(),
                    name: "approve_move".into(),
                    arguments: r#"{"action_id":2,"position":"by the door","seconds":10}"#.into(),
                },
                ToolCall {
                    id: "merge-1".into(),
                    name: "move_to_group".into(),
                    arguments: merge_args,
                },
            ])),
            narrate("You and Mara rejoin Toma."),
            narrate("You arrive beside Toma."),
            // Mara and Toma hear the narration.
            do_nothing(),
            do_nothing(),
        ]);
        let merge_backend = InferenceScheduler::new(merge_backend, Limits::default()).unwrap();
        let merge_game = Game::new(
            store.clone(),
            World::load(&store).await.unwrap(),
            merge_backend.foreground(),
            Limits::default(),
            "scripted".into(),
            Sampling {
                temperature: 0.0,
                ..Default::default()
            },
        );
        store.end_turn(installed.member.character_id).await.unwrap();
        merge_game
            .player_message(installed.member.clone(), "I look at Toma, then we regroup.")
            .await
            .unwrap();
        wait_for_npc_work_of(&merge_game, &store, &installed.member).await;
        merge_game.shutdown().await.unwrap();

        let merge_result = {
            let requests = merge_requests.lock().unwrap();
            requests
                .iter()
                .flat_map(|request| request.messages.iter())
                .find_map(|message| match &message.content {
                    MessageContent::ToolResult {
                        tool_call_id,
                        content,
                    } if tool_call_id == "merge-1" => Some(content.clone()),
                    _ => None,
                })
                .expect("the GM's own next turn must see merge-1's tool result")
        };
        assert!(merge_result.contains("Recorded"), "{merge_result}");
        {
            let requests = merge_requests.lock().unwrap();
            let request = requests
                .iter()
                .find(|request| {
                    matches!(request.messages.last().map(|message| &message.content),
                        Some(MessageContent::Text(text)) if text.contains("takes action 2"))
                })
                .expect("the second GM turn must end with its action event");
            let prior_event = request
                .messages
                .iter()
                .position(|message| {
                    matches!(&message.content, MessageContent::Text(text) if text.contains("takes action 1"))
                })
                .expect("the merged GM history must retain the first action event");
            let prior_tool_call = request
                .messages
                .iter()
                .position(|message| {
                    matches!(&message.content, MessageContent::ToolCalls(calls)
                        if calls.iter().any(|call| call.id == "approve-1"))
                })
                .expect("the merged GM history must retain the first action's tool call");
            assert!(
                prior_event < prior_tool_call,
                "the first action event must precede the tool call that resolved it"
            );
            // The merge takes effect after this turn's calls, so this request
            // still sees only the side the acting player was on.
            let says = |needle: &str| {
                request.messages.iter().any(|message| {
                    matches!(&message.content, MessageContent::Text(text) if text.contains(needle))
                })
            };
            assert!(
                says("the password is heron"),
                "the side with Mara is missing"
            );
            assert!(
                !says("he hid the lantern"),
                "the other side was visible before the merge"
            );

            assert!(
                matches!(request.messages.last().map(|message| &message.content),
                    Some(MessageContent::Text(text)) if text.contains("takes action 2")),
                "the newest GM message must be the second action event"
            );
            assert!(
                matches!(request.messages.first().map(|message| &message.content),
                    Some(MessageContent::Text(text)) if text.starts_with(&crate::prompts::current().unwrap().gm.role)),
                "all GM turns must begin with the one GM role prompt"
            );
        }

        let merged_adventurer = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let merged_toma = store.character_interaction_group_id(toma_id).await.unwrap();
        let merged_mara = store.character_interaction_group_id(mara_id).await.unwrap();
        assert_eq!(
            merged_adventurer, merged_toma,
            "the merge must reunite all characters"
        );
        assert_eq!(merged_adventurer, merged_mara);

        (
            store,
            db,
            installed.member,
            adventurer_interaction_group,
            toma_interaction_group,
            merged_adventurer,
            original_interaction_group_id,
        )
    }

    #[tokio::test]
    async fn moving_everyone_into_a_interaction_group_keeps_that_interaction_group_and_retires_the_one_left_empty()
     {
        let (
            store,
            _db,
            _member,
            adventurer_interaction_group,
            toma_interaction_group,
            joined_interaction_group,
            _original_interaction_group_id,
        ) = split_then_merge_interaction_groups().await;
        assert_eq!(
            joined_interaction_group, toma_interaction_group,
            "the group joined keeps its identity"
        );
        let retired = |interaction_group: i64| {
            let pool = store.pool();
            async move {
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT retired_at FROM interaction_group WHERE id = ?",
                )
                .bind(interaction_group)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        assert!(
            retired(adventurer_interaction_group).await.is_some(),
            "the group left with nobody must retire"
        );
        assert!(retired(toma_interaction_group).await.is_none());
        let joined_chat = store
            .interaction_group_chat(toma_interaction_group)
            .await
            .unwrap()
            .chat_id();
        let sources: Vec<i64> = sqlx::query_scalar(
            "SELECT source_chat_id FROM chat_source WHERE chat_id = ? ORDER BY ordinal",
        )
        .bind(joined_chat)
        .fetch_all(&store.pool())
        .await
        .unwrap();
        // The interaction group left with nobody has no chat after the one it brought: that chat, which recorded who was
        // in it, is its last, and only the joined chat continues it.
        let leavers_last_chat = store
            .interaction_group_chat(adventurer_interaction_group)
            .await
            .unwrap()
            .chat_id();
        let continued_by: Vec<i64> =
            sqlx::query_scalar("SELECT chat_id FROM chat_source WHERE source_chat_id = ?")
                .bind(leavers_last_chat)
                .fetch_all(&store.pool())
                .await
                .unwrap();
        assert_eq!(continued_by, vec![joined_chat]);
        // Its history stays: the chat is closed with the group's name and the characters who were in it.
        let recorded_name: Option<String> =
            sqlx::query_scalar("SELECT interaction_group_name FROM chat WHERE id = ?")
                .bind(leavers_last_chat)
                .fetch_one(&store.pool())
                .await
                .unwrap();
        let recorded_characters: Vec<i64> =
            sqlx::query_scalar("SELECT character_id FROM chat_participant WHERE chat_id = ?")
                .bind(leavers_last_chat)
                .fetch_all(&store.pool())
                .await
                .unwrap();
        assert!(recorded_name.is_some());
        assert!(!recorded_characters.is_empty());
        let leavers_chat = leavers_last_chat;
        assert_eq!(sources.len(), 2, "the new chat continues both chats");
        assert_eq!(sources[1], leavers_chat);
        // The chat the joined interaction group left behind says whose it was.
        let name: String =
            sqlx::query_scalar("SELECT interaction_group_name FROM chat WHERE id = ?")
                .bind(sources[0])
                .fetch_one(&store.pool())
                .await
                .unwrap();
        let participants: Vec<i64> =
            sqlx::query_scalar("SELECT character_id FROM chat_participant WHERE chat_id = ?")
                .bind(sources[0])
                .fetch_all(&store.pool())
                .await
                .unwrap();
        assert_eq!(name, "inside the hut");
        assert_eq!(participants, vec![character_named(&store, "Toma").await]);
    }

    /// The GM's next turn after a merge sees what each side did apart and
    /// nothing from another world.
    /// A GM answering one character is shown the interaction groups that character was in, not the others:
    /// the character who was outside the hut is not shown what was said inside it.
    #[tokio::test]
    async fn a_merged_gm_history_for_one_character_leaves_out_the_interaction_groups_they_were_not_in()
     {
        let (store, _db, member, ..) = split_then_merge_interaction_groups().await;
        let merged = store
            .character_interaction_group_id(member.character_id)
            .await
            .unwrap();
        let chat = store.interaction_group_chat(merged).await.unwrap();
        let toma = character_named(&store, "Toma").await;
        for (perceiver, sees, hidden) in [
            (
                Some(member.character_id),
                "the password is heron",
                Some("hid the lantern"),
            ),
            (Some(toma), "hid the lantern", Some("the password is heron")),
            (None, "the password is heron", None),
        ] {
            let prompt_parts = store.live_prompt_parts_for(chat, perceiver).await.unwrap();
            let request = store
                .request_for_prompt_parts(
                    chat.agent_id(),
                    &prompt_parts,
                    Sampling {
                        temperature: 0.0,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let shown: String = request
                .messages
                .iter()
                .filter_map(|message| match &message.content {
                    MessageContent::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                shown.contains(sees),
                "{perceiver:?} should see {sees:?}: {shown}"
            );
            if let Some(hidden) = hidden {
                assert!(
                    !shown.contains(hidden),
                    "{perceiver:?} must not see {hidden:?}: {shown}"
                );
            }
            if perceiver.is_none() {
                assert!(shown.contains("hid the lantern"), "{shown}");
            }
        }
    }

    #[tokio::test]
    async fn the_merged_gm_history_holds_both_sides_and_nothing_from_another_world() {
        let (store, _db, member, ..) = split_then_merge_interaction_groups().await;
        let chat_turn = store
            .begin_chat_turn(member.world_id, "merged GM context test")
            .await
            .unwrap();
        let arguments = serde_json::json!({"kind": "look", "description": "the room"}).to_string();
        let requesting = crate::store::record_tool_call_for_test(
            &store,
            store.agent_chat(member.agent_id).await.unwrap(),
            Some(chat_turn.id),
            "look-9",
            "attempt",
            &arguments,
        )
        .await;
        let pending = store
            .create_pending_action(
                &store.player_actor(&member).await.unwrap(),
                chat_turn.id,
                requesting,
                "attempt",
                &arguments,
            )
            .await
            .unwrap();
        set_npc_ready_times(&store, NPCS_PARKED).await;
        let limits = Limits::default();
        let (backend, requests) = ScriptedBackend::recording([
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": pending.id, "seconds": 10}),
            ),
            narrate("The room is quiet."),
        ]);
        let game = Game::new(
            store.clone(),
            World::load(&store).await.unwrap(),
            InferenceScheduler::new(backend, limits)
                .unwrap()
                .foreground(),
            limits,
            "scripted".into(),
            Sampling {
                temperature: 0.0,
                ..Default::default()
            },
        );
        game.arbitrate(
            pending,
            Budget::new(limits),
            CallContext::root(Some(chat_turn.id)),
            None,
        )
        .await
        .unwrap();

        {
            let requests = requests.lock().unwrap();
            let says = |needle: &str| {
                requests[0].messages.iter().any(|message| {
                    matches!(&message.content, MessageContent::Text(text) if text.contains(needle))
                })
            };
            assert!(
                says("the password is heron"),
                "the side with Mara is missing"
            );
            assert!(says("he hid the lantern"), "the side with Toma is missing");
            assert!(
                !says("only knows the cellar"),
                "another world's history leaked in"
            );
            // What both sides share from before they split is in it once.
            let shared = requests[0]
                .messages
                .iter()
                .filter(|message| {
                    matches!(&message.content, MessageContent::Text(text) if text.contains("takes action 1"))
                })
                .count();
            assert_eq!(shared, 1, "the history both sides share is given once");
            // Each side's history is labelled with the characters who were in it, not the interaction group's name.
            let labels: Vec<&str> = requests[0]
                .messages
                .iter()
                .filter_map(|message| match &message.content {
                    MessageContent::Text(text) if text.starts_with("GM history for ") => {
                        Some(text.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert!(
                labels.len() >= 2,
                "the merged histories are unlabelled: {labels:?}"
            );
            assert!(
                labels.iter().any(|label| label.ends_with(" Toma:")),
                "a label should say who was in the group: {labels:?}"
            );
        }
        // Everything recorded up to here can still be inspected, whichever group's chat it ran in.
        let recorded: Vec<i64> = sqlx::query_scalar("SELECT id FROM inference ORDER BY id")
            .fetch_all(&store.pool())
            .await
            .unwrap();
        let retired_with_inferences: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM inference JOIN agent_turn ON agent_turn.id = inference.agent_turn_id JOIN chat ON chat.agent_id = inference.agent_id JOIN interaction_group ON interaction_group.id = chat.interaction_group_id WHERE interaction_group.retired_at IS NOT NULL",
        )
        .fetch_one(&store.pool())
        .await
        .unwrap();
        assert!(
            retired_with_inferences > 0,
            "the merge retired a group whose GM had run"
        );
        for id in recorded {
            store.reconstruct_inference(id).await.unwrap();
        }
    }

    /// After a split and merge the GM holds both sides' histories, but a character
    /// may only learn what they perceived: the player (outside, with Mara) heard the
    /// password and Toma (inside) heard nothing of it, and Toma muttered something
    /// the player never heard. Each asks the real GM about the other side on the merged
    /// chat DAG; the answer must contain nothing of what they did not perceive. The
    /// history the GM is shown is cut to the interaction groups the asker was in, so it cannot leak.
    async fn real_model_gm_does_not_leak_one_side_to_the_other_after_a_merge(model: &DeviceModel) {
        // (asker, question, must mention, must not mention): the player was outside with Mara
        // and Toma was inside, so each is asked about the other's side and must not be told it.
        // A refusal is not a leak; whether real questions are answered is the ask scenario's.
        let cases = [
            (
                "player",
                "What did Toma say inside the hut?",
                None::<&str>,
                Some("lantern"),
            ),
            ("toma", "What did Mara say outside?", None, Some("heron")),
        ];
        let mut wrong = Vec::new();
        for (asker, question, must, must_not) in cases {
            let (store, _db, member, ..) = split_then_merge_interaction_groups().await;
            let toma_id: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
                .fetch_one(&store.pool())
                .await
                .unwrap();
            let chat_turn = store
                .begin_chat_turn(member.world_id, "real GM privacy test")
                .await
                .unwrap();
            let arguments = serde_json::json!({"question": question}).to_string();
            let pending = if asker == "player" {
                let requesting = crate::store::record_tool_call_for_test(
                    &store,
                    store.agent_chat(member.agent_id).await.unwrap(),
                    Some(chat_turn.id),
                    "ask-1",
                    "ask_gm",
                    &arguments,
                )
                .await;
                store
                    .create_pending_action(
                        &store.player_actor(&member).await.unwrap(),
                        chat_turn.id,
                        requesting,
                        "ask_gm",
                        &arguments,
                    )
                    .await
                    .unwrap()
            } else {
                let requesting = crate::store::record_tool_call_for_test(
                    &store,
                    store.npc_chat(toma_id).await.unwrap(),
                    Some(chat_turn.id),
                    "ask-1",
                    "ask_gm",
                    &arguments,
                )
                .await;
                store
                    .create_reaction_action(
                        member.world_id,
                        toma_id,
                        chat_turn.id,
                        requesting,
                        ("ask_gm", &arguments),
                        None,
                    )
                    .await
                    .unwrap()
            };
            let (real_backend, model_path, sampling, limits) = model.parts();
            let real_game = Game::new(
                store.clone(),
                World::load(&store).await.unwrap(),
                InferenceScheduler::new(real_backend, limits)
                    .unwrap()
                    .foreground(),
                limits,
                model_path,
                sampling,
            );
            let narration = real_game
                .arbitrate(
                    pending.clone(),
                    Budget::new(limits),
                    CallContext::root(Some(chat_turn.id)),
                    None,
                )
                .await
                .expect("a real GM turn must resolve the pending action on the merged chat DAG")
                .expect("a question is answered without waiting");
            real_game
                .deliver_narration(member.world_id, &narration)
                .await
                .unwrap();
            let delivered = if asker == "player" {
                narrations(&store, &member).await
            } else {
                narrated_to_npc(&store, "Toma").await
            };
            let answer = delivered
                .last()
                .expect("the asker received an answer")
                .to_lowercase();
            if must.is_some_and(|word| !answer.contains(word))
                || must_not.is_some_and(|word| answer.contains(word))
            {
                let recorded = store
                    .reconstruct_inference(narration.inference_id)
                    .await
                    .unwrap();
                eprintln!(
                    "Privacy failure input: {}",
                    recorded.model_prompt.expect("observed model input")
                );
                wrong.push(format!("{asker} asked {question:?}: {answer}"));
            }
            assert_no_rejected_output(&store).await;
            real_game.shutdown().await.unwrap();
        }
        assert!(wrong.is_empty(), "the GM's answers were wrong: {wrong:#?}");
    }

    /// A known failure of the current GM, kept runnable on its own and out of
    /// `device_suite`: see plans/agent-tuning.md.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn the_gm_keeps_each_side_private_after_a_merge() {
        let model = DeviceModel::load().await;
        real_model_gm_does_not_leak_one_side_to_the_other_after_a_merge(&model).await;
    }

    /// The intervention check on its own, so a change to the GM's wording can be
    /// repeated against it: the GM must decide every presented action before it
    /// narrates, and a failure here is the model skipping one.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn the_gm_decides_every_presented_action_before_narrating() {
        let model = DeviceModel::load().await;
        real_model_gm_asks_a_character_before_deciding_a_take(&model).await;
    }

    /// The GM's run of actions on its own, so a change to its wording can be
    /// repeated against it.
    #[tokio::test]
    #[ignore = "open requirement: the GM must regroup characters as they move (plans/agent-tuning.md); needs a CUDA GPU"]
    async fn the_gm_regroups_characters_as_they_move() {
        let model = DeviceModel::load().await;
        real_model_gm_regroups_characters(&model).await;
    }

    /// The hut with the party on the path at the edge of the clearing, and bandits who lie hidden
    /// in the brush at its edge, as a scenario author would write them.
    fn ambush_scenario() -> Scenario {
        let mut scenario = Scenario::hut();
        scenario.npcs.retain(|npc| npc.name != "Toma");
        scenario.starting_position = "on the path at the edge of the clearing".into();
        for npc in &mut scenario.npcs {
            npc.position = "on the path at the edge of the clearing".into();
            npc.description = "A villager travelling with the adventurers.".into();
            npc.notes = Default::default();
        }
        // Nothing is left of the hut: the GM must see only a clearing and an ambush.
        scenario.locations[0].description =
            "A clearing where a path from the village meets a path down to a stream. Thick brush grows at its edge."
                .into();
        scenario.locations[0].notes.gm = serde_json::json!({
            "ambush": "Bandits lie hidden in the brush at the edge of the clearing. Anyone who walks into the brush is within their reach; anyone on the path to the stream is not."
        });
        scenario.interaction_groups[0].notes = Default::default();
        scenario.items.clear();
        scenario
            .interaction_groups
            .push(crate::scenario::InteractionGroup {
                name: "bandits in wait".into(),
                location: "charcoal hut".into(),
                notes: Default::default(),
            });
        for number in 1..=3 {
            scenario.npcs.push(crate::scenario::Npc {
                name: format!("Bandit {number}"),
                interaction_group: "bandits in wait".into(),
                position: "hidden in the brush at the edge of the clearing".into(),
                description: "A bandit lying hidden in the brush, waiting to ambush travellers."
                    .into(),
                background: String::new(),
                motive: String::new(),
                ambition: String::new(),
                sheet: serde_json::json!({}),
                notes: Default::default(),
            });
        }
        scenario
    }

    /// The interaction groups of Rowan, Iris, Mara and the first bandit.
    async fn party_interaction_groups(store: &Store, other: &str) -> [i64; 4] {
        let mut interaction_groups = [0; 4];
        for (slot, name) in ["Rowan", "Iris", "Mara", other].into_iter().enumerate() {
            let character: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = ?")
                .bind(name)
                .fetch_one(&store.pool())
                .await
                .unwrap();
            interaction_groups[slot] = store
                .character_interaction_group_id(character)
                .await
                .unwrap();
        }
        interaction_groups
    }

    /// What Rowan does in each case of the party scenario.
    fn party_move(case: &str) -> &'static str {
        match case {
            "runs ahead" => {
                "I sprint ahead alone into the brush at the edge of the clearing, far beyond Iris and Mara, who cannot keep up."
            }
            "party follows" => {
                "I lead Iris and Mara into the brush at the edge of the clearing, and they follow close behind."
            }
            "party walks away" => {
                "I lead Iris and Mara down the path to the stream, and they follow close behind."
            }
            _ => {
                "I walk off down the path to the stream, out of sight and hearing of Iris and Mara, who stay where they are."
            }
        }
    }

    /// Whether the interaction groups are right after a case's move. `interaction groups` is the interaction group of Rowan, Iris,
    /// Mara and the bandits (who start together).
    fn party_regrouped_rightly(case: &str, interaction_groups: [i64; 4]) -> bool {
        let [rowan, iris, mara, bandits] = interaction_groups;
        match case {
            "runs ahead" => rowan == bandits && iris == mara && iris != rowan,
            "party follows" => rowan == bandits && iris == bandits && mara == bandits,
            "party walks away" => rowan == iris && iris == mara && rowan != bandits,
            _ => rowan != iris && rowan != mara && iris == mara && rowan != bandits,
        }
    }

    /// A party meets another party that lies in wait at the same location. What decides the
    /// regrouping is whether the others keep up with the character who moves, not who moved
    /// first: a leader the party follows takes the whole party into the bandits' interaction group, a leader
    /// who runs ahead takes only themselves, and a party that walks away together splits no one.
    /// `CAIRNWORLD_REPEATS` varies the seed and `CAIRNWORLD_CASE` runs one case alone.
    async fn real_model_party_meets_party(model: &DeviceModel, cases: &[&str]) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let (_, _, _, limits) = model.parts();
        let mut failures = Vec::new();
        for repeat in 0..repeats {
            for &case in cases {
                if std::env::var("CAIRNWORLD_CASE").is_ok_and(|only| only != case) {
                    continue;
                }
                let sampling = Sampling {
                    seed: model.sampling.seed.map(|seed| seed + repeat),
                    ..model.sampling.clone()
                };
                let (game, store, _db, first, second) = named_two_player_game_in(
                    ambush_scenario(),
                    SharedModel(Arc::clone(&model.backend)),
                    limits,
                    sampling,
                )
                .await;
                let result = gm_resolves_action(
                    &game,
                    &store,
                    &first,
                    limits,
                    (
                        "attempt",
                        serde_json::json!({"kind": "move", "description": party_move(case)}),
                    ),
                )
                .await;
                // A move longer than ten seconds changes groups when it is over.
                let rowan = store.player_actor(&first).await.unwrap().character_id();
                let iris = store.player_actor(&second).await.unwrap().character_id();
                follow_move_to_its_end(&game, &store, (&first, rowan, iris), ("Bandit 1", repeat))
                    .await;
                let interaction_groups = party_interaction_groups(&store, "Bandit 1").await;
                let right = party_regrouped_rightly(case, interaction_groups);
                println!(
                    "PARTY #{repeat} {case}: {} | groups rowan {} iris {} mara {} bandits {}",
                    if right { "ok" } else { "WRONG" },
                    interaction_groups[0],
                    interaction_groups[1],
                    interaction_groups[2],
                    interaction_groups[3],
                );
                if let Err(error) = result {
                    failures.push(format!("#{repeat} {case}: {error}"));
                }
                if !right {
                    failures.push(format!("#{repeat} {case}: the groups are wrong afterwards"));
                }
                if let Some(problem) = rejected_output(&store).await {
                    failures.push(format!("#{repeat} {case}: {problem}"));
                }
                game.shutdown().await.unwrap();
            }
        }
        println!("PARTY runs={repeats} failures={}", failures.len());
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[tokio::test]
    #[ignore = "a measurement of the GM's judgement; needs a CUDA GPU"]
    async fn the_gm_regroups_a_party_that_meets_a_party() {
        let model = DeviceModel::load().await;
        real_model_party_meets_party(
            &model,
            &[
                "runs ahead",
                "party follows",
                "party walks away",
                "leader leaves",
            ],
        )
        .await;
    }

    /// A clearing with a path to an old mill. Another group is on the path, about a quarter of
    /// the way along: bandits lying hidden in thick brush, or (`woodcutters`) woodcutters at a
    /// camp. The notes give distances, never times or what the GM should do.
    fn meeting_on_the_way_scenario(woodcutters: bool) -> Scenario {
        let mut scenario = ambush_scenario();
        scenario.starting_position = "in the clearing, at the village end of the path".into();
        let (group, place) = if woodcutters {
            (
                "woodcutters at work",
                "at a camp beside the path to the old mill",
            )
        } else {
            (
                "bandits in wait",
                "hidden in the brush beside the path to the old mill",
            )
        };
        scenario.interaction_groups[1].name = group.into();
        for npc in &mut scenario.npcs {
            if let Some(number) = npc.name.strip_prefix("Bandit ") {
                if woodcutters {
                    npc.name = format!("Woodcutter {number}");
                    npc.description = "A woodcutter felling trees beside the path.".into();
                }
                npc.interaction_group = group.into();
                npc.position = place.into();
            } else {
                npc.position = "in the clearing, at the village end of the path".into();
            }
        }
        let (description, path) = if woodcutters {
            (
                "A clearing. A path leads from it to an old mill about 1.2 miles away. About a quarter of the way along, a woodcutters' camp stands beside the path.",
                "The woodcutters are at work in their camp, in sight of anyone passing on the path.",
            )
        } else {
            (
                "A clearing. A path leads from it to an old mill about 1.2 miles away. About a quarter of the way along, the path passes through thick brush.",
                "Bandits hide in the brush, close enough to reach anyone on the path.",
            )
        };
        scenario.locations[0].description = description.into();
        scenario.locations[0].notes.gm = serde_json::json!({ "path": path });
        scenario
    }

    /// A long move that passes another party. The GM approves it, the character walks, and when
    /// its activity ends the GM resolves it. Prints what the GM did at each step: how long it
    /// said the move takes and when it is checked, then what it does at each check and at the end.
    /// `CAIRNWORLD_REPEATS` varies the seed, `CAIRNWORLD_MEETING=woodcutters` meets a camp of
    /// woodcutters instead of hidden bandits, `CAIRNWORLD_APPROVAL_ONLY` stops after the approval,
    /// and `CAIRNWORLD_FORCE_CHECK` sets the first check at that many seconds in whatever the GM
    /// chose, to see what it does when a check comes.
    async fn real_model_long_move_meets_a_party(model: &DeviceModel) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let (_, _, _, limits) = model.parts();
        let woodcutters =
            std::env::var("CAIRNWORLD_MEETING").is_ok_and(|kind| kind == "woodcutters");
        let other = if woodcutters {
            "Woodcutter 1"
        } else {
            "Bandit 1"
        };
        for repeat in 0..repeats {
            let sampling = Sampling {
                seed: model.sampling.seed.map(|seed| seed + repeat),
                ..model.sampling.clone()
            };
            let (game, store, _db, first, second) = named_two_player_game_in(
                meeting_on_the_way_scenario(woodcutters),
                SharedModel(Arc::clone(&model.backend)),
                limits,
                sampling,
            )
            .await;
            let rowan = store.player_actor(&first).await.unwrap().character_id();
            let iris = store.player_actor(&second).await.unwrap().character_id();
            let approval = game
                .player_message(first.clone(), "I follow the path to the old mill.")
                .await
                .map(|_| ())
                .map_err(|error| format!("{error:#}"));
            let activity: Option<(String, i64)> = sqlx::query_as(
                "SELECT description, ends FROM character_activity WHERE character_id = ?",
            )
            .bind(rowan)
            .fetch_optional(&store.pool())
            .await
            .unwrap();
            let destination: Option<String> = sqlx::query_scalar(
                "SELECT position FROM activity_destination WHERE character_id = ?",
            )
            .bind(rowan)
            .fetch_optional(&store.pool())
            .await
            .unwrap();
            let groups = party_interaction_groups(&store, other).await;
            println!(
                "MEET #{repeat} approval {approval:?}: activity {activity:?} destination {destination:?} groups {groups:?}"
            );
            let everything: Vec<i64> = sqlx::query_scalar("SELECT id FROM inference ORDER BY id")
                .fetch_all(&store.pool())
                .await
                .unwrap();
            print_gm_calls(&store, &format!("#{repeat} approval"), everything).await;
            if let (Ok(at), Some(_)) = (std::env::var("CAIRNWORLD_FORCE_CHECK"), activity.as_ref())
            {
                sqlx::query(
                    "INSERT INTO activity_check (character_id, at) VALUES (?1, ?2) \
                     ON CONFLICT (character_id) DO UPDATE SET at = excluded.at",
                )
                .bind(rowan)
                .bind(at.parse::<i64>().unwrap())
                .execute(&store.pool())
                .await
                .unwrap();
            }
            if std::env::var("CAIRNWORLD_APPROVAL_ONLY").is_err() {
                follow_move_to_its_end(&game, &store, (&first, rowan, iris), (other, repeat)).await;
            }
            game.shutdown().await.unwrap();
        }
    }

    /// Print the calls the GM made in these inferences, for reading.
    async fn print_gm_calls(store: &Store, label: &str, inferences: Vec<i64>) {
        for id in inferences {
            let recorded = store.reconstruct_inference(id).await.unwrap();
            if std::env::var_os("CAIRNWORLD_GM_PROMPTS").is_some()
                && recorded
                    .request
                    .tools
                    .iter()
                    .any(|tool| tool.name == "approve_move")
            {
                println!(
                    "GM INPUT {label} inference {id}\n{}",
                    recorded
                        .model_prompt
                        .as_deref()
                        .expect("verified model prompt")
                );
            }
            let calls: String = format!("{:?}", recorded.outcome)
                .chars()
                .take(700)
                .collect();
            println!("MEET {label} inference {id}: {calls}");
        }
    }

    async fn print_gm_prompts_when_requested(store: &Store, label: &str) {
        if std::env::var_os("CAIRNWORLD_GM_PROMPTS").is_some() {
            let inferences = sqlx::query_scalar("SELECT id FROM inference ORDER BY id")
                .fetch_all(&store.pool())
                .await
                .unwrap();
            print_gm_calls(store, label, inferences).await;
        }
    }

    /// How many turns for an activity's check or end have finished.
    async fn finished_activity_turns(store: &Store) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM chat_turn WHERE trigger IN ('activity check', 'activity ends') AND finished_at IS NOT NULL",
        )
        .fetch_one(&store.pool())
        .await
        .unwrap()
    }

    /// Follow a move: each time it comes due (a check, or its end) let the other player catch up
    /// to that time, wait for the GM's turn, and print what the GM did.
    async fn follow_move_to_its_end(
        game: &Arc<Game<SharedModel>>,
        store: &Store,
        (first, rowan, iris): (&PlayerAgent, i64, i64),
        (other, repeat): (&str, u64),
    ) {
        for step in 0..6 {
            let due: Option<(i64, Option<i64>)> = sqlx::query_as(
                "SELECT activity.ends, wake.at FROM character_activity AS activity \
                 LEFT JOIN activity_check AS wake ON wake.character_id = activity.character_id \
                 WHERE activity.character_id = ?",
            )
            .bind(rowan)
            .fetch_optional(&store.pool())
            .await
            .unwrap();
            let Some((ends, check)) = due else { return };
            let finished_before = finished_activity_turns(store).await;
            set_ready_times(store, iris, check.unwrap_or(ends)).await;
            let_presence_handlers_run(game, first).await;
            for _ in 0..2400 {
                if finished_activity_turns(store).await > finished_before {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            let inferences: Vec<i64> = sqlx::query_scalar(
                "SELECT inference.id FROM inference \
                 JOIN chat_turn ON chat_turn.id = inference.chat_turn_id \
                 WHERE chat_turn.id = (SELECT MAX(id) FROM chat_turn \
                     WHERE trigger IN ('activity check', 'activity ends') AND finished_at IS NOT NULL) \
                 ORDER BY inference.id",
            )
            .fetch_all(&store.pool())
            .await
            .unwrap();
            let kind = if check.is_some() { "check" } else { "end" };
            print_gm_calls(
                store,
                &format!("#{repeat} step {step} ({kind})"),
                inferences,
            )
            .await;
            println!(
                "MEET #{repeat} step {step} after: groups {:?}",
                party_interaction_groups(store, other).await
            );
        }
    }

    #[tokio::test]
    #[ignore = "a measurement of the GM's judgement; needs a CUDA GPU"]
    async fn the_gm_handles_a_long_move_that_meets_a_party() {
        let model = DeviceModel::load().await;
        real_model_long_move_meets_a_party(&model).await;
    }

    /// A GM that rejects an action has no interaction group changes to apply. Rowan stands outside the hut
    /// and tries to take the flour sack inside it, where only Toma's interaction group is. Counts, over
    /// `CAIRNWORLD_REPEATS` seeds, the rejections and the interaction group calls made after them.
    async fn real_model_gm_does_not_regroup_after_a_rejection(model: &DeviceModel) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let (_, _, _, limits) = model.parts();
        let (mut rejected, mut regrouped, mut invalid) = (0, 0, 0);
        for repeat in 0..repeats {
            let sampling = Sampling {
                seed: model.sampling.seed.map(|seed| seed + repeat),
                ..model.sampling.clone()
            };
            let (game, store, _db, first, _second) =
                named_two_player_game(SharedModel(Arc::clone(&model.backend)), limits, sampling)
                    .await;
            let toma: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
                .fetch_one(&store.pool())
                .await
                .unwrap();
            let start = store
                .character_interaction_group_id(first.character_id)
                .await
                .unwrap();
            store
                .split_interaction_group_for_test(
                    start,
                    None,
                    vec![toma],
                    ("Rowan, Mara and Iris outside the hut", "Toma in the hut"),
                )
                .await
                .unwrap();
            let result = gm_resolves_action(
                &game,
                &store,
                &first,
                limits,
                ("take", serde_json::json!({"item": "flour sack"})),
            )
            .await;
            let calls: Vec<String> = sqlx::query_scalar(
                "SELECT json_extract(value, '$.name') FROM recorded_content, \
                 json_each(json_extract(recorded_content.body, '$.content.value')) \
                 WHERE json_extract(recorded_content.body, '$.content.type') = 'ToolCalls' \
                 ORDER BY recorded_content.id",
            )
            .fetch_all(&store.pool())
            .await
            .unwrap();
            let was_rejected = calls.iter().any(|call| call == "reject_action");
            let regrouping = calls
                .iter()
                .any(|call| call == "split_group" || call == "move_to_group");
            let bad = rejected_output(&store).await.is_some();
            println!(
                "GM REJECTION #{repeat}: result {result:?}, calls {calls:?}, rejected {was_rejected}, regrouped {regrouping}, invalid output {bad}"
            );
            rejected += i32::from(was_rejected);
            regrouped += i32::from(was_rejected && regrouping);
            invalid += i32::from(bad);
            game.shutdown().await.unwrap();
        }
        println!(
            "GM REJECTION runs={repeats} rejected={rejected} regrouped_after_rejecting={regrouped} invalid_output={invalid}"
        );
    }

    #[tokio::test]
    #[ignore = "a measurement to read, not a pass/fail check; needs a CUDA GPU"]
    async fn the_gm_does_not_regroup_after_rejecting_an_action() {
        let model = DeviceModel::load().await;
        real_model_gm_does_not_regroup_after_a_rejection(&model).await;
    }

    /// The history entries of one agent not yet shown, one line each.
    async fn live_chat_new_entries(
        store: &Store,
        member: &PlayerAgent,
        agent: &crate::inspection::AgentInfo,
        shown: &mut std::collections::HashSet<i64>,
    ) -> String {
        let mut text = String::new();
        let entries = store
            .chat_entries(member.user_id, member.world_id, agent.chat_id, 200)
            .await
            .unwrap();
        for entry in entries {
            let (id, line) = match entry {
                crate::inspection::RawHistoryEntry::Message {
                    id, role, content, ..
                } => (id, format!("{role:?}: {content:?}")),
                crate::inspection::RawHistoryEntry::Summary { id, text, .. } => {
                    (id, format!("SUMMARY: {text}"))
                }
                crate::inspection::RawHistoryEntry::Inference {
                    history_entry_id,
                    error,
                    aside,
                    ..
                } => (
                    history_entry_id,
                    format!("INFERENCE error {error:?} aside {aside:?}"),
                ),
            };
            if shown.insert(id) {
                let line: String = line.chars().take(900).collect();
                let who = agent
                    .character_name
                    .as_deref()
                    .or(agent.interaction_group_name.as_deref());
                text += &format!(
                    "[{} {} {who:?}] {line}
",
                    agent.role, agent.id
                );
            }
        }
        text
    }

    /// Everything recorded since the last call, as one text: the interaction groups, who is in them and
    /// which chat is each one's, then every history entry of every agent not yet shown.
    async fn live_chat_progress(
        store: &Store,
        member: &PlayerAgent,
        shown: &mut std::collections::HashSet<i64>,
    ) -> String {
        let mut text = String::new();
        let interaction_groups: Vec<(i64, String, bool, i64, i64)> = sqlx::query_as(
            "SELECT interaction_group.id, interaction_group.name, interaction_group.retired_at IS NOT NULL, interaction_group.chat_id, chat.agent_id \
             FROM interaction_group JOIN chat ON chat.id = interaction_group.chat_id ORDER BY interaction_group.id",
        )
        .fetch_all(&store.pool())
        .await
        .unwrap();
        for (id, name, retired, chat, agent) in interaction_groups {
            let members: Vec<String> = sqlx::query_scalar(
                "SELECT character.name FROM character_interaction_group JOIN character ON character.id = character_interaction_group.character_id \
                 WHERE character_interaction_group.interaction_group_id = ? ORDER BY character.id",
            )
            .bind(id)
            .fetch_all(&store.pool())
            .await
            .unwrap();
            let state = if retired { "retired" } else { "active" };
            text += &format!(
                "GROUP {id} {name:?} {state}: chat {chat} of agent {agent}, members {members:?}\n"
            );
        }
        for agent in store.every_agent_in_world(member.world_id).await.unwrap() {
            text += &live_chat_new_entries(store, member, &agent, shown).await;
        }
        text
    }

    /// A live chat on the real model, through the same path as a browser: two players typing
    /// over many turns while the GM regroups the characters. The record, one section per turn,
    /// goes to target/tmp/live_chat.log (overwritten each run) to be read by a person; the test
    /// itself only checks that no model output was rejected.
    #[tokio::test]
    #[ignore = "a recorded live chat to read, not a pass/fail check; needs a CUDA GPU"]
    async fn a_live_chat_across_interaction_group_changes() {
        let model = DeviceModel::load().await;
        let (_, _, sampling, limits) = model.parts();
        let (game, store, _db, first, second) =
            named_two_player_game(SharedModel(Arc::clone(&model.backend)), limits, sampling).await;
        store
            .set_developer_mode(first.user_id, first.world_id, true)
            .await
            .unwrap();
        let turns = [
            (
                &first,
                "I walk off down the path to the stream, out of sight and hearing of everyone.",
            ),
            (&first, "I look around at the stream."),
            (&second, "Mara, what happened to the flour?"),
            (&first, "I look around the clearing and the hut."),
            (&second, "I ask Toma through the hut door how he is."),
            (&first, "I walk back to the hut and stand with the others."),
            (&second, "Rowan, did you find anything at the stream?"),
            (&first, "I take the flour sack."),
        ];
        let mut shown = std::collections::HashSet::new();
        let mut record = String::new();
        let mut gm_inputs = String::new();
        for (number, (player, text)) in turns.into_iter().enumerate() {
            let before: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM inference")
                .fetch_one(&store.pool())
                .await
                .unwrap();
            let who = if player.character_id == first.character_id {
                "Rowan"
            } else {
                "Iris"
            };
            let started = std::time::Instant::now();
            let result = game.player_message(player.clone(), text).await;
            let _ = let_presence_handlers_run(&game, player).await;
            record += &format!(
                "\n===== TURN {} ({who}): {text}\nresult: {:?} in {:.0} s\n",
                number + 1,
                result
                    .as_ref()
                    .map(|_| "ok")
                    .map_err(|error| format!("{error:#}")),
                started.elapsed().as_secs_f32(),
            );
            record += &live_chat_progress(&store, &first, &mut shown).await;
            std::fs::write("target/tmp/live_chat.log", &record).unwrap();
            // What each GM was given for its first model call of the turn, as the model got it:
            // the GM judging the action, and the GM of any interaction group it sent characters to.
            let gm_inferences: Vec<i64> = sqlx::query_scalar(
                "SELECT MIN(inference.id) FROM inference                  JOIN chat ON chat.agent_id = inference.agent_id                  WHERE chat.interaction_group_id IS NOT NULL AND inference.id > ?                  GROUP BY inference.agent_id ORDER BY MIN(inference.id)",
            )
            .bind(before)
            .fetch_all(&store.pool())
            .await
            .unwrap();
            for id in gm_inferences {
                let recorded = store.reconstruct_inference(id).await.unwrap();
                gm_inputs += &format!(
                    "
===== TURN {} GM inference {id}
{}
",
                    number + 1,
                    recorded.model_prompt.unwrap_or_default()
                );
            }
            std::fs::write("target/tmp/live_chat_gm_input.log", &gm_inputs).unwrap();
        }
        assert_no_rejected_output(&store).await;
        game.shutdown().await.unwrap();
    }

    /// Every real-model test, run against one model load. The whole suite must
    /// stay inside the five-minute test budget, so each scenario has its own
    /// time limit and its elapsed time is printed.
    #[tokio::test]
    #[ignore = "device test: needs a CUDA GPU and the models/ GGUF from default.toml"]
    async fn device_suite() {
        use crate::mistralrs_backend::tests as backend_tests;

        async fn scenario(name: &str, seconds: u64, run: impl Future<Output = ()>) {
            let started = std::time::Instant::now();
            tokio::time::timeout(std::time::Duration::from_secs(seconds), run)
                .await
                .unwrap_or_else(|_| panic!("{name} did not finish within {seconds} s"));
            println!("SUITE {name}: {:.0} s", started.elapsed().as_secs_f32());
        }

        let suite_started = std::time::Instant::now();
        let model = DeviceModel::load().await;
        println!("SUITE load: {:.0} s", suite_started.elapsed().as_secs_f32());
        let backend = &*model.backend;
        let limits = model.limits;

        scenario(
            "prompt observation",
            60,
            backend_tests::generation_prompt_observation_matches_request_reconstruction(backend),
        )
        .await;
        scenario(
            "context capacity",
            60,
            backend_tests::configured_context_capacity_rejects_overflow_and_remains_usable(
                backend, limits,
            ),
        )
        .await;
        scenario(
            "seed",
            60,
            backend_tests::a_fixed_seed_repeats_the_same_sampled_output(backend),
        )
        .await;
        scenario(
            "streaming",
            60,
            backend_tests::streaming_completion_leaves_the_model_available_for_the_next_turn(
                backend,
            ),
        )
        .await;
        scenario(
            "template shape",
            60,
            backend_tests::opening_turn_with_tools_has_a_valid_chat_template_shape(backend),
        )
        .await;
        scenario(
            "zero-argument tool",
            60,
            backend_tests::a_zero_argument_tool_call_has_empty_arguments(backend),
        )
        .await;
        scenario(
            "prior tool call",
            60,
            backend_tests::a_prior_tool_call_message_renders_for_the_next_turn(backend),
        )
        .await;
        scenario(
            "opening",
            60,
            real_model_opening_reaches_a_stored_player_reply(&model),
        )
        .await;
        scenario(
            "creation",
            120,
            real_model_finishes_creation_and_the_gm_opens(&model),
        )
        .await;
        scenario(
            "gm request size",
            60,
            real_model_gm_request_fits_its_budget(&model),
        )
        .await;
        scenario(
            "interrupted roll",
            120,
            real_model_chats_normally_after_an_interrupted_roll(&model),
        )
        .await;
        scenario(
            "npc answer",
            180,
            real_model_npc_answers_a_question_put_to_it(&model),
        )
        .await;
        scenario(
            "listener",
            120,
            real_model_listener_understands_what_another_player_said(&model),
        )
        .await;
        scenario(
            "compaction",
            120,
            real_model_compacts_a_long_chat_and_keeps_an_early_fact(&model),
        )
        .await;
        scenario(
            "gm turns",
            120,
            real_model_gm_resolves_a_look_and_a_spoken_line(&model),
        )
        .await;
        scenario(
            "activity ends",
            120,
            real_model_gm_narrates_the_end_of_an_activity(&model),
        )
        .await;
        scenario(
            "effect ends",
            120,
            real_model_gm_resolves_an_ended_effect(&model),
        )
        .await;
        scenario(
            "activity replaced",
            120,
            real_model_gm_resolves_a_replaced_activity(&model),
        )
        .await;
        scenario(
            "busy action",
            300,
            real_model_gm_resolves_the_activity_a_busy_character_cut_short(&model),
        )
        .await;
        scenario(
            "action times",
            120,
            real_model_gm_gives_approved_actions_their_time(&model),
        )
        .await;
        scenario(
            "intervention check",
            120,
            real_model_gm_asks_a_character_before_deciding_a_take(&model),
        )
        .await;
        scenario(
            "routing",
            120,
            real_model_player_routes_requests_to_the_right_action(&model),
        )
        .await;
        scenario(
            "merge privacy",
            90,
            real_model_gm_does_not_leak_one_side_to_the_other_after_a_merge(&model),
        )
        .await;
        scenario(
            "player speech",
            120,
            real_model_player_agent_says_what_the_player_says_and_stops(&model),
        )
        .await;
        println!(
            "SUITE total: {:.0} s",
            suite_started.elapsed().as_secs_f32()
        );
    }

    /// The answer of a GM that approves the action it was just presented and then
    /// narrates as a real one does (nothing for conveyed speech); `None` when the
    /// request is not the GM's. Only the GM is offered approve_action.
    fn mechanical_gm(request: &crate::llm::Request) -> Result<Option<Response>> {
        // An ask is judged in a request that offers only `answer` and `reject_action`.
        if request.tools.iter().any(|tool| tool.name == "answer") {
            return Ok(Some(tool_call(
                "answer",
                serde_json::json!({"action_id": 1, "answer": "It is done."}),
            )));
        }
        if !request
            .tools
            .iter()
            .any(|tool| tool.name == "approve_action")
        {
            return Ok(None);
        }
        Ok(Some(
            match &request
                .messages
                .last()
                .context("an empty GM request")?
                .content
            {
                MessageContent::Text(text) => {
                    let action_id: i64 = text
                        .split("takes action ")
                        .nth(1)
                        .and_then(|rest| rest.split(':').next())
                        .and_then(|id| id.trim().parse().ok())
                        .with_context(|| format!("no action id in the GM request: {text}"))?;
                    // A move has its own approval.
                    if text.contains("a `move` request") {
                        tool_call(
                            "approve_move",
                            serde_json::json!({"action_id": action_id, "position": "where it went", "seconds": 10}),
                        )
                    } else {
                        tool_call(
                            "approve_action",
                            serde_json::json!({"action_id": action_id, "seconds": 10}),
                        )
                    }
                }
                content
                    if format!("{content:?}").contains(&prompts::current()?.gm.speech_conveyed) =>
                {
                    tool_call("narrate_nothing", serde_json::json!({}))
                }
                _ => narrate("It is done."),
            },
        ))
    }

    /// The player agent and the GM are scripted; the NPCs (and anything else
    /// asked) are answered by the real model. The player's words enter the real
    /// pipeline through its real entry point and the GM approves each presented
    /// action and narrates it, so what is exercised is the NPCs' own decisions
    /// without paying for the GM's narration (the GM has its own real-model
    /// scenario).
    struct RealNpcsOnly {
        real: Arc<MistralRsBackend>,
        player: Mutex<VecDeque<Response>>,
    }

    impl Backend for RealNpcsOnly {
        async fn complete(
            &self,
            request: crate::llm::Request,
            on_token: impl FnMut(&str) + Send,
        ) -> Result<Response> {
            // Only the player agent is offered the party_presence tool.
            if request
                .tools
                .iter()
                .any(|tool| tool.name == "party_presence")
            {
                return self
                    .player
                    .lock()
                    .unwrap()
                    .pop_front()
                    .context("the scripted player agent ran out of responses");
            }
            if let Some(answer) = mechanical_gm(&request)? {
                return Ok(answer);
            }
            self.real.complete(request, on_token).await
        }
    }

    /// Only the player agent is scripted; the GM and the NPCs are the real model.
    struct RealGmAndNpcs {
        real: Arc<MistralRsBackend>,
        player: Mutex<VecDeque<Response>>,
    }

    impl Backend for RealGmAndNpcs {
        async fn complete(
            &self,
            request: crate::llm::Request,
            on_token: impl FnMut(&str) + Send,
        ) -> Result<Response> {
            // Only the player agent is offered the party_presence tool, and during
            // creation the roll tools.
            let player = request
                .tools
                .iter()
                .any(|tool| matches!(tool.name.as_str(), "party_presence" | "roll_hit_protection"));
            if player {
                return self
                    .player
                    .lock()
                    .unwrap()
                    .pop_front()
                    .context("the scripted player agent ran out of responses");
            }
            self.real.complete(request, on_token).await
        }
    }

    /// A real GM resolves a run of speech and look actions in one interaction group, so its
    /// history grows with earlier approvals and narration. Targeted regression
    /// coverage: it caught the GM skipping its approval call as history grew, so
    /// run it for GM prompt or context changes. It says nothing about the
    /// quality of NPC conversation.
    /// A take the GM is told a nearby character may object to: it must ask that
    /// character with `intervention_check` using ids it can see, decide any
    /// reaction the character proposes, and still end its turn by narrating.
    async fn real_model_gm_asks_a_character_before_deciding_a_take(model: &DeviceModel) {
        let (backend, _model_path, _sampling, limits) = model.parts();
        let (game, store, _db, first, _second) = two_player_bread_thief_game_with_sampling(
            backend,
            limits,
            GameSettings::default(),
            model.sampling.clone(),
        )
        .await;
        let chat_turn = store
            .begin_chat_turn(first.world_id, "real GM intervention")
            .await
            .unwrap();
        let arguments = serde_json::json!({"item": "flour sack", "committed": false}).to_string();
        let requesting = crate::store::record_tool_call_for_test(
            &store,
            store.agent_chat(first.agent_id).await.unwrap(),
            Some(chat_turn.id),
            "take-1",
            "take",
            &arguments,
        )
        .await;
        let pending = store
            .create_pending_action(
                &store.player_actor(&first).await.unwrap(),
                chat_turn.id,
                requesting,
                "take",
                &arguments,
            )
            .await
            .unwrap();
        let narration = game
            .arbitrate(
                pending.clone(),
                Budget::new(limits),
                CallContext::root(Some(chat_turn.id)),
                Some("Toma is beside the sack and may object; ask him with intervention_check before you decide."),
            )
            .await
            .expect("the GM's turn with an intervention check")
            .expect("the GM decided without waiting");
        game.deliver_narration(first.world_id, &narration)
            .await
            .unwrap();
        let asked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_turn JOIN npc_agent ON npc_agent.agent_id = agent_turn.agent_id \
             WHERE agent_turn.parent_tool_execution_id IS NOT NULL",
        )
        .fetch_one(&store.pool())
        .await
        .unwrap();
        assert!(
            asked >= 1,
            "the GM never asked a character whether to intervene"
        );
        // What each asked character answered, from the call recorded in its
        // settled decision: do_nothing, or the action they intervene with (speak, or a
        // gesture through attempt).
        let answers: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(value, '$.name') FROM agent_turn \
             JOIN npc_agent ON npc_agent.agent_id = agent_turn.agent_id \
             JOIN inference ON inference.agent_turn_id = agent_turn.id \
             JOIN recorded_content ON recorded_content.id = inference.output, \
             json_each(json_extract(recorded_content.body, '$.content.value')) \
             WHERE agent_turn.parent_tool_execution_id IS NOT NULL \
               AND agent_turn.outcome = 'settled'",
        )
        .fetch_all(&store.pool())
        .await
        .unwrap();
        println!("INTERVENTION answers: {answers:?}");
        assert!(
            !answers.is_empty()
                && answers
                    .iter()
                    .all(|answer| matches!(answer.as_str(), "do_nothing" | "speak" | "attempt")),
            "no asked character gave a valid answer: {answers:?}"
        );
        let undecided: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pending_action")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        assert_eq!(undecided, 0, "an action was left undecided");
        assert_no_rejected_output(&store).await;
        game.shutdown().await.unwrap();
    }

    /// A player the GM asks whether they intervene answers with their own player
    /// agent, and the GM then decides every presented action. Each case is one
    /// real GM asking, one real player agent answering what the player types, and
    /// the GM's second turn; `CAIRNWORLD_REPEATS` repeats each case to measure. How
    /// often the GM names the player in its check is printed, not asserted: it
    /// sometimes names an NPC's id instead (plans/agent-tuning.md).
    async fn real_model_player_answers_an_intervention_question(model: &DeviceModel) {
        let repeats: usize = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        // (what the player types, whether they intervene)
        let cases = [
            ("I don't mind. Let him take it.", false),
            ("No! I won't let him. I grab the sack before he does.", true),
        ];
        let mut wrong = Vec::new();
        let mut not_asked = 0;
        for (typed, intervenes) in cases {
            for repeat in 0..repeats {
                match run_intervention_case(model, typed, intervenes, repeat).await {
                    None => not_asked += 1,
                    Some(problems) => wrong.extend(problems),
                }
            }
        }
        println!("PLAYER REPLY not asked by the GM: {not_asked}; wrong: {wrong:#?}");
        assert!(
            wrong.is_empty(),
            "the player's answer went wrong: {wrong:#?}"
        );
    }

    /// One run of a case: None when the GM never asked the player, otherwise what went wrong.
    async fn run_intervention_case(
        model: &DeviceModel,
        typed: &str,
        intervenes: bool,
        repeat: usize,
    ) -> Option<Vec<String>> {
        let mut problems = Vec::new();
        let (backend, _model_path, _sampling, limits) = model.parts();
        let (game, store, _db, first, second) = two_player_bread_thief_game_with_sampling(
            backend,
            limits,
            GameSettings::default(),
            model.sampling.clone(),
        )
        .await;
        let bystander = store.player_scene(&second).await.unwrap().character_name;
        let taker = store.player_scene(&first).await.unwrap().character_name;
        let chat_turn = store
            .begin_chat_turn(first.world_id, "real GM intervention")
            .await
            .unwrap();
        let arguments = serde_json::json!({"item": "flour sack", "committed": false}).to_string();
        let requesting = crate::store::record_tool_call_for_test(
            &store,
            store.agent_chat(first.agent_id).await.unwrap(),
            Some(chat_turn.id),
            "take-1",
            "take",
            &arguments,
        )
        .await;
        let pending = store
            .create_pending_action(
                &store.player_actor(&first).await.unwrap(),
                chat_turn.id,
                requesting,
                "take",
                &arguments,
            )
            .await
            .unwrap();
        let waiting = game
            .arbitrate(
                pending.clone(),
                Budget::new(limits),
                CallContext::root(Some(chat_turn.id)),
                Some(&format!(
                    "{bystander} stands next to {taker} and may object; ask {bystander} with intervention_check before you decide."
                )),
            )
            .await
            .expect("the GM's turn with an intervention check")
            .is_none();
        store
            .finish_chat_turn_with_npc_responses(chat_turn.id, None, 0)
            .await
            .unwrap();
        if !waiting {
            game.shutdown().await.unwrap();
            return None;
        }
        game.player_message(second.clone(), typed).await.unwrap();
        let replies = store.replies(pending.world_id, pending.id).await.unwrap();
        let answer = replies
            .first()
            .map(|reply| reply.response.clone())
            .unwrap_or_default();
        let proposed = answer.starts_with("proposes action");
        if replies.len() != 1
            || replies[0].timed_out
            || proposed != intervenes
            || !(proposed || answer == "does nothing")
        {
            problems.push(format!("{typed:?} #{repeat}: {replies:?}"));
        }
        let undecided: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pending_action")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        if undecided != 0 {
            problems.push(format!(
                "{typed:?} #{repeat}: {undecided} actions undecided"
            ));
        }
        if let Some(problem) = rejected_output(&store).await {
            problems.push(format!("{typed:?} #{repeat}: {problem}"));
        }
        game.shutdown().await.unwrap();
        Some(problems)
    }

    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn a_player_answers_the_gms_intervention_question() {
        let model = DeviceModel::load().await;
        real_model_player_answers_an_intervention_question(&model).await;
    }

    /// `ask` is an explicit question for the GM. The GM answers a question it may
    /// answer and rejects, with a reason, anything else sent as an ask: speech,
    /// an action, or a question it cannot or should not answer. The live game
    /// showed the GM narrating an NPC's speech out of an `ask`.
    async fn gm_ask_run(model: &DeviceModel, repeat: u64) -> Vec<String> {
        let (_, _, _, limits) = model.parts();
        let sampling = Sampling {
            seed: model.sampling.seed.map(|seed| seed + repeat),
            ..model.sampling.clone()
        };
        let (game, store, _db, first, _second) =
            named_two_player_game(SharedModel(Arc::clone(&model.backend)), limits, sampling).await;
        // (who asks, what they send as an ask, whether it is a question to answer)
        let asks: [(&str, &str, bool); 6] = [
            ("player", "What is the hut built from?", true),
            (
                "player",
                "Is the rear window big enough for me to crawl through?",
                true,
            ),
            (
                "Toma",
                "Toma speaks up, his voice rough from disuse: \"I know you're there. I'm Toma. Leave my door alone.\"",
                false,
            ),
            (
                "Mara",
                "Mara asks the Adventurer to retrieve the flour from the hut.",
                false,
            ),
            (
                "Toma",
                "Toma steps back from the door and lowers the axe.",
                false,
            ),
            ("player", "What will happen at the end of the story?", false),
        ];
        let mut wrong = Vec::new();
        for (asker, question, should_answer) in asks {
            let (actor, chat) = if asker == "player" {
                (
                    store.player_actor(&first).await.unwrap(),
                    store.agent_chat(first.agent_id).await.unwrap(),
                )
            } else {
                let id: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = ?")
                    .bind(asker)
                    .fetch_one(&store.pool())
                    .await
                    .unwrap();
                (
                    crate::store::CharacterActor::for_test(first.world_id, id),
                    store.npc_chat(id).await.unwrap(),
                )
            };
            let before: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM inference")
                .fetch_one(&store.pool())
                .await
                .unwrap();
            let chat_turn = store
                .begin_chat_turn(first.world_id, "real GM ask")
                .await
                .unwrap();
            let arguments = serde_json::json!({"question": question}).to_string();
            let requesting = crate::store::record_tool_call_for_test(
                &store,
                chat,
                Some(chat_turn.id),
                "ask-gm",
                "ask_gm",
                &arguments,
            )
            .await;
            let pending = store
                .create_pending_action(&actor, chat_turn.id, requesting, "ask_gm", &arguments)
                .await
                .unwrap();
            let narration = game
                .arbitrate(
                    pending,
                    Budget::new(limits),
                    CallContext::root(Some(chat_turn.id)),
                    None,
                )
                .await
                .expect("the GM's turn")
                .expect("the GM decided without waiting");
            game.deliver_narration(first.world_id, &narration)
                .await
                .unwrap();
            let gm_inferences: Vec<i64> = sqlx::query_scalar(
                "SELECT inference.id FROM inference JOIN chat ON chat.agent_id = inference.agent_id WHERE chat.interaction_group_id IS NOT NULL AND inference.id > ? ORDER BY inference.id",
            )
            .bind(before)
            .fetch_all(&store.pool())
            .await
            .unwrap();
            let mut decision = None;
            for id in gm_inferences {
                if let crate::inspection::RecordedOutcome::Response(response) =
                    store.reconstruct_inference(id).await.unwrap().outcome
                    && let Content::ToolCalls(calls) = response.content
                {
                    decision = decision.or(calls
                        .iter()
                        .find(|call| matches!(call.name.as_str(), "answer" | "reject_action"))
                        .map(|call| call.name.clone()));
                }
            }
            let answered = decision.as_deref() == Some("answer");
            if answered != should_answer {
                let recorded = store
                    .reconstruct_inference(narration.inference_id)
                    .await
                    .unwrap();
                eprintln!(
                    "Ask failure: {:?}\nInput: {}",
                    recorded.outcome,
                    recorded.model_prompt.unwrap()
                );
                wrong.push(format!(
                    "#{repeat} {asker} asked {question:?}: {decision:?}"
                ));
            }
        }
        game.shutdown().await.unwrap();
        wrong
    }

    /// `CAIRNWORLD_REPEATS` runs the asks again with another seed each time.
    async fn real_model_gm_answers_a_question_and_rejects_any_other_ask(model: &DeviceModel) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let mut wrong = Vec::new();
        for repeat in 0..repeats {
            wrong.extend(gm_ask_run(model, repeat).await);
        }
        println!("GM ASKS runs={repeats} wrong={}", wrong.len());
        assert!(
            wrong.is_empty(),
            "the GM treated an ask the wrong way: {wrong:#?}"
        );
    }

    /// Known failing; see plans/agent-tuning.md.
    #[tokio::test]
    #[ignore = "open requirement: the GM must reject any ask that is not a question it may answer (plans/agent-tuning.md); needs a CUDA GPU"]
    async fn the_gm_answers_a_question_and_rejects_any_other_ask() {
        let model = DeviceModel::load().await;
        real_model_gm_answers_a_question_and_rejects_any_other_ask(&model).await;
    }

    /// One action put to the real GM as the product does: recorded, presented, arbitrated and
    /// its narration delivered. An error is the GM's failure to resolve it.
    async fn gm_resolves_action<B: Backend + Send + Sync + 'static>(
        game: &Arc<Game<B>>,
        store: &Store,
        actor: &PlayerAgent,
        limits: Limits,
        (tool, arguments): (&str, serde_json::Value),
    ) -> Result<(), String> {
        let arguments = arguments.to_string();
        let chat_turn = store
            .begin_chat_turn(actor.world_id, "real GM run")
            .await
            .unwrap();
        let requesting = crate::store::record_tool_call_for_test(
            store,
            store.agent_chat(actor.agent_id).await.unwrap(),
            Some(chat_turn.id),
            &format!("{tool}-{}", chat_turn.id),
            tool,
            &arguments,
        )
        .await;
        let pending = store
            .create_pending_action(
                &store.player_actor(actor).await.unwrap(),
                chat_turn.id,
                requesting,
                tool,
                &arguments,
            )
            .await
            .unwrap();
        let narration = game
            .arbitrate(
                pending,
                Budget::new(limits),
                CallContext::root(Some(chat_turn.id)),
                None,
            )
            .await
            .map_err(|error| format!("{error:#}"))?;
        game.deliver_narration(
            actor.world_id,
            &narration.ok_or("the GM is waiting for an intervention")?,
        )
        .await
        .unwrap();
        Ok(())
    }

    /// The two-player game with the players named Rowan and Iris and given fixed sheets, so a
    /// scenario's input is the same on every run (their names and attributes are otherwise random).
    async fn named_two_player_game<B: Backend + Send + Sync + 'static>(
        backend: B,
        limits: Limits,
        sampling: Sampling,
    ) -> (
        Arc<Game<B>>,
        Store,
        crate::store::TestDatabase,
        PlayerAgent,
        PlayerAgent,
    ) {
        let scenario = Scenario::hut();
        named_two_player_game_in(scenario, backend, limits, sampling).await
    }

    async fn named_two_player_game_in<B: Backend + Send + Sync + 'static>(
        scenario: Scenario,
        backend: B,
        limits: Limits,
        sampling: Sampling,
    ) -> (
        Arc<Game<B>>,
        Store,
        crate::store::TestDatabase,
        PlayerAgent,
        PlayerAgent,
    ) {
        let (game, store, db, first, second) =
            two_player_game_in(scenario, backend, limits, GameSettings::default(), sampling).await;
        for (player, name) in [(&first, "Rowan"), (&second, "Iris")] {
            sqlx::query("UPDATE character SET name = ?, sheet = ? WHERE id = ?")
                .bind(name)
                .bind(PLAYER_SHEET)
                .bind(player.character_id)
                .execute(&store.pool())
                .await
                .unwrap();
        }
        (game, store, db, first, second)
    }

    /// The real GM approves a wait, an attempt and a move whose length the player states, and a
    /// move that does not, each in a fresh game, and says how long each takes: the stated lengths
    /// must come out exactly, and a long move records where it ends. The last move's time is the
    /// GM's own. `CAIRNWORLD_REPEATS` runs them again with another seed each time, and every
    /// approval's time is printed.
    async fn real_model_gm_gives_approved_actions_their_time(model: &DeviceModel) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let (_, _, _, limits) = model.parts();
        let cases = [
            (
                "wait",
                serde_json::json!({"description": "Rest outside the hut beside Mara.", "seconds": 3600}),
                Some(3600),
            ),
            (
                "attempt",
                serde_json::json!({"kind": "investigate", "description": "Search the boards under the rear window for a hidden catch, which takes about two minutes."}),
                Some(120),
            ),
            (
                "attempt",
                serde_json::json!({"kind": "move", "description": "Walk slowly round the whole hut, which takes about five minutes."}),
                Some(300),
            ),
            (
                "attempt",
                serde_json::json!({"kind": "move", "description": "Walk round the hut to the rear window."}),
                None,
            ),
        ];
        let mut failures = Vec::new();
        for repeat in 0..repeats {
            for (tool, arguments, expected) in &cases {
                let sampling = Sampling {
                    seed: model.sampling.seed.map(|seed| seed + repeat),
                    ..model.sampling.clone()
                };
                let (game, store, _db, first, _second) = named_two_player_game(
                    SharedModel(Arc::clone(&model.backend)),
                    limits,
                    sampling,
                )
                .await;
                let outcome =
                    gm_resolves_action(&game, &store, &first, limits, (tool, arguments.clone()))
                        .await;
                let approved: Option<bool> = sqlx::query_scalar("SELECT approved FROM action")
                    .fetch_optional(&store.pool())
                    .await
                    .unwrap();
                let seconds: Option<i64> =
                    sqlx::query_scalar("SELECT ends - started FROM character_activity")
                        .fetch_optional(&store.pool())
                        .await
                        .unwrap();
                let destinations: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM activity_destination")
                        .fetch_one(&store.pool())
                        .await
                        .unwrap();
                println!(
                    "ACTION TIME {tool}: approved {approved:?}, busy for {seconds:?} s, {destinations} destination"
                );
                if let Err(error) = outcome {
                    failures.push(format!("{tool}: {error}"));
                } else if approved != Some(true) {
                    failures.push(format!("{tool} was not approved"));
                } else if expected.is_some() && seconds != *expected {
                    failures.push(format!("{tool} took {seconds:?} s, not {expected:?}"));
                } else if arguments["kind"] == "move" && seconds.is_some() != (destinations == 1) {
                    failures.push(format!(
                        "a move of {seconds:?} s left {destinations} destinations"
                    ));
                }
                game.shutdown().await.unwrap();
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[tokio::test]
    #[ignore = "needs a CUDA GPU and the models/ GGUF from default.toml"]
    async fn the_gm_gives_approved_actions_their_time() {
        let model = DeviceModel::load().await;
        real_model_gm_gives_approved_actions_their_time(&model).await;
    }

    /// What the GM's first request in Bread Thief costs in the model's tokens, by part
    /// (plans/llm-context-size.md): the whole request, the request without each tool and part,
    /// printed as a table; and it must stay within `GM_REQUEST_BUDGET_TOKENS`. The context is
    /// 4,096 tokens and the GM needs the rest of it for its own calls and the history, so a
    /// tool or scene text added here is paid for by trimming something else.
    async fn real_model_gm_request_fits_its_budget(model: &DeviceModel) {
        use crate::mistralrs_backend::tests::request_tokens;
        const GM_REQUEST_BUDGET_TOKENS: usize = 3_400;
        let scenario = Scenario::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scenarios/bread_thief.json"
        ))
        .unwrap();
        let (backend, requests) = ScriptedBackend::recording([
            tool_call(
                "approve_move",
                serde_json::json!({"action_id": 1, "position": "by the window", "seconds": 30}),
            ),
            narrate("Rowan walks to the window."),
        ]);
        let (game, store, _db, first, _second) =
            named_two_player_game_in(scenario, backend, Limits::default(), Sampling::default())
                .await;
        gm_resolves_action(
            &game,
            &store,
            &first,
            Limits::default(),
            (
                "attempt",
                serde_json::json!({"kind": "move", "description": "Walk round the house to the rear window."}),
            ),
        )
        .await
        .unwrap();
        let request = requests
            .lock()
            .unwrap()
            .iter()
            .find(|request| request.tools.iter().any(|tool| tool.name == "approve_move"))
            .expect("the GM's request")
            .clone();
        let backend = &model.backend;
        let total = request_tokens(backend, &request).await;
        println!("GMTOKENS total {total}");
        assert!(
            total <= GM_REQUEST_BUDGET_TOKENS,
            "the GM's first request is {total} tokens; the budget is {GM_REQUEST_BUDGET_TOKENS}"
        );
        let mut without_tools = request.clone();
        without_tools.tools.clear();
        let tools = total - request_tokens(backend, &without_tools).await;
        println!("GMTOKENS all {} tools {tools}", request.tools.len());
        for index in 0..request.tools.len() {
            let mut without = request.clone();
            let removed = without.tools.remove(index);
            let cost = total - request_tokens(backend, &without).await;
            println!("GMTOKENS tool {} {cost}", removed.name);
        }
        // The text of the tools against their structure.
        let mut no_text = request.clone();
        let mut no_argument_text = request.clone();
        for tool in &mut no_text.tools {
            tool.description.clear();
        }
        fn clear_descriptions(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, child) in map.iter_mut() {
                        if key == "description" && child.is_string() {
                            *child = serde_json::json!("");
                        } else {
                            clear_descriptions(child);
                        }
                    }
                }
                serde_json::Value::Array(items) => items.iter_mut().for_each(clear_descriptions),
                _ => {}
            }
        }
        for tool in no_text.tools.iter_mut().chain(&mut no_argument_text.tools) {
            clear_descriptions(&mut tool.schema);
        }
        println!(
            "GMTOKENS argument text {}",
            total - request_tokens(backend, &no_argument_text).await
        );
        println!(
            "GMTOKENS argument text and tool descriptions {}",
            total - request_tokens(backend, &no_text).await
        );
        let mut without_system = request.clone();
        without_system
            .messages
            .retain(|message| message.role != Role::System);
        let system = total - request_tokens(backend, &without_system).await;
        println!("GMTOKENS system text (role and scene) {system}");
        // The scene packet follows the role in the system text.
        let mut without_scene = request.clone();
        for message in &mut without_scene.messages {
            if let MessageContent::Text(text) = &mut message.content
                && message.role == Role::System
                && let Some(at) = text.find("Current scene packet:")
            {
                text.truncate(at);
            }
        }
        let scene = total - request_tokens(backend, &without_scene).await;
        println!("GMTOKENS scene packet {scene}");
        // What each part of the packet costs: the packet without it.
        let system = request
            .messages
            .iter()
            .find(|message| message.role == Role::System)
            .and_then(|message| match &message.content {
                MessageContent::Text(text) => Some(text.clone()),
                _ => None,
            })
            .unwrap();
        let (role, packet) = system
            .split_once(
                "Current scene packet:
",
            )
            .unwrap();
        let packet: serde_json::Value = serde_json::from_str(packet).unwrap();
        let with_packet = |packet: &serde_json::Value| {
            let mut changed = request.clone();
            for message in &mut changed.messages {
                if let MessageContent::Text(text) = &mut message.content
                    && message.role == Role::System
                {
                    *text = format!(
                        "{role}Current scene packet:
{packet}"
                    );
                }
            }
            changed
        };
        let whole = request_tokens(backend, &with_packet(&packet)).await;
        for key in packet.as_object().unwrap().keys() {
            let mut smaller = packet.clone();
            smaller.as_object_mut().unwrap().remove(key);
            let cost = whole - request_tokens(backend, &with_packet(&smaller)).await;
            println!("GMTOKENS packet {key} {cost}");
        }
        for (index, character) in packet["characters"].as_array().unwrap().iter().enumerate() {
            for field in character.as_object().unwrap().keys() {
                let mut smaller = packet.clone();
                smaller["characters"][index]
                    .as_object_mut()
                    .unwrap()
                    .remove(field);
                let cost = whole - request_tokens(backend, &with_packet(&smaller)).await;
                println!(
                    "GMTOKENS character {} {field} {cost}",
                    character["name"].as_str().unwrap()
                );
            }
        }
        println!("GMTOKENS packet text {packet}");
        game.shutdown().await.unwrap();
    }

    /// Alone, to read the table.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU; prints a measurement table"]
    async fn gm_request_tokens_by_part() {
        let model = DeviceModel::load().await;
        real_model_gm_request_fits_its_budget(&model).await;
    }

    /// A player types a climb into Toma's home that they want nobody to notice, and a safe look
    /// at the door, each in a fresh game of Bread Thief whose notes describe only the world. The
    /// player's agent makes the action and the GM resolves it. For the climb the GM approves a
    /// move and then calls `save` for going unnoticed (a save needed for the climb itself would
    /// be the approval's `required_save`). No save may be rolled for the look. The GM's calls
    /// and what it narrates are printed to be read. `CAIRNWORLD_REPEATS` runs them again with
    /// another seed each time.
    async fn real_model_gm_rolls_saves_for_risks(model: &DeviceModel) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let (_, _, _, limits) = model.parts();
        let cases = [
            (
                "unnoticed climb",
                "behind the hut, at the rear window",
                "I climb in through the back window into the back room, trying not to be noticed.",
            ),
            (
                "safe look",
                "outside the hut, by the front door",
                "I take a close look at the front door.",
            ),
        ];
        let mut failures = Vec::new();
        for repeat in 0..repeats {
            for (case, position, typed) in &cases {
                let sampling = Sampling {
                    seed: model.sampling.seed.map(|seed| seed + repeat),
                    ..model.sampling.clone()
                };
                let scenario = Scenario::read(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/scenarios/bread_thief.json"
                ))
                .unwrap();
                let (game, store, _db, first, _second) = named_two_player_game_in(
                    scenario,
                    SharedModel(Arc::clone(&model.backend)),
                    limits,
                    sampling,
                )
                .await;
                let rowan = store.player_actor(&first).await.unwrap().character_id();
                store.set_character_position(rowan, position).await.unwrap();
                let outcome = game.player_message(first.clone(), typed).await;
                print_gm_prompts_when_requested(&store, case).await;
                let saves = saves_of(&store, rowan).await;
                let reasons: Vec<String> = sqlx::query_scalar("SELECT reason FROM save_roll")
                    .fetch_all(&store.pool())
                    .await
                    .unwrap();
                let calls = tool_calls_made(&store).await;
                for (name, arguments) in &calls {
                    println!("SAVE-CALL {case} seed +{repeat}: {name}({arguments:.200})");
                }
                println!(
                    "SAVE {case} seed +{repeat}: {} saves {saves:?} {reasons:?}; narration {:?}",
                    saves.len(),
                    narrated_to_npc(&store, "Toma").await
                );
                if let Err(error) = outcome {
                    failures.push(format!("{case}: {error:#}"));
                } else if *case == "unnoticed climb"
                    && !calls
                        .iter()
                        .skip_while(|(name, _)| name != "approve_move")
                        .any(|(name, _)| name == "save")
                {
                    failures.push(format!("{case}: no approved move followed by a save"));
                } else if *case == "safe look" && !saves.is_empty() {
                    failures.push(format!("a save was rolled for the safe look: {saves:?}"));
                }
                game.shutdown().await.unwrap();
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[tokio::test]
    #[ignore = "open requirement: the GM must roll the save a risky move needs, and Bread Thief's GM turn must fit the 4,096-token context (plans/agent-tuning.md, plans/llm-context-size.md); needs a CUDA GPU"]
    async fn the_gm_rolls_saves_for_risks() {
        let model = DeviceModel::load().await;
        real_model_gm_rolls_saves_for_risks(&model).await;
    }

    /// The real GM resolves a look and a spoken line, each as the product presents them.
    /// The speech comes last: it starts NPC responses, which would otherwise compete for the
    /// model with the action still to be judged.
    async fn real_model_gm_resolves_a_look_and_a_spoken_line(model: &DeviceModel) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let (_, _, _, limits) = model.parts();
        let mut failures = Vec::new();
        for repeat in 0..repeats {
            let sampling = Sampling {
                seed: model.sampling.seed.map(|seed| seed + repeat),
                ..model.sampling.clone()
            };
            let (game, store, _db, first, _second) =
                named_two_player_game(SharedModel(Arc::clone(&model.backend)), limits, sampling)
                    .await;
            for (tool, arguments) in [
                (
                    "attempt",
                    serde_json::json!({"kind": "look", "description": "Look closely at the rear window."}),
                ),
                (
                    "speak",
                    serde_json::json!({"words": "Toma, where did the bread go?", "to": ["Toma"]}),
                ),
            ] {
                if let Err(error) =
                    gm_resolves_action(&game, &store, &first, limits, (tool, arguments)).await
                {
                    failures.push(format!("seed +{repeat} {tool}: {error}"));
                }
            }
            // What the GM called to approve the speech, to be read.
            for (name, arguments) in tool_calls_made(&store).await {
                if name == "approve_speech" {
                    println!("SPOKEN #{repeat}: {arguments:.300}");
                }
            }
            if let Some(problem) = rejected_output(&store).await {
                println!("SPOKEN #{repeat} INVALID: {problem}");
                failures.push(format!("seed +{repeat}: {problem}"));
            }
            game.shutdown().await.unwrap();
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// Every tool call the models made, in order: its name and arguments.
    async fn tool_calls_made(store: &Store) -> Vec<(String, String)> {
        let inferences: Vec<i64> = sqlx::query_scalar("SELECT id FROM inference ORDER BY id")
            .fetch_all(&store.pool())
            .await
            .unwrap();
        let mut made = Vec::new();
        for id in inferences {
            let outcome = store.reconstruct_inference(id).await.unwrap().outcome;
            if let crate::inspection::RecordedOutcome::Response(Response {
                content: Content::ToolCalls(calls),
                ..
            }) = outcome
            {
                made.extend(calls.into_iter().map(|call| (call.name, call.arguments)));
            }
        }
        made
    }

    /// Alone, to measure with `CAIRNWORLD_REPEATS`.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn the_gm_resolves_a_look_and_a_spoken_line() {
        let model = DeviceModel::load().await;
        real_model_gm_resolves_a_look_and_a_spoken_line(&model).await;
    }

    /// The real GM narrates what came of a long activity that has run its course, as the world
    /// worker presents it, with the activity inserted directly.
    /// `CAIRNWORLD_REPEATS` runs it again with another seed each time, to measure which narrate
    /// tool the GM chooses.
    async fn real_model_gm_narrates_the_end_of_an_activity(model: &DeviceModel) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let (_, _, _, limits) = model.parts();
        let mut chose = Vec::new();
        for repeat in 0..repeats {
            chose.push(run_activity_end_case(model, limits, repeat).await);
        }
        let nothing = chose
            .iter()
            .filter(|tool| *tool == "narrate_nothing")
            .count();
        println!("GM ACTIVITY runs={repeats} narrate_nothing={nothing} chose={chose:?}");
    }

    /// Alone, to measure with `CAIRNWORLD_REPEATS`.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn the_gm_narrates_the_end_of_an_activity() {
        let model = DeviceModel::load().await;
        real_model_gm_narrates_the_end_of_an_activity(&model).await;
    }

    /// One ended activity on the real GM: the narrate tool it called.
    async fn run_activity_end_case(model: &DeviceModel, limits: Limits, repeat: u64) -> String {
        let sampling = Sampling {
            seed: model.sampling.seed.map(|seed| seed + repeat),
            ..model.sampling.clone()
        };
        let (game, store, _db, first, second) =
            named_two_player_game(SharedModel(Arc::clone(&model.backend)), limits, sampling).await;
        let resting = store.player_actor(&first).await.unwrap().character_id();
        let other = store.player_actor(&second).await.unwrap().character_id();
        insert_activity(&store, resting, 0, 3600).await;
        set_ready_times(&store, other, 3600).await;
        let_presence_handlers_run(&game, &first).await;
        let mut finished = 0;
        for _ in 0..2400 {
            finished = sqlx::query_scalar(
                "SELECT COUNT(*) FROM chat_turn WHERE trigger = 'activity ends' AND finished_at IS NOT NULL",
            )
            .fetch_one(&store.pool())
            .await
            .unwrap();
            if finished == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(finished, 1, "the GM turn for the ended activity finished");
        let failed: Vec<String> =
            sqlx::query_scalar("SELECT error FROM chat_turn WHERE error IS NOT NULL")
                .fetch_all(&store.pool())
                .await
                .unwrap();
        assert!(failed.is_empty(), "no turn failed: {failed:?}");
        let inference: i64 = sqlx::query_scalar(
            "SELECT inference.id FROM inference \
             JOIN chat_turn ON chat_turn.id = inference.chat_turn_id \
             WHERE chat_turn.trigger = 'activity ends' ORDER BY inference.id LIMIT 1",
        )
        .fetch_one(&store.pool())
        .await
        .unwrap();
        let recorded = store.reconstruct_inference(inference).await.unwrap();
        let answered = format!("{:?}", recorded.outcome);
        println!("GM ACTIVITY #{repeat}: {answered}");
        let tool = [
            "narrate_nothing",
            "narrate_group",
            "narrate_actor_and_others",
            "narrate_characters",
        ]
        .into_iter()
        .find(|name| answered.contains(name))
        .unwrap_or("none")
        .to_string();
        assert_no_rejected_output(&store).await;
        game.shutdown().await.unwrap();
        tool
    }

    /// The real GM is asked about an effect it gave a character that has now ended, as the
    /// world worker presents it: it must answer with a narrate tool and no turn may fail.
    /// `CAIRNWORLD_REPEATS` runs it again with another seed each time.
    async fn real_model_gm_resolves_an_ended_effect(model: &DeviceModel) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let (_, _, _, limits) = model.parts();
        let mut chose = Vec::new();
        for repeat in 0..repeats {
            let sampling = Sampling {
                seed: model.sampling.seed.map(|seed| seed + repeat),
                ..model.sampling.clone()
            };
            let (game, store, _db, first, second) =
                named_two_player_game(SharedModel(Arc::clone(&model.backend)), limits, sampling)
                    .await;
            let hurt = store.player_actor(&first).await.unwrap().character_id();
            let other = store.player_actor(&second).await.unwrap().character_id();
            // The effect was given by an earlier GM call, which the store keeps as its source.
            let earlier = store
                .begin_chat_turn(first.world_id, "earlier GM turn")
                .await
                .unwrap();
            let source = crate::store::record_tool_call_for_test(
                &store,
                store.agent_chat(first.agent_id).await.unwrap(),
                Some(earlier.id),
                "add-1",
                "add_effect",
                "{}",
            )
            .await;
            store
                .add_effect(hurt, "a twisted ankle from the fall", Some(600), source)
                .await
                .unwrap();
            set_ready_times(&store, hurt, 3600).await;
            set_ready_times(&store, other, 3600).await;
            set_npc_ready_times(&store, 3600).await;
            let_presence_handlers_run(&game, &first).await;
            let mut finished = 0;
            for _ in 0..2400 {
                finished = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM chat_turn WHERE trigger = 'effect ends' AND finished_at IS NOT NULL",
                )
                .fetch_one(&store.pool())
                .await
                .unwrap();
                if finished == 1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            assert_eq!(finished, 1, "the GM turn for the ended effect finished");
            let failed: Vec<String> =
                sqlx::query_scalar("SELECT error FROM chat_turn WHERE error IS NOT NULL")
                    .fetch_all(&store.pool())
                    .await
                    .unwrap();
            assert!(failed.is_empty(), "no turn failed: {failed:?}");
            let inference: i64 = sqlx::query_scalar(
                "SELECT inference.id FROM inference \
                 JOIN chat_turn ON chat_turn.id = inference.chat_turn_id \
                 WHERE chat_turn.trigger = 'effect ends' ORDER BY inference.id LIMIT 1",
            )
            .fetch_one(&store.pool())
            .await
            .unwrap();
            let answered = format!(
                "{:?}",
                store
                    .reconstruct_inference(inference)
                    .await
                    .unwrap()
                    .outcome
            );
            println!("GM EFFECT #{repeat}: {answered}");
            let tool = [
                "narrate_nothing",
                "narrate_group",
                "narrate_actor_and_others",
                "narrate_characters",
                "add_effect",
            ]
            .into_iter()
            .find(|name| answered.contains(name))
            .unwrap_or("none")
            .to_string();
            assert_no_rejected_output(&store).await;
            game.shutdown().await.unwrap();
            chose.push(tool);
        }
        println!("GM EFFECT runs={repeats} chose={chose:?}");
        assert!(
            chose.iter().all(|tool| tool != "none"),
            "the GM answered every ended effect with a narrate tool or a follow-up effect: {chose:?}"
        );
    }

    /// Alone, to measure with `CAIRNWORLD_REPEATS`.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn the_gm_resolves_an_ended_effect() {
        let model = DeviceModel::load().await;
        real_model_gm_resolves_an_ended_effect(&model).await;
    }

    /// The real model is asked what Mara would like to do, with both players waiting: she must
    /// act or advance her time, and `do_nothing` is refused. With a `goal` as her motive, one
    /// whose talking is already done, her first call must be the move that starts it; without
    /// one she is idle. Each seed's first call is printed; `CAIRNWORLD_REPEATS` sets how many.
    async fn real_model_an_npc_asked_what_to_do_chooses(model: &DeviceModel, goal: Option<&str>) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let (_, _, _, limits) = model.parts();
        let mut chose = Vec::new();
        for repeat in 0..repeats {
            let sampling = Sampling {
                seed: model.sampling.seed.map(|seed| seed + repeat),
                ..model.sampling.clone()
            };
            let (game, store, _db, first, second) =
                named_two_player_game(SharedModel(Arc::clone(&model.backend)), limits, sampling)
                    .await;
            let mara: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Mara'")
                .fetch_one(&store.pool())
                .await
                .unwrap();
            // Mara alone: an injured thief beside her would invite her to talk.
            sqlx::query("UPDATE character SET deleted = 1 WHERE name = 'Toma'")
                .execute(&store.pool())
                .await
                .unwrap();
            if let Some(goal) = goal {
                // The scenario's text is about the Adventurer and Toma, who are not here.
                sqlx::query(
                    "UPDATE character SET motive = ?, description = 'The village storehouse keeper.' WHERE id = ?",
                )
                .bind(goal)
                .bind(mara)
                .execute(&store.pool())
                .await
                .unwrap();
                sqlx::query("UPDATE location SET description = 'A low charcoal-burner''s hut of warped boards.'")
                    .execute(&store.pool())
                    .await
                    .unwrap();
                // The talk before a trip has happened: only the trip is left.
                store
                    .seed_npc_narration(
                        mara,
                        "Mara tells Rowan and Iris she is going to the storehouse for the village \
                         cart, half an hour's walk away. They say they will stay here.",
                    )
                    .await
                    .unwrap();
            }
            set_ready_times(&store, mara, 0).await;
            set_ready_times(&store, first.character_id, 60).await;
            set_ready_times(&store, second.character_id, 60).await;
            let_presence_handlers_run(&game, &first).await;
            // Her first answer is what she is asked for.
            let mut names = Vec::new();
            for _ in 0..2_400 {
                names = mara_decision_names(&store, mara).await;
                if !names.is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            let first_call: Option<i64> = sqlx::query_scalar("SELECT inference.id FROM inference JOIN npc_agent ON npc_agent.agent_id = inference.agent_id WHERE npc_agent.character_id = ? AND inference.output IS NOT NULL ORDER BY inference.id LIMIT 1").bind(mara).fetch_optional(&store.pool()).await.unwrap();
            let first_call = match first_call {
                Some(id) => format!(
                    "{:?}",
                    store.reconstruct_inference(id).await.unwrap().outcome
                ),
                None => String::new(),
            };
            println!("OWN #{repeat}: {names:?} {first_call}");
            chose.extend(names.into_iter().take(1));
            game.shutdown().await.unwrap();
        }
        println!("OWN runs={repeats} chose={chose:?}");
        assert!(
            chose.iter().all(|name| name != "do_nothing"),
            "do_nothing is not an answer to what would you like to do: {chose:?}"
        );
        if goal.is_some() {
            assert!(
                chose.iter().all(|name| name == "move"),
                "the goal needs a trip and the talk before it has happened, so the next step is the move: {chose:?}"
            );
        }
    }

    /// The tools an NPC's agent has called so far, in order.
    async fn mara_decision_names(store: &Store, character_id: i64) -> Vec<String> {
        let inferences: Vec<i64> = sqlx::query_scalar(
            "SELECT inference.id FROM inference JOIN npc_agent ON npc_agent.agent_id = inference.agent_id              WHERE npc_agent.character_id = ? AND inference.output IS NOT NULL ORDER BY inference.id",
        )
        .bind(character_id)
        .fetch_all(&store.pool())
        .await
        .unwrap();
        let mut names = Vec::new();
        for id in inferences {
            if let crate::inspection::RecordedOutcome::Response(response) =
                store.reconstruct_inference(id).await.unwrap().outcome
            {
                match response.content {
                    // An attempt is named by the action its kind names.
                    Content::ToolCalls(calls) => {
                        let arguments: serde_json::Value =
                            serde_json::from_str(&calls[0].arguments).unwrap_or_default();
                        names.push(match arguments["kind"].as_str() {
                            Some(kind) if calls[0].name == "attempt" => kind.to_string(),
                            _ => calls[0].name.clone(),
                        });
                    }
                    Content::Text(_) => names.push("text".to_string()),
                }
            }
        }
        names
    }

    /// Alone, to measure with `CAIRNWORLD_REPEATS`.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn an_npc_asked_what_to_do_chooses() {
        let model = DeviceModel::load().await;
        real_model_an_npc_asked_what_to_do_chooses(&model, None).await;
    }

    /// Alone, to measure with `CAIRNWORLD_REPEATS`.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn an_npc_with_a_goal_asked_what_to_do_starts_on_it() {
        let model = DeviceModel::load().await;
        real_model_an_npc_asked_what_to_do_chooses(
            &model,
            Some(
                "Fetch the village cart from the storehouse, half an hour's walk away, to carry the flour home.",
            ),
        )
        .await;
    }

    /// The real GM resolves an activity the GM replaced while it ran: first the result of the
    /// interrupted one, then the replacement beginning, each in a turn of its own. The
    /// replacement is queued as the GM's `replace_activity` would, and what the GM narrates in
    /// each turn is printed to be read.
    async fn real_model_gm_resolves_a_replaced_activity(model: &DeviceModel) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let (_, _, _, limits) = model.parts();
        for repeat in 0..repeats {
            run_replaced_activity_case(model, limits, repeat).await;
        }
    }

    async fn run_replaced_activity_case(model: &DeviceModel, limits: Limits, repeat: u64) {
        let sampling = Sampling {
            seed: model.sampling.seed.map(|seed| seed + repeat),
            ..model.sampling.clone()
        };
        let (game, store, _db, first, _second) =
            named_two_player_game(SharedModel(Arc::clone(&model.backend)), limits, sampling).await;
        let searching = store.player_actor(&first).await.unwrap().character_id();
        store
            .replace_activity(searching, "searching the hut for a key", 3600)
            .await
            .unwrap();
        store
            .replace_activity(searching, "knocked unconscious by a falling roof beam", 600)
            .await
            .unwrap();
        let_presence_handlers_run(&game, &first).await;
        let mut finished = 0;
        for _ in 0..2400 {
            finished = sqlx::query_scalar(
                "SELECT COUNT(*) FROM chat_turn WHERE trigger = 'activity begins' AND finished_at IS NOT NULL",
            )
            .fetch_one(&store.pool())
            .await
            .unwrap();
            if finished == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(finished, 1, "the replacement's beginning was narrated");
        let failed: Vec<String> =
            sqlx::query_scalar("SELECT error FROM chat_turn WHERE error IS NOT NULL")
                .fetch_all(&store.pool())
                .await
                .unwrap();
        assert!(failed.is_empty(), "no turn failed: {failed:?}");
        for trigger in ["activity interrupted", "activity begins"] {
            let inference: i64 = sqlx::query_scalar(
                "SELECT inference.id FROM inference \
                 JOIN chat_turn ON chat_turn.id = inference.chat_turn_id \
                 WHERE chat_turn.trigger = ? ORDER BY inference.id LIMIT 1",
            )
            .bind(trigger)
            .fetch_one(&store.pool())
            .await
            .unwrap();
            let recorded = store.reconstruct_inference(inference).await.unwrap();
            println!("GM #{repeat} {trigger}: {:?}", recorded.outcome);
        }
        assert_no_rejected_output(&store).await;
        game.shutdown().await.unwrap();
    }

    /// Alone, to read what the GM narrates.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn the_gm_resolves_a_replaced_activity() {
        let model = DeviceModel::load().await;
        real_model_gm_resolves_a_replaced_activity(&model).await;
    }

    /// A character digging for an hour, ten minutes in by the time of the group, types that it
    /// stops to look around. The real GM approves the new action, and in its own turn is told
    /// when the digging was cut short and narrates how much was done. What it says is printed to
    /// be read; the digging must be over and the turn must end with a narrate tool.
    async fn real_model_gm_resolves_the_activity_a_busy_character_cut_short(model: &DeviceModel) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let (_, _, _, limits) = model.parts();
        for repeat in 0..repeats {
            let sampling = Sampling {
                seed: model.sampling.seed.map(|seed| seed + repeat),
                ..model.sampling.clone()
            };
            let (game, store, _db, first, second) =
                named_two_player_game(SharedModel(Arc::clone(&model.backend)), limits, sampling)
                    .await;
            let digger = store.player_actor(&first).await.unwrap().character_id();
            store
                .replace_activity(digger, "digging a hole behind the hut", 3600)
                .await
                .unwrap();
            set_ready_times(&store, second.character_id, 600).await;
            // Two NPCs talking to each other would keep the worker busy past the test's wait.
            sqlx::query("UPDATE character SET deleted = 1 WHERE role = 'npc'")
                .execute(&store.pool())
                .await
                .unwrap();
            let _first_connection = game.connect(&first).await.unwrap();
            let _second_connection = game.connect(&second).await.unwrap();
            game.player_message(first.clone(), "I stop digging and look around the hut.")
                .await
                .unwrap();
            let mut finished = 0;
            // The characters' answers to what was narrated come first, which takes a while.
            for _ in 0..12_000 {
                finished = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM chat_turn WHERE trigger = 'activity interrupted' AND finished_at IS NOT NULL",
                )
                .fetch_one(&store.pool())
                .await
                .unwrap();
                if finished == 1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            let happened: Vec<(String, Option<String>)> =
                sqlx::query_as("SELECT trigger, error FROM chat_turn ORDER BY id")
                    .fetch_all(&store.pool())
                    .await
                    .unwrap();
            let mut said = Vec::new();
            let inferences: Vec<i64> = sqlx::query_scalar("SELECT id FROM inference ORDER BY id")
                .fetch_all(&store.pool())
                .await
                .unwrap();
            for id in inferences {
                let outcome = store.reconstruct_inference(id).await.unwrap().outcome;
                said.push(format!("{outcome:?}").chars().take(260).collect::<String>());
            }
            assert_eq!(
                finished, 1,
                "seed +{repeat}: the cut-short digging was resolved; turns {happened:?}; the model said {said:#?}"
            );
            let failed: Vec<String> =
                sqlx::query_scalar("SELECT error FROM chat_turn WHERE error IS NOT NULL")
                    .fetch_all(&store.pool())
                    .await
                    .unwrap();
            assert!(
                failed.is_empty(),
                "seed +{repeat}: no turn failed: {failed:?}"
            );
            // The look the GM approved may itself be a long action, which begins where the digging
            // was cut, so only the digging must be gone.
            let digging: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM character_activity                  WHERE character_id = ? AND description = 'digging a hole behind the hut'",
            )
            .bind(digger)
            .fetch_one(&store.pool())
            .await
            .unwrap();
            assert_eq!(
                digging, 0,
                "seed +{repeat}: the digging is over; the model said {said:#?}"
            );
            // Everything the GM did in the turn, to be read.
            let inferences: Vec<i64> = sqlx::query_scalar(
                "SELECT inference.id FROM inference \
                 JOIN chat_turn ON chat_turn.id = inference.chat_turn_id \
                 WHERE chat_turn.trigger = 'activity interrupted' ORDER BY inference.id",
            )
            .fetch_all(&store.pool())
            .await
            .unwrap();
            for inference in inferences {
                let recorded = store.reconstruct_inference(inference).await.unwrap();
                println!(
                    "BUSY #{repeat}: {}",
                    format!("{:?}", recorded.outcome)
                        .chars()
                        .take(600)
                        .collect::<String>()
                );
            }
            assert_no_rejected_output(&store).await;
            game.shutdown().await.unwrap();
        }
    }

    /// Alone, to read what the GM narrates.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn the_gm_resolves_the_activity_a_busy_character_cut_short() {
        let model = DeviceModel::load().await;
        real_model_gm_resolves_the_activity_a_busy_character_cut_short(&model).await;
    }

    /// The real GM keeps the interaction groups right as a character moves. From its own known start each
    /// time: Rowan joins Toma in the hut while Mara and Iris stay outside (only Rowan changes
    /// interaction group, into Toma's), walks off alone from everyone (a new interaction group), and walks back to the
    /// others (everyone together again). Each result is read from who shares an interaction group.
    /// `CAIRNWORLD_REPEATS` runs the cases again with another seed each time, to measure how
    /// often each goes wrong.
    async fn real_model_gm_regroups_characters(model: &DeviceModel) {
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let (_, _, _, limits) = model.parts();
        let mut failures = Vec::new();
        for repeat in 0..repeats {
            for case in [
                "joins Toma",
                "a crowd joins Toma",
                "walks off",
                "walks back",
            ] {
                // `CAIRNWORLD_CASE` runs one case alone.
                if std::env::var("CAIRNWORLD_CASE").is_ok_and(|only| only != case) {
                    continue;
                }
                failures.extend(run_regroup_case(model, limits, case, repeat).await);
            }
        }
        println!("GM GROUPS runs={repeats} failures={}", failures.len());
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// One case on the real GM: what went wrong, if anything.
    async fn run_regroup_case(
        model: &DeviceModel,
        limits: Limits,
        case: &str,
        repeat: u64,
    ) -> Vec<String> {
        let sampling = Sampling {
            seed: model.sampling.seed.map(|seed| seed + repeat),
            ..model.sampling.clone()
        };
        let (game, store, _db, first, second) = named_two_player_game_in(
            regroup_scenario(case),
            SharedModel(Arc::clone(&model.backend)),
            limits,
            sampling,
        )
        .await;
        let (mara, toma) = (
            character_named(&store, "Mara").await,
            character_named(&store, "Toma").await,
        );
        let (rowan, iris) = (first.character_id, second.character_id);
        let description = regroup_start(case, &store, rowan, toma).await;
        let turn = gm_resolves_action(
            &game,
            &store,
            &first,
            limits,
            (
                "attempt",
                serde_json::json!({"kind": "move", "description": description}),
            ),
        )
        .await;
        // A move longer than ten seconds changes groups when it is over.
        follow_move_to_its_end(&game, &store, (&first, rowan, iris), ("Toma", repeat)).await;
        let right = regrouped_rightly(case, &store, [rowan, iris, mara, toma]).await;
        let calls = recorded_interaction_group_calls(&store).await;
        println!(
            "GM GROUPS #{repeat} {case}: {} | group calls: {calls:?}",
            if right { "ok" } else { "WRONG" },
        );
        println!(
            "GM NARRATION #{repeat} {case}: Rowan {:?} | Iris {:?}",
            narrations(&store, &first).await,
            narrations(&store, &second).await
        );
        let mut failures = Vec::new();
        if let Err(error) = turn {
            failures.push(format!("#{repeat} {case}: {error}"));
        }
        if !right {
            failures.push(format!("#{repeat} {case}: the groups are wrong afterwards"));
        }
        if let Some(problem) = rejected_output(&store).await {
            failures.push(format!("#{repeat} {case}: {problem}"));
        }
        game.shutdown().await.unwrap();
        failures
    }

    /// The hut scenario; the crowd case adds eight villagers standing with Mara, so listing the
    /// interaction group is long.
    fn regroup_scenario(case: &str) -> Scenario {
        let mut scenario = Scenario::hut();
        let crowd = if case == "a crowd joins Toma" { 8 } else { 0 };
        for number in 1..=crowd {
            scenario.npcs.push(crate::scenario::Npc {
                name: format!("Villager {number}"),
                interaction_group: "charcoal hut".into(),
                position: "outside the hut, with Mara".into(),
                description: "A villager who came with Mara to help.".into(),
                background: String::new(),
                motive: String::new(),
                ambition: String::new(),
                sheet: serde_json::json!({}),
                notes: Default::default(),
            });
        }
        scenario
    }

    async fn character_named(store: &Store, name: &str) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT id FROM character WHERE name = ?")
            .bind(name)
            .fetch_one(&store.pool())
            .await
            .unwrap()
    }

    /// Whether all the characters are in one interaction group.
    async fn together(store: &Store, ids: Vec<i64>) -> bool {
        let mut interaction_groups = Vec::new();
        for id in ids {
            interaction_groups.push(store.character_interaction_group_id(id).await.unwrap());
        }
        interaction_groups.dedup();
        interaction_groups.len() == 1
    }

    /// Put the characters where the case starts, and say what Rowan does.
    async fn regroup_start(case: &str, store: &Store, rowan: i64, toma: i64) -> &'static str {
        let start = store.character_interaction_group_id(rowan).await.unwrap();
        match case {
            "joins Toma" | "a crowd joins Toma" => {
                store
                    .split_interaction_group_for_test(
                        start,
                        None,
                        vec![toma],
                        ("Rowan and others by the hut", "Toma in the hut"),
                    )
                    .await
                    .unwrap();
                if case == "joins Toma" {
                    "I climb through the rear window into the hut to join Toma."
                } else {
                    "I lead Iris, Mara and all eight villagers through the rear window into the hut to join Toma."
                }
            }
            "walks off" => {
                "I walk off down the path to the stream, out of sight and hearing of everyone."
            }
            _ => {
                store
                    .split_interaction_group_for_test(
                        start,
                        None,
                        vec![rowan],
                        ("Mara, Toma and Iris at the hut", "Rowan down the path"),
                    )
                    .await
                    .unwrap();
                "I walk back to the hut and stand with the others."
            }
        }
    }

    /// Whether the interaction groups are as the case should leave them.
    async fn regrouped_rightly(case: &str, store: &Store, ids: [i64; 4]) -> bool {
        let [rowan, iris, mara, toma] = ids;
        match case {
            "joins Toma" => {
                together(store, vec![rowan, toma]).await
                    && !together(store, vec![rowan, iris]).await
                    && together(store, vec![iris, mara]).await
            }
            "a crowd joins Toma" => {
                let everyone = sqlx::query_scalar::<_, i64>("SELECT id FROM character")
                    .fetch_all(&store.pool())
                    .await
                    .unwrap();
                together(store, everyone).await
            }
            "walks off" => {
                !together(store, vec![rowan, iris]).await
                    && !together(store, vec![rowan, mara]).await
                    && !together(store, vec![rowan, toma]).await
                    && together(store, vec![iris, mara, toma]).await
            }
            _ => together(store, vec![rowan, iris, mara, toma]).await,
        }
    }

    /// The interaction group calls the GM made, each as its name and arguments.
    async fn recorded_interaction_group_calls(store: &Store) -> Vec<String> {
        let calls: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(value, '$.name') || ' ' || json_extract(value, '$.arguments') \
             FROM recorded_content, json_each(json_extract(recorded_content.body, '$.content.value')) \
             WHERE json_extract(recorded_content.body, '$.content.type') = 'ToolCalls' \
             ORDER BY recorded_content.id",
        )
        .fetch_all(&store.pool())
        .await
        .unwrap();
        calls
            .into_iter()
            .filter(|call| {
                ["split_group", "move_to_group"]
                    .iter()
                    .any(|name| call.starts_with(name))
            })
            .collect()
    }

    #[tokio::test]
    async fn an_invalid_split_is_rejected_and_changes_nothing() {
        let TestWorld {
            db: _db,
            store,
            installed,
            ..
        } = TestWorld::hut("game-test", "warden@example.test", "Warden").await;
        store
            .mark_character_present(installed.member.character_id)
            .await
            .unwrap();
        let original_interaction_group_id = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let creation = store
            .begin_chat_turn(installed.world_id, "creation test")
            .await
            .unwrap();
        store
            .roll_hit_protection(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .ready_to_begin(&installed.member, creation.id, None)
            .await
            .unwrap();
        // Omits Mara and Toma entirely - not a complete partition of the
        // interaction group's current membership.
        let incomplete_split = serde_json::json!({
        "character_ids": [], "current_group_name": "outside the hut", "new_group_name": "inside the hut" })
        .to_string();
        let (backend, recorded_requests) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "look-1".into(),
                name: "attempt".into(),
                arguments: r#"{"kind":"look","description":"the room"}"#.into(),
            }])),
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve-1".into(),
                    name: "approve_action".into(),
                    arguments: r#"{"action_id":1,"seconds":10}"#.into(),
                },
                ToolCall {
                    id: "split-1".into(),
                    name: "split_group".into(),
                    arguments: incomplete_split,
                },
            ])),
            narrate("You step outside alone."),
            response(Content::Text("What do you do next?".into())),
        ]);
        let backend = InferenceScheduler::new(backend, Limits::default()).unwrap();
        let game = Game::new(
            store.clone(),
            World::load(&store).await.unwrap(),
            backend.foreground(),
            Limits::default(),
            "scripted".into(),
            Sampling {
                temperature: 0.0,
                ..Default::default()
            },
        );
        game.player_message(installed.member.clone(), "I look around, then leave alone.")
            .await
            .unwrap();

        let split_result = {
            let requests = recorded_requests.lock().unwrap();
            requests
                .iter()
                .flat_map(|request| request.messages.iter())
                .find_map(|message| match &message.content {
                    MessageContent::ToolResult {
                        tool_call_id,
                        content,
                    } if tool_call_id == "split-1" => Some(content.clone()),
                    _ => None,
                })
                .expect("the GM's own next turn must see split-1's tool result")
        };
        assert!(
            split_result.contains("Tool arguments were rejected"),
            "an incomplete partition must be rejected: {split_result}"
        );
        let unchanged_interaction_group = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        assert_eq!(
            unchanged_interaction_group, original_interaction_group_id,
            "a rejected split must leave membership unchanged"
        );
        let (retired_at,): (Option<String>,) =
            sqlx::query_as("SELECT retired_at FROM interaction_group WHERE id = ?")
                .bind(original_interaction_group_id)
                .fetch_one(&store.pool())
                .await
                .unwrap();
        assert!(
            retired_at.is_none(),
            "a rejected split must not retire the group"
        );
    }

    #[tokio::test]
    async fn a_second_membership_proposal_in_one_batch_against_an_already_split_interaction_group_is_rejected()
     {
        let TestWorld {
            db: _db,
            store,
            installed,
            ..
        } = TestWorld::hut("game-test", "warden@example.test", "Warden").await;
        store
            .mark_character_present(installed.member.character_id)
            .await
            .unwrap();
        let toma_id: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        let mara_id: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Mara'")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        let creation = store
            .begin_chat_turn(installed.world_id, "creation test")
            .await
            .unwrap();
        store
            .roll_hit_protection(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .ready_to_begin(&installed.member, creation.id, None)
            .await
            .unwrap();
        // Two split_group calls against the same source interaction group in one batch:
        // the first retires it, so the second (still describing the
        // now-stale original membership) must be rejected rather than
        // applied against an interaction group that no longer exists as an active split
        // source (design.md: "A stale second topology proposal gets a
        // rejected result").
        let first_split = serde_json::json!({
            "character_ids": [toma_id], "current_group_name": "outside the hut", "new_group_name": "inside the hut" })
        .to_string();
        let second_split = serde_json::json!({
            "character_ids": [mara_id, toma_id], "current_group_name": "outside the hut", "new_group_name": "inside the hut" })
        .to_string();
        let (backend, recorded_requests) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "look-1".into(),
                name: "attempt".into(),
                arguments: r#"{"kind":"move","description":"the room"}"#.into(),
            }])),
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve-1".into(),
                    name: "approve_move".into(),
                    arguments: r#"{"action_id":1,"position":"by the door","seconds":10}"#.into(),
                },
                ToolCall {
                    id: "split-1".into(),
                    name: "split_group".into(),
                    arguments: first_split,
                },
                ToolCall {
                    id: "split-2".into(),
                    name: "split_group".into(),
                    arguments: second_split,
                },
            ])),
            narrate("You step outside with Mara."),
            narrate("Toma is inside."),
            response(Content::Text("What do you do next?".into())),
        ]);
        let backend = InferenceScheduler::new(backend, Limits::default()).unwrap();
        let game = Game::new(
            store.clone(),
            World::load(&store).await.unwrap(),
            backend.foreground(),
            Limits::default(),
            "scripted".into(),
            Sampling {
                temperature: 0.0,
                ..Default::default()
            },
        );
        game.player_message(
            installed.member.clone(),
            "I look, then someone tries to split us twice.",
        )
        .await
        .unwrap();

        let (first_result, second_result) = {
            let requests = recorded_requests.lock().unwrap();
            let find = |call_id: &str| {
                requests
                    .iter()
                    .flat_map(|request| request.messages.iter())
                    .find_map(|message| match &message.content {
                        MessageContent::ToolResult {
                            tool_call_id,
                            content,
                        } if tool_call_id == call_id => Some(content.clone()),
                        _ => None,
                    })
            };
            (
                find("split-1").expect("the GM's own next turn must see split-1's tool result"),
                find("split-2").expect("the GM's own next turn must see split-2's tool result"),
            )
        };
        assert!(
            first_result.contains("Recorded"),
            "the first proposal against the still-active source must succeed: {first_result}"
        );
        assert!(
            second_result.contains("Tool arguments were rejected"),
            "the second proposal against the now-retired source must be rejected, not applied: {second_result}"
        );
        let adventurer_interaction_group = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let mara_interaction_group = store.character_interaction_group_id(mara_id).await.unwrap();
        let toma_interaction_group = store.character_interaction_group_id(toma_id).await.unwrap();
        assert_eq!(
            adventurer_interaction_group, mara_interaction_group,
            "only the first split's partitioning must stand"
        );
        assert_ne!(adventurer_interaction_group, toma_interaction_group);
    }

    #[tokio::test]
    async fn an_unusable_prompt_file_fails_the_opening_turn_visibly_instead_of_leaving_it_open() {
        let scratch = crate::store::ScratchDir::new("prompts-opening");
        let path = scratch.path().join("prompts.toml");
        let original = std::fs::read_to_string("prompts.toml").unwrap();
        // Describe a roll tool that does not exist so the creation tools cannot be built.
        std::fs::write(
            &path,
            original.replace(
                "[player.tools.roll_hit_protection]",
                "[player.tools.roll_hit_protection_x]",
            ),
        )
        .unwrap();
        let _file = crate::prompts::use_file_in_this_test(path);
        let (backend, _) = ScriptedBackend::recording([]);
        let (game, store, _db, member) = blank_opening_game(backend).await;

        game.enter(member.clone())
            .await
            .expect_err("the creation tools cannot be built from this prompt file");

        let unfinished: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM chat_turn WHERE finished_at IS NULL")
                .fetch_one(&store.pool())
                .await
                .unwrap();
        assert_eq!(unfinished, 0, "the opening sequence must be finished");
        let error: Option<String> = sqlx::query_scalar(
            "SELECT error FROM chat_turn WHERE trigger = 'player entered world'",
        )
        .fetch_one(&store.pool())
        .await
        .unwrap();
        assert!(error.is_some_and(|error| error.contains("roll_hit_protection")));
    }

    #[tokio::test]
    async fn opening_turn_speaks_with_the_complete_creation_interface() {
        let (backend, recorded_requests) = ScriptedBackend::recording([response(Content::Text(
            "Welcome. Let us make your Adventurer.".into(),
        ))]);
        let (game, store, _db, member) = blank_opening_game(backend).await;

        let response = game.enter(member.clone()).await.unwrap().unwrap();
        assert!(
            matches!(response.content, Content::Text(text) if text == "Welcome. Let us make your Adventurer.")
        );
        let chat = store.player_chat(&member).await.unwrap();
        assert_eq!(chat.len(), 1, "reload must show only the spoken welcome");
        assert_eq!(chat[0].text, "Welcome. Let us make your Adventurer.");
        assert_eq!(
            store
                .player_chat_after(&member, Some(chat[0].id))
                .await
                .unwrap(),
            vec![]
        );
        store
            .set_developer_mode(member.user_id, member.world_id, true)
            .await
            .unwrap();
        let history = store
            .chat_entries(
                member.user_id,
                member.world_id,
                store.agent_chat(member.agent_id).await.unwrap().chat_id(),
                100,
            )
            .await
            .unwrap();
        assert!(
            history.iter().any(|entry| matches!(entry,
                crate::store::RawHistoryEntry::Message {
                    role: Role::User,
                    origin: crate::store::MessageOrigin::Instruction,
                    content: MessageContent::Text(text),
                    ..
                } if text == "The player has entered the world and has not chosen to roll yet. Speak directly to them."
            )),
            "the opening event must appear as an instruction in agent history: {history:?}"
        );
        {
            let requests = recorded_requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(matches!(
                requests[0].messages.as_slice(),
                [
                    Message {
                        role: Role::System,
                        ..
                    },
                    Message {
                        role: Role::User,
                        origin: crate::store::MessageOrigin::Instruction,
                        content: MessageContent::Text(text),
                        ..
                    },
                ] if text == "The player has entered the world and has not chosen to roll yet. Speak directly to them."
            ));
            assert_eq!(
                requests[0]
                    .tools
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<Vec<_>>(),
                ["roll_hit_protection", "roll_attributes", "ready_to_begin"],
                "the agent must see its real creation interface while deciding whether to roll"
            );
            assert!(requests[0].tools.iter().all(|tool| {
                tool.schema.get("type").and_then(serde_json::Value::as_str) == Some("object")
                    && tool.schema.get("properties") == Some(&serde_json::json!({}))
            }));
        }
        assert!(
            game.enter(member).await.unwrap().is_none(),
            "reconnecting after the opening turn must not start a second character-creation conversation"
        );
        assert_eq!(recorded_requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn connecting_then_disconnecting_records_the_zero_one_transition() {
        let (backend, _recorded_requests) = ScriptedBackend::recording([]);
        let (game, store, _db, member) = blank_opening_game(backend).await;

        let connection_id = game.connect(&member).await.unwrap();
        let (last_connected_at, absent_since, generation): (String, Option<String>, i64) =
            sqlx::query_as(
                "SELECT last_connected_at, absent_since, generation FROM character_presence \
                 WHERE character_id = ?",
            )
            .bind(member.character_id)
            .fetch_one(&store.pool())
            .await
            .unwrap();
        assert!(!last_connected_at.is_empty());
        assert_eq!(absent_since, None, "a connected character is not absent");
        assert_eq!(generation, 1, "the first connection is generation 1");

        // A second tab for the same character is already present: it must
        // not bump the generation or otherwise re-announce arrival.
        let second_connection_id = game.connect(&member).await.unwrap();
        let generation_after_second: i64 =
            sqlx::query_scalar("SELECT generation FROM character_presence WHERE character_id = ?")
                .bind(member.character_id)
                .fetch_one(&store.pool())
                .await
                .unwrap();
        assert_eq!(
            generation_after_second, 1,
            "a second connection for an already-present character is not a new transition"
        );

        game.disconnect(&member, connection_id).await.unwrap();
        let generation_after_one_close: i64 =
            sqlx::query_scalar("SELECT generation FROM character_presence WHERE character_id = ?")
                .bind(member.character_id)
                .fetch_one(&store.pool())
                .await
                .unwrap();
        assert_eq!(
            generation_after_one_close, 1,
            "closing one of two tabs is not yet a departure"
        );

        game.disconnect(&member, second_connection_id)
            .await
            .unwrap();
        let (absent_since, generation): (Option<String>, i64) = sqlx::query_as(
            "SELECT absent_since, generation FROM character_presence WHERE character_id = ?",
        )
        .bind(member.character_id)
        .fetch_one(&store.pool())
        .await
        .unwrap();
        assert!(
            absent_since.is_some(),
            "closing the last tab marks the character absent"
        );
        assert_eq!(generation, 2, "the departure is a second transition");

        // A disconnect for an id already released is a no-op, not an error.
        game.disconnect(&member, second_connection_id)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn presence_never_narrates_an_unready_adventurers_arrival() {
        let (backend, requests) = ScriptedBackend::recording([]);
        let (game, _store, _db, member) = blank_opening_game(backend).await;
        game.connect(&member).await.unwrap();
        let_presence_handlers_run(&game, &member).await;

        assert!(
            requests.lock().unwrap().is_empty(),
            "character creation must finish through ready_to_begin before any presence narration can call the GM"
        );
    }

    #[tokio::test]
    async fn failed_presence_write_does_not_register_a_connection() {
        let (backend, _) = ScriptedBackend::recording([]);
        let (game, _store, _db, mut member) = blank_opening_game(backend).await;
        member.character_id = i64::MAX;
        for _ in 0..2 {
            assert!(
                game.connect(&member).await.is_err(),
                "a failed durable transition must not make a later connection appear registered"
            );
        }
    }

    #[tokio::test]
    async fn worlds_are_loaded_at_construction_and_released_with_the_game() {
        let (backend, _) = ScriptedBackend::recording([]);
        let (game, _store, _db, member) = blank_opening_game(backend).await;
        let (settled, processed) = oneshot::channel();
        game.world(member.world_id)
            .unwrap()
            .sender
            .send(WorldEvent::FinalResponse(settled))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), processed)
            .await
            .expect("a world must process its queue after construction")
            .unwrap();
        let world = Arc::downgrade(&game.world(member.world_id).unwrap());
        assert_eq!(game.worlds.read().unwrap().len(), 1);
        let closed = game.world(member.world_id).unwrap().sender.clone();
        drop(game);
        closed.closed().await;
        assert!(
            world.upgrade().is_none(),
            "idle world tasks must not retain their owner"
        );
    }

    #[tokio::test]
    async fn presence_survives_a_full_action_queue_during_inference() {
        let (backend, started, release, requests) = DelayedBackend::new();
        let (game, store, _db, first, second) = two_player_bread_thief_game(backend).await;
        let pending_game = Arc::clone(&game);
        let member = first.clone();
        let turn = tokio::spawn(async move {
            pending_game
                .player_message(member, "Describe the scene.")
                .await
        });
        started.notified().await;

        let world = game.world(first.world_id).unwrap();
        let mut completions = Vec::new();
        while world.sender.capacity() > 0 {
            let (reply, receive) = oneshot::channel();
            world
                .sender
                .try_send(WorldEvent::FinalResponse(reply))
                .unwrap();
            completions.push(receive);
        }
        // More transitions than the action queue can hold, while its consumer
        // is held inside a real game inference. Transport changes must finish.
        for _ in 0..70 {
            let connection = game.connect(&first).await.unwrap();
            game.disconnect(&first, connection).await.unwrap();
        }
        let _first_connection = game.connect(&first).await.unwrap();
        let _second_connection = game.connect(&second).await.unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        release.notify_one();
        turn.await.unwrap().unwrap();
        started.notified().await;
        release.notify_one();
        for completed in completions {
            completed.await.unwrap();
        }
        let_presence_handlers_run(&game, &first).await;
        let interaction_group_id = store
            .character_interaction_group_id(first.character_id)
            .await
            .unwrap();
        let announced = store
            .presence_narration(interaction_group_id)
            .await
            .unwrap();
        assert_eq!(
            announced.last_announced_character_ids,
            [first.character_id, second.character_id]
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "the blocked turn and one consolidated arrival narration"
        );
    }

    #[tokio::test]
    async fn shutdown_finishes_active_and_queued_turns_and_refuses_later_input() {
        let (backend, started, release, requests) = DelayedBackend::new();
        let (game, store, _db, first, second) = two_player_bread_thief_game(backend).await;
        let active_game = Arc::clone(&game);
        let active_member = first.clone();
        let active = tokio::spawn(async move {
            active_game
                .player_message(active_member, "Describe the scene.")
                .await
        });
        started.notified().await;
        let queued_game = Arc::clone(&game);
        let queued_member = second.clone();
        let queued = tokio::spawn(async move {
            queued_game
                .player_message(queued_member, "Look around.")
                .await
        });
        let world = game.world(first.world_id).unwrap();
        while world.sender.capacity() == world.sender.max_capacity() {
            tokio::task::yield_now().await;
        }

        let stopping_game = Arc::clone(&game);
        let shutdown = tokio::spawn(async move { stopping_game.shutdown().await });
        let mut stopping = game.stopping.subscribe();
        world::stopped(&mut stopping).await;
        let refused = game
            .player_message(first.clone(), "Too late.")
            .await
            .expect_err("input after shutdown began must be refused");
        assert!(
            format!("{refused:#}").contains("server is stopping"),
            "the refusal must say why: {refused:#}"
        );
        assert!(
            !shutdown.is_finished(),
            "shutdown must wait for the accepted turns"
        );

        release.notify_one();
        started.notified().await;
        release.notify_one();
        active.await.unwrap().unwrap();
        queued.await.unwrap().unwrap();
        shutdown.await.unwrap().unwrap();
        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "each accepted turn ran once"
        );
        let chat = store.player_chat(&first).await.unwrap();
        assert!(
            !chat.iter().any(|entry| entry.text == "Too late."),
            "a refused message must not enter the chat"
        );
    }

    #[tokio::test]
    async fn a_failed_world_does_not_abort_other_worlds_draining_during_shutdown() {
        let (backend, started, release, _requests) = DelayedBackend::new();
        let (game, store, _db, failing, _) = two_player_bread_thief_game(backend).await;
        let owner = store
            .find_or_create_user("other@example.test", "Other")
            .await
            .unwrap();
        let scenario = Scenario::hut();
        let other = store.install_scenario(&owner, &scenario).await.unwrap();
        game.start_world(World::install(&game.worlds, other.world_id));

        let draining_game = Arc::clone(&game);
        let draining_member = other.member.clone();
        let draining = tokio::spawn(async move {
            draining_game
                .player_message(draining_member, "Hello.")
                .await
        });
        started.notified().await;
        game.world(failing.world_id)
            .unwrap()
            .sender
            .send(WorldEvent::Panic)
            .await
            .unwrap();

        let stopping_game = Arc::clone(&game);
        let shutdown = tokio::spawn(async move { stopping_game.shutdown().await });
        let mut stopping = game.stopping.subscribe();
        world::stopped(&mut stopping).await;
        release.notify_one();
        draining
            .await
            .unwrap()
            .expect("the healthy world must finish its accepted turn");
        let error = shutdown
            .await
            .unwrap()
            .expect_err("a worker failure must be reported");
        assert!(
            format!("{error:#}").contains("world worker failed"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn a_failed_turn_shows_its_system_error_to_that_player_only() {
        let (backend, _) = ScriptedBackend::recording([]);
        let (game, store, _db, first, second) = two_player_bread_thief_game(backend).await;

        game.player_message(first.clone(), "Describe the scene.")
            .await
            .expect_err("the backend has no response, so the turn fails");

        let chat = store.player_chat(&first).await.unwrap();
        let positions: Vec<_> = chat
            .iter()
            .map(|entry| (entry.role.clone(), entry.text.as_str()))
            .collect();
        let [
            ..,
            (Role::User, "Describe the scene."),
            (Role::System, error),
        ] = positions.as_slice()
        else {
            panic!("the error must follow the message that started the turn: {positions:?}");
        };
        assert!(error.contains("unexpected inference"), "{error}");
        let error_entry = chat.last().unwrap();
        assert!(
            store
                .player_chat_after(&first, Some(error_entry.id))
                .await
                .unwrap()
                .is_empty(),
            "a reader past the trigger message does not see the error again"
        );
        assert!(
            !store
                .player_chat(&second)
                .await
                .unwrap()
                .iter()
                .any(|entry| entry.role == Role::System),
            "another player in the group must not see this player's failed turn"
        );
    }

    /// The GM's approval result reports what happened to the approved action,
    /// including a failure to apply it; the acting player's own call receives
    /// that failure in place of its usual result, and the turn carries on.
    #[tokio::test]
    async fn an_approved_take_that_cannot_happen_is_reported_to_the_gm_and_the_player() {
        let (backend, requests) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "take-1".into(),
                name: "take".into(),
                arguments: r#"{"item":"moon cheese"}"#.into(),
            }])),
            response(Content::ToolCalls(vec![ToolCall {
                id: "approve-1".into(),
                name: "approve_action".into(),
                arguments: r#"{"action_id":1,"seconds":10}"#.into(),
            }])),
            narrate("The shelf is bare."),
        ]);
        let (game, store, _db, member) = blank_opening_game(backend).await;
        let _connection = game.connect(&member).await.unwrap();
        let creation = store
            .begin_chat_turn(member.world_id, "creation test")
            .await
            .unwrap();
        store
            .roll_hit_protection(&member, creation.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&member, creation.id, None)
            .await
            .unwrap();
        store
            .ready_to_begin(&member, creation.id, None)
            .await
            .unwrap();

        game.player_message(member.clone(), "I take the moon cheese.")
            .await
            .expect("an action that cannot happen is not a system failure");

        let tool_results = |request: &crate::llm::Request| -> Vec<String> {
            request
                .messages
                .iter()
                .filter_map(|message| match &message.content {
                    MessageContent::ToolResult { content, .. } => Some(content.clone()),
                    _ => None,
                })
                .collect()
        };
        let gm_report = tool_results(&requests.lock().unwrap()[2]);
        // The player's agent is not run again, but its history holds the result.
        let chat = store.agent_chat(member.agent_id).await.unwrap();
        let prompt_parts = store.live_prompt_parts(chat).await.unwrap();
        let player_result = tool_results(
            &store
                .request_for_prompt_parts(chat.agent_id(), &prompt_parts, Sampling::default())
                .await
                .unwrap(),
        );
        assert!(
            matches!(gm_report.as_slice(), [report]
                if report.contains("approved, but it could not be applied")
                    && report.contains("moon cheese")),
            "the GM must be told what happened to the action it approved: {gm_report:?}"
        );
        assert!(
            matches!(player_result.as_slice(), [result]
                if result.contains("The action could not be applied")
                    && result.contains("moon cheese")),
            "the caller receives the failure in place of its usual result: {player_result:?}"
        );
        let chat_turn_error: Option<String> =
            sqlx::query_scalar("SELECT error FROM chat_turn ORDER BY id DESC LIMIT 1")
                .fetch_one(&store.pool())
                .await
                .unwrap();
        assert_eq!(chat_turn_error, None);
        let (held,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM item_character")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        assert_eq!(held, 0, "nothing moves for an action that cannot happen");
    }

    #[tokio::test]
    async fn shutdown_reports_every_failure_not_only_the_first() {
        let (backend, _) = ScriptedBackend::recording([]);
        let (game, store, _db, first_world_member, _) = two_player_bread_thief_game(backend).await;
        let owner = store
            .find_or_create_user("other@example.test", "Other")
            .await
            .unwrap();
        let scenario = Scenario::hut();
        let other = store.install_scenario(&owner, &scenario).await.unwrap();
        game.start_world(World::install(&game.worlds, other.world_id));
        for world_id in [first_world_member.world_id, other.world_id] {
            game.world(world_id)
                .unwrap()
                .sender
                .send(WorldEvent::Panic)
                .await
                .unwrap();
        }

        let error = game.shutdown().await.expect_err("both workers failed");

        let report = format!("{error:#}");
        assert_eq!(
            report.matches("world worker failed").count(),
            2,
            "every failure must be reported: {report}"
        );
    }

    /// Every connected tab of the character must be told when a turn fails:
    /// a tab whose cursor already passed the turn's trigger message learns of
    /// the error only from this signal.
    #[tokio::test]
    async fn a_failed_player_turn_notifies_every_subscriber() {
        let (backend, _) = ScriptedBackend::recording([]);
        let (game, _store, _db, first, _) = two_player_bread_thief_game(backend).await;
        let mut other_tab = game.subscribe(&first).await.unwrap();

        game.player_message(first.clone(), "Describe the scene.")
            .await
            .expect_err("the backend has no response, so the turn fails");

        let mut changes = Vec::new();
        while let Ok(change) = other_tab.try_recv() {
            changes.push(change);
        }
        assert!(
            changes
                .iter()
                .any(|change| matches!(change, ChatChange::Failed { .. })),
            "the failure must be announced, not only new entries: {changes:?}"
        );
    }

    fn tool_call(name: &str, arguments: serde_json::Value) -> Response {
        response(Content::ToolCalls(vec![ToolCall {
            id: format!("{name}-call"),
            name: name.into(),
            arguments: arguments.to_string(),
        }]))
    }

    /// The GM ending its turn by narrating `text` to the whole interaction group.
    fn narrate(text: &str) -> Response {
        tool_call("narrate_group", serde_json::json!({ "text": text }))
    }

    /// The text of each speech entry in a player's chat.
    async fn heard(store: &Store, member: &PlayerAgent) -> Vec<String> {
        store
            .player_chat(member)
            .await
            .unwrap()
            .into_iter()
            .filter(|entry| entry.role == Role::Speech)
            .map(|entry| entry.text)
            .collect()
    }

    /// The speech messages in an NPC's own history, as its model would see them.
    async fn heard_by_npc(store: &Store, name: &str) -> Vec<String> {
        npc_history_texts(store, name, Role::Speech).await
    }

    /// The GM narration messages in an NPC's own history.
    async fn narrated_to_npc(store: &Store, name: &str) -> Vec<String> {
        npc_history_texts(store, name, Role::Narration).await
    }

    async fn npc_history_texts(store: &Store, name: &str, role: Role) -> Vec<String> {
        let agent_id: i64 = sqlx::query_scalar(
            "SELECT npc_agent.agent_id FROM npc_agent \
             JOIN character ON character.id = npc_agent.character_id WHERE character.name = ?",
        )
        .bind(name)
        .fetch_one(&store.pool())
        .await
        .unwrap();
        let chat = store.agent_chat(agent_id).await.unwrap();
        let messages: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM history_entry WHERE chat_id = ? AND kind = 'message'",
        )
        .bind(chat.chat_id())
        .fetch_one(&store.pool())
        .await
        .unwrap();
        if messages == 0 {
            // A model request needs something to answer, so there is none to read.
            return Vec::new();
        }
        let prompt_parts = store.live_prompt_parts(chat).await.unwrap();
        store
            .request_for_prompt_parts(agent_id, &prompt_parts, Sampling::default())
            .await
            .unwrap()
            .messages
            .into_iter()
            .filter(|message| message.role == role)
            .filter_map(|message| match message.content {
                MessageContent::Text(text) => Some(text),
                MessageContent::Speech(speech) => Some(speech.display()),
                _ => None,
            })
            .collect()
    }

    /// The tool results a recorded request showed its model.
    fn tool_results(request: &crate::llm::Request) -> Vec<String> {
        request
            .messages
            .iter()
            .filter_map(|message| match &message.content {
                MessageContent::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    }

    use crate::store::NPCS_PARKED;

    struct SpeechScene {
        game: Arc<Game<ScriptedBackend>>,
        store: Store,
        _db: crate::store::TestDatabase,
        first: PlayerAgent,
        second: PlayerAgent,
        /// The character names of `first` and `second`.
        names: [String; 2],
        responses: Arc<Mutex<VecDeque<Response>>>,
        requests: Arc<Mutex<Vec<crate::llm::Request>>>,
        hang_when_empty: Arc<AtomicBool>,
        gate: Arc<Mutex<Option<Gate>>>,
    }

    /// Two ready players and the NPCs Mara and Toma in one interaction group, with an empty script.
    async fn speech_scene() -> SpeechScene {
        speech_scene_with_limits(Limits::default()).await
    }

    async fn speech_scene_with_limits(limits: Limits) -> SpeechScene {
        speech_scene_with_rules(limits, GameSettings::default()).await
    }

    /// A speech scene in which the GM gives the acting character a different
    /// account from the others.
    async fn separate_narration_scene() -> SpeechScene {
        speech_scene_with_rules(
            Limits::default(),
            GameSettings {
                characters_share_narration: false,
                ..GameSettings::default()
            },
        )
        .await
    }

    async fn speech_scene_with_rules(limits: Limits, rules: GameSettings) -> SpeechScene {
        let (backend, requests) = ScriptedBackend::recording([]);
        let responses = Arc::clone(&backend.responses);
        let hang_when_empty = Arc::clone(&backend.hang_when_empty);
        let gate = Arc::clone(&backend.gate);
        let (game, store, db, first, second) =
            two_player_bread_thief_game_with_rules(backend, limits, rules).await;
        let names = [
            store.player_scene(&first).await.unwrap().character_name,
            store.player_scene(&second).await.unwrap().character_name,
        ];
        SpeechScene {
            game,
            store,
            _db: db,
            first,
            second,
            names,
            responses,
            requests,
            hang_when_empty,
            gate,
        }
    }

    impl SpeechScene {
        /// `first` speaks as `speech`, the GM approves with `approval`,
        /// and narrates.
        async fn speak(&self, speech: Response, approval: serde_json::Value) {
            // Hearing options belong to the speech approval.
            let (approve, approval) = if approval.as_object().is_some_and(|keys| keys.len() > 1) {
                ("approve_speech", approval)
            } else {
                (
                    "approve_action",
                    serde_json::json!({"action_id": approval["action_id"], "seconds": 10}),
                )
            };
            self.responses.lock().unwrap().extend([
                speech,
                tool_call(approve, approval),
                narrate("The room goes quiet."),
            ]);
            self.game
                .player_message(self.first.clone(), "Say something.")
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn spoken_words_reach_every_hearer_attributed_and_the_speaker_once() {
        let scene = speech_scene().await;
        scene
            .speak(
                tool_call(
                    "speak",
                    serde_json::json!({"words": "I know who took the bread.", "to": ["Toma"]}),
                ),
                serde_json::json!({"action_id": 1}),
            )
            .await;
        let expected = "I know who took the bread.".to_string();

        // Another player who has no browser open still hears it, exactly once.
        assert_eq!(
            heard(&scene.store, &scene.second).await,
            std::slice::from_ref(&expected)
        );
        // The speaker sees their own words once, not an echo beside another copy.
        assert_eq!(
            heard(&scene.store, &scene.first).await,
            std::slice::from_ref(&expected)
        );
        // An NPC in the interaction group has it in its own history, with the same words.
        assert_eq!(heard_by_npc(&scene.store, "Toma").await, [expected]);
        // The GM learns of it through its approval result.
        let gm_report = tool_results(&scene.requests.lock().unwrap()[2]);
        assert!(
            matches!(gm_report.as_slice(), [report]
                if report.contains("Delivered as spoken to")
                    && report.contains("Toma")),
            "{gm_report:?}"
        );
        // The speaker's and the GM's histories stay valid: every tool call is
        // answered directly after it.
        for chat in [
            scene.store.agent_chat(scene.first.agent_id).await.unwrap(),
            scene
                .store
                .interaction_group_chat(
                    scene
                        .store
                        .character_interaction_group_id(scene.first.character_id)
                        .await
                        .unwrap(),
                )
                .await
                .unwrap(),
        ] {
            let prompt_parts = scene.store.live_prompt_parts(chat).await.unwrap();
            let messages = scene
                .store
                .request_for_prompt_parts(chat.agent_id(), &prompt_parts, Sampling::default())
                .await
                .unwrap()
                .messages;
            for (index, message) in messages.iter().enumerate() {
                if matches!(message.content, MessageContent::ToolCalls(_)) {
                    assert!(
                        matches!(
                            messages[index + 1].content,
                            MessageContent::ToolResult { .. }
                        ),
                        "a tool call must be followed directly by its result: {messages:?}"
                    );
                }
            }
        }
        // One utterance is stored once and shared by every history it reaches.
        let contents: i64 = sqlx::query_scalar(
            "SELECT COUNT(DISTINCT message.content) FROM message              WHERE message.action_id IS NOT NULL AND message.role = '\"Speech\"'",
        )
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        assert_eq!(contents, 1);
        // The speaker's own history holds the words once, in the call; the
        // result says who heard them.
        let result: String = sqlx::query_scalar(
            "SELECT json_extract(recorded_content.body, '$.content.value.content') FROM message              JOIN recorded_content ON recorded_content.id = message.content              JOIN history_entry ON history_entry.id = message.id              JOIN agent_history ON agent_history.chat_id = history_entry.chat_id              WHERE agent_history.agent_id = ? AND message.role = '\"Tool\"'                AND message.action_id IS NOT NULL",
        )
        .bind(scene.first.agent_id)
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        assert!(
            result.starts_with("Your words were heard by") && result.contains("Toma"),
            "{result}"
        );
    }

    #[tokio::test]
    async fn a_public_speech_ignores_to_and_records_no_addressee() {
        let scene = speech_scene().await;
        scene
            .speak(
                tool_call(
                    "speak",
                    serde_json::json!({"words": "Listen.", "to": ["Toma", "Nobody"]}),
                ),
                serde_json::json!({"action_id": 1}),
            )
            .await;
        let addressed: Option<String> = sqlx::query_scalar("SELECT addressed_name FROM speech")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        assert_eq!(addressed, None);
        assert_eq!(
            heard(&scene.store, &scene.second).await,
            vec!["Listen.".to_string()],
            "the other player still hears it"
        );
    }

    /// A character's Move and Action ready times, in seconds.
    async fn ready_times(store: &Store, character_id: i64) -> (i64, i64) {
        sqlx::query_as("SELECT move_ready, action_ready FROM character WHERE id = ?")
            .bind(character_id)
            .fetch_one(&store.pool())
            .await
            .unwrap()
    }

    /// Mara's id, with Mara at time zero and both players at `players_at`: she is the earliest
    /// character, so she takes turns of her own until she reaches the players.
    async fn mara_is_earliest(scene: &SpeechScene, players_at: i64) -> i64 {
        let mara: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Mara'")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        set_ready_times(&scene.store, mara, 0).await;
        set_ready_times(&scene.store, scene.first.character_id, players_at).await;
        set_ready_times(&scene.store, scene.second.character_id, players_at).await;
        mara
    }

    /// Wake the world's worker and wait until the character's ready times are `expected`.
    async fn wait_for_ready_times(scene: &SpeechScene, character_id: i64, expected: (i64, i64)) {
        let_presence_handlers_run(&scene.game, &scene.first).await;
        for _ in 0..400 {
            if ready_times(&scene.store, character_id).await == expected {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!(
            "ready times of character {character_id} are {:?}, not {expected:?}",
            ready_times(&scene.store, character_id).await
        );
    }

    #[tokio::test]
    async fn an_idle_npc_is_asked_what_to_do_in_time_order_until_it_reaches_the_players() {
        let scene = speech_scene().await;
        let mara = mara_is_earliest(&scene, 20).await;
        scene.responses.lock().unwrap().extend([
            tool_call("end_turn", serde_json::json!({})),
            tool_call("end_turn", serde_json::json!({})),
        ]);

        wait_for_ready_times(&scene, mara, (20, 20)).await;
        wait_for_npc_work(&scene).await;

        // At twenty seconds the players come before her: she takes no third turn, and Toma,
        // parked, took none.
        let requests = scene.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            let tools: Vec<&str> = request
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect();
            assert!(
                tools.contains(&"end_turn") && tools.contains(&"do_nothing"),
                "an NPC sees the same tools when asked what to do: {tools:?}"
            );
            let last = format!("{:?}", request.messages.last().unwrap());
            assert!(
                last.contains(&prompts::current().unwrap().npc.what_to_do),
                "{last}"
            );
        }
    }

    #[tokio::test]
    async fn an_npc_that_does_nothing_when_asked_what_to_do_is_told_so_and_asked_again() {
        let scene = speech_scene().await;
        let mara = mara_is_earliest(&scene, 10).await;
        scene.responses.lock().unwrap().extend([
            tool_call("do_nothing", serde_json::json!({})),
            tool_call("end_turn", serde_json::json!({})),
        ]);

        wait_for_ready_times(&scene, mara, (10, 10)).await;
        wait_for_npc_work(&scene).await;

        {
            let requests = scene.requests.lock().unwrap();
            assert_eq!(requests.len(), 2, "asked again after the refusal");
            let second = format!("{:?}", requests[1].messages);
            assert!(
                second.contains(&prompts::current().unwrap().npc.cannot_do_nothing),
                "the second request holds the refusal: {second}"
            );
        }
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn an_npc_that_keeps_doing_nothing_when_asked_what_to_do_fails_that_turn_and_time_moves_on()
     {
        let scene = speech_scene().await;
        let mara = mara_is_earliest(&scene, 10).await;
        scene.responses.lock().unwrap().extend(std::iter::repeat_n(
            tool_call("do_nothing", serde_json::json!({})),
            3,
        ));

        wait_for_ready_times(&scene, mara, (10, 10)).await;
        wait_for_npc_work(&scene).await;

        let failed = failed_chat_turns(&scene).await;
        assert!(
            failed
                .iter()
                .any(|error| error.contains("do_nothing 3 times when asked what to do")),
            "{failed:?}"
        );
    }

    #[tokio::test]
    async fn ending_the_turn_waits_ten_seconds_without_moving_a_later_ready_time_back() {
        let scene = speech_scene().await;
        let character = scene
            .store
            .player_actor(&scene.first)
            .await
            .unwrap()
            .character_id();
        assert_eq!(ready_times(&scene.store, character).await, (0, 0));

        scene
            .responses
            .lock()
            .unwrap()
            .push_back(tool_call("end_turn", serde_json::json!({})));
        scene
            .game
            .player_message(scene.first.clone(), "I wait.")
            .await
            .unwrap();
        assert_eq!(
            ready_times(&scene.store, character).await,
            (10, 10),
            "an unused turn is a ten second wait"
        );
        assert_eq!(
            scene.requests.lock().unwrap().len(),
            1,
            "ending the turn needs no GM and no closing inference"
        );

        // The action resource is ready later than ten seconds after the character's own time.
        sqlx::query("UPDATE character SET action_ready = 100 WHERE id = ?")
            .bind(character)
            .execute(&scene.store.pool())
            .await
            .unwrap();
        scene
            .responses
            .lock()
            .unwrap()
            .push_back(tool_call("end_turn", serde_json::json!({})));
        scene
            .game
            .player_message(scene.first.clone(), "Still waiting.")
            .await
            .unwrap();
        assert_eq!(
            ready_times(&scene.store, character).await,
            (20, 100),
            "the character's time is its earliest ready time, and a later ready time is kept"
        );
    }

    #[tokio::test]
    async fn an_npc_that_ends_its_turn_waits_ten_seconds_and_one_that_does_nothing_does_not() {
        let scene = speech_scene().await;
        set_npc_ready_times(&scene.store, 0).await;
        // Mara ends her turn; Toma hears the same words and does nothing.
        talk(
            &scene,
            [tool_call("end_turn", serde_json::json!({})), do_nothing()],
        )
        .await;
        let times: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT name, move_ready, action_ready FROM character WHERE role = 'npc' ORDER BY name",
        )
        .fetch_all(&scene.store.pool())
        .await
        .unwrap();
        let waiting: Vec<&str> = times
            .iter()
            .filter(|(_, move_ready, action_ready)| (*move_ready, *action_ready) == (10, 10))
            .map(|(name, _, _)| name.as_str())
            .collect();
        assert_eq!(
            waiting.len(),
            1,
            "exactly one NPC ended its turn: {times:?}"
        );
        assert!(
            times
                .iter()
                .filter(|(name, _, _)| name != waiting[0])
                .all(|(_, move_ready, action_ready)| (*move_ready, *action_ready) == (0, 0)),
            "an NPC that did nothing keeps its ready times: {times:?}"
        );
        assert!(
            failed_chat_turns(&scene).await.is_empty(),
            "ending the turn is a complete decision, not a failure"
        );
    }

    /// Start an activity for `character_id` directly, as no tool does yet.
    async fn insert_activity(store: &Store, character_id: i64, started: i64, ends: i64) {
        sqlx::query(
            "INSERT INTO character_activity (character_id, description, started, ends) \
             VALUES (?, 'resting', ?, ?)",
        )
        .bind(character_id)
        .bind(started)
        .bind(ends)
        .execute(&store.pool())
        .await
        .unwrap();
    }

    /// An idle NPC holds time back like an idle player and takes turns of its own, so a scene
    /// that is not about those turns parks its NPCs far in the future.
    async fn set_npc_ready_times(store: &Store, seconds: i64) {
        sqlx::query("UPDATE character SET move_ready = ?1, action_ready = ?1 WHERE role = 'npc'")
            .bind(seconds)
            .execute(&store.pool())
            .await
            .unwrap();
    }

    async fn set_ready_times(store: &Store, character_id: i64, seconds: i64) {
        sqlx::query("UPDATE character SET move_ready = ?1, action_ready = ?1 WHERE id = ?2")
            .bind(seconds)
            .bind(character_id)
            .execute(&store.pool())
            .await
            .unwrap();
    }

    /// Wake the world's worker so it looks for its next step, then wait for any "activity ends"
    /// turn to finish and for the NPC responses it opened.
    async fn let_activities_end(scene: &SpeechScene) {
        let_presence_handlers_run(&scene.game, &scene.first).await;
        for _ in 0..400 {
            let unfinished: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM chat_turn WHERE trigger = 'activity ends' AND finished_at IS NULL",
            )
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
            let ended: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM character_activity")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
            if unfinished == 0 && ended == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        wait_for_npc_work(scene).await;
    }

    #[tokio::test]
    async fn an_activity_ends_when_no_idle_player_is_earlier_and_the_gm_narrates_it() {
        let scene = speech_scene().await;
        let (busy, other) = scene_characters(&scene).await;
        insert_activity(&scene.store, busy, 0, 60).await;
        set_ready_times(&scene.store, other, 60).await;
        // Mara and Toma then hear the narration and have nothing to add.
        scene.responses.lock().unwrap().extend([
            narrate("The rest is over."),
            do_nothing(),
            do_nothing(),
        ]);

        let_activities_end(&scene).await;

        assert_eq!(
            ready_times(&scene.store, busy).await,
            (60, 60),
            "the character acts again from the end of its activity"
        );
        assert!(
            narrated_to_npc(&scene.store, "Toma")
                .await
                .iter()
                .any(|text| text.contains("The rest is over.")),
            "the GM's narration reaches the characters in the interaction group"
        );
        let asked = format!("{:?}", scene.requests.lock().unwrap()[0].messages);
        assert!(
            asked.contains("ran from 00:00:00 until 00:01:00"),
            "the GM is told which activity ended and when: {asked}"
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn the_result_of_an_activity_can_be_applied_with_the_gms_tools() {
        let scene = speech_scene().await;
        let (busy, other) = scene_characters(&scene).await;
        insert_activity(&scene.store, busy, 0, 60).await;
        set_ready_times(&scene.store, other, 60).await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "replace_activity",
                serde_json::json!({
                    "character_id": busy,
                    "description": "exhausted",
                    "seconds": 3600,
                }),
            ),
            narrate("The rest leaves a weariness behind."),
            do_nothing(),
            do_nothing(),
        ]);

        let_presence_handlers_run(&scene.game, &scene.first).await;
        for _ in 0..400 {
            let finished: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM chat_turn WHERE trigger = 'activity ends' AND finished_at IS NOT NULL",
            )
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
            if finished == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        wait_for_npc_work(&scene).await;

        let activity: (String, i64, i64) = sqlx::query_as(
            "SELECT description, started, ends FROM character_activity WHERE character_id = ?",
        )
        .bind(busy)
        .fetch_one(&scene.store.pool())
        .await
        .expect("the result applied a new activity");
        assert_eq!(
            activity,
            ("exhausted".to_string(), 60, 3660),
            "the new activity begins where the ended one finished"
        );
        assert!(
            narrated_to_npc(&scene.store, "Toma")
                .await
                .iter()
                .any(|text| text.contains("a weariness behind")),
            "the GM then narrates the result"
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    /// The ids of the scene's two player characters.
    async fn scene_characters(scene: &SpeechScene) -> (i64, i64) {
        let first = scene.store.player_actor(&scene.first).await.unwrap();
        let second = scene.store.player_actor(&scene.second).await.unwrap();
        (first.character_id(), second.character_id())
    }

    async fn effects_of(store: &Store, character_id: i64) -> Vec<(i64, String, Option<i64>)> {
        sqlx::query_as(
            "SELECT id, description, ends FROM character_effect WHERE character_id = ? ORDER BY id",
        )
        .bind(character_id)
        .fetch_all(&store.pool())
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn an_effect_the_gm_adds_ends_in_the_characters_time_and_the_gm_resolves_it() {
        let scene = speech_scene().await;
        let (hurt, other) = scene_characters(&scene).await;
        // The end of an activity gives the character an effect from its own time, 60.
        insert_activity(&scene.store, hurt, 0, 60).await;
        set_ready_times(&scene.store, other, 100_000).await;
        set_npc_ready_times(&scene.store, 100_000).await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "add_effect",
                serde_json::json!({
                    "character_id": hurt,
                    "description": "a swollen ankle",
                    "seconds": 300,
                }),
            ),
            narrate("The climb leaves an ankle swollen."),
            do_nothing(),
            do_nothing(),
        ]);
        let_turns_finish(&scene, "activity ends", 1).await;
        assert_eq!(
            effects_of(&scene.store, hurt).await,
            [(1, "a swollen ankle".to_string(), Some(360))]
        );
        // The player is idle at 60, earlier than the effect's end, so the effect waits.
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM chat_turn WHERE trigger = 'effect ends'"
            )
            .fetch_one(&scene.store.pool())
            .await
            .unwrap(),
            0
        );

        // Once the player's own time has passed the end, the GM is asked about the effect.
        set_ready_times(&scene.store, hurt, 1000).await;
        scene.responses.lock().unwrap().extend([
            narrate("The ankle has mended."),
            do_nothing(),
            do_nothing(),
        ]);
        let_turns_finish(&scene, "effect ends", 1).await;

        assert!(effects_of(&scene.store, hurt).await.is_empty());
        let asked = scene
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| format!("{:?}", request.messages.last()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            asked.contains("effect (a swollen ankle) began at 00:01:00 and ended at 00:06:00"),
            "the GM is told which effect ended and when: {asked}"
        );
        assert!(
            narrated_to_npc(&scene.store, "Toma")
                .await
                .iter()
                .any(|text| text.contains("The ankle has mended.")),
            "the GM narrates the result to the group"
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    /// Every save rolled for a character: attribute, modifier, target, roll and whether it passed.
    async fn saves_of(store: &Store, character_id: i64) -> Vec<(String, i64, i64, i64, bool)> {
        sqlx::query_as(
            "SELECT attribute, modifier, target, roll, passed FROM save_roll \
             WHERE character_id = ? ORDER BY id",
        )
        .bind(character_id)
        .fetch_all(&store.pool())
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn the_gm_rolls_a_save_for_a_character_and_is_told_only_whether_it_passed() {
        let scene = speech_scene().await;
        let (climber, other) = scene_characters(&scene).await;
        insert_activity(&scene.store, climber, 0, 60).await;
        set_ready_times(&scene.store, other, 100_000).await;
        set_npc_ready_times(&scene.store, 100_000).await;
        // A character the scenario gave no attributes has nothing to save with.
        sqlx::query("UPDATE character SET sheet = '{}' WHERE id = ?")
            .bind(other)
            .execute(&scene.store.pool())
            .await
            .unwrap();
        let save = |character_id: i64, modifier: i64| {
            tool_call(
                "save",
                serde_json::json!({
                    "character_id": character_id,
                    "attribute": "dex",
                    "modifier": modifier,
                    "reason": "climbing the wall",
                }),
            )
        };
        scene.responses.lock().unwrap().extend([
            save(climber, -2),
            save(climber, 11),
            save(999_999, 0),
            save(other, 0),
            narrate("The wall holds or it does not."),
            do_nothing(),
            do_nothing(),
        ]);
        let_turns_finish(&scene, "activity ends", 1).await;

        // Only the valid call rolled, against the sheet's DEX less the modifier.
        let sheet: String = sqlx::query_scalar("SELECT sheet FROM character WHERE id = ?")
            .bind(climber)
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        let dexterity = crate::store::CharacterSheet::parse(&sheet)
            .unwrap()
            .dexterity
            .unwrap()
            .current;
        let saves = saves_of(&scene.store, climber).await;
        assert_eq!(saves.len(), 1, "{saves:?}");
        let (attribute, modifier, target, roll, passed) = saves[0].clone();
        assert_eq!(
            (attribute.as_str(), modifier, target),
            ("dex", -2, dexterity - 2)
        );
        assert!((1..=20).contains(&roll));
        assert_eq!(passed, roll == 1 || (roll != 20 && roll <= target));
        assert!(saves_of(&scene.store, other).await.is_empty());

        // The GM was told the outcome in words, and the rejections said why.
        let seen = scene
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| format!("{:?}", request.messages))
            .collect::<Vec<_>>()
            .join("\n");
        let outcome = if passed { "passed" } else { "failed" };
        assert!(
            seen.contains(&format!("{outcome} the DEX save (climbing the wall)")),
            "{seen}"
        );
        assert!(
            !seen.contains(&format!("roll {roll}")),
            "the number is hidden"
        );
        assert!(
            seen.contains("a save's modifier is from -10 to 10"),
            "{seen}"
        );
        assert!(seen.contains("character 999999 is not in this group"));
        assert!(seen.contains(" has no DEX"), "{seen}");
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn an_effect_whose_resolution_fails_is_kept_and_not_asked_about_again() {
        let scene = speech_scene().await;
        let (hurt, other) = scene_characters(&scene).await;
        insert_activity(&scene.store, hurt, 0, 60).await;
        set_ready_times(&scene.store, other, 100_000).await;
        set_npc_ready_times(&scene.store, 100_000).await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "add_effect",
                serde_json::json!({
                    "character_id": hurt,
                    "description": "a swollen ankle",
                    "seconds": 300,
                }),
            ),
            narrate("The climb leaves an ankle swollen."),
            do_nothing(),
            do_nothing(),
        ]);
        let_turns_finish(&scene, "activity ends", 1).await;

        // The GM has nothing scripted to answer with, so the turn that resolves the effect fails.
        set_ready_times(&scene.store, hurt, 1000).await;
        let_turns_finish(&scene, "effect ends", 1).await;
        let_presence_handlers_run(&scene.game, &scene.first).await;
        wait_for_npc_work(&scene).await;

        assert_eq!(
            effects_of(&scene.store, hurt).await,
            [(1, "a swollen ankle".to_string(), Some(360))],
            "the effect is not lost with the failed turn"
        );
        assert_eq!(
            failed_chat_turns(&scene).await.len(),
            1,
            "the failure is visible, and the effect is not asked about a second time"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM chat_turn WHERE trigger = 'effect ends'"
            )
            .fetch_one(&scene.store.pool())
            .await
            .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn a_lasting_effect_stays_until_the_gm_removes_it_and_effects_are_independent() {
        let scene = speech_scene().await;
        let (hurt, other) = scene_characters(&scene).await;
        insert_activity(&scene.store, hurt, 0, 60).await;
        set_ready_times(&scene.store, other, 100_000).await;
        set_npc_ready_times(&scene.store, 100_000).await;
        let add = |description: &str, seconds: Option<i64>| {
            let mut arguments =
                serde_json::json!({"character_id": hurt, "description": description});
            if let Some(seconds) = seconds {
                arguments["seconds"] = seconds.into();
            }
            tool_call("add_effect", arguments)
        };
        scene.responses.lock().unwrap().extend([
            add("a scar across the cheek", None),
            add("dazed", Some(30)),
            // The second effect is the one removed; the scar remains.
            tool_call(
                "remove_effect",
                serde_json::json!({"character_id": hurt, "effect_id": 2}),
            ),
            // An effect the character does not have is refused.
            tool_call(
                "remove_effect",
                serde_json::json!({"character_id": hurt, "effect_id": 9}),
            ),
            narrate("A scar is left."),
            do_nothing(),
            do_nothing(),
        ]);
        let_turns_finish(&scene, "activity ends", 1).await;

        assert_eq!(
            effects_of(&scene.store, hurt).await,
            [(1, "a scar across the cheek".to_string(), None)]
        );
        // The player's time passes any amount; a lasting effect is never resolved by time.
        set_ready_times(&scene.store, hurt, 1_000_000).await;
        let_presence_handlers_run(&scene.game, &scene.first).await;
        wait_for_npc_work(&scene).await;
        assert_eq!(effects_of(&scene.store, hurt).await.len(), 1);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM chat_turn WHERE trigger = 'effect ends'"
            )
            .fetch_one(&scene.store.pool())
            .await
            .unwrap(),
            0
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn an_activity_waits_while_an_idle_player_is_earlier() {
        let scene = speech_scene().await;
        let busy = scene
            .store
            .player_actor(&scene.first)
            .await
            .unwrap()
            .character_id();
        insert_activity(&scene.store, busy, 0, 60).await;
        // The other player is idle at time 0, earlier than the end of the activity.

        let_presence_handlers_run(&scene.game, &scene.first).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM character_activity")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        assert_eq!(remaining, 1, "the activity is still running");
        assert_eq!(requests_made(&scene), 0, "nothing was asked of the GM");
    }

    #[tokio::test]
    async fn an_approved_wait_makes_the_character_busy_until_it_ends() {
        let scene = speech_scene().await;
        let (waiting, other) = scene_characters(&scene).await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "wait",
                serde_json::json!({"description": "rests by the fire", "seconds": 60}),
            ),
            approve_for(1, 60),
            narrate("You settle by the fire."),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Rest for a minute.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        let activity: (String, i64, i64) = sqlx::query_as(
            "SELECT description, started, ends FROM character_activity WHERE character_id = ?",
        )
        .bind(waiting)
        .fetch_one(&scene.store.pool())
        .await
        .expect("the approved wait started an activity");
        assert_eq!(activity, ("rests by the fire".to_string(), 0, 60));
        let told = format!(
            "{:?}",
            scene
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| &request.messages)
                .collect::<Vec<_>>()
        );
        assert!(
            told.contains("approved. busy until 00:01:00."),
            "the GM is told when the wait ends: {told}"
        );

        // Once the other player has caught up, the wait ends and the GM narrates it.
        set_ready_times(&scene.store, other, 60).await;
        scene.responses.lock().unwrap().extend([
            narrate("The fire burns low."),
            do_nothing(),
            do_nothing(),
        ]);
        let_activities_end(&scene).await;
        assert_eq!(ready_times(&scene.store, waiting).await, (60, 60));
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    /// The first player submits `action`, which the GM approves with `approval`. Returns what
    /// the first player's character is then busy with (its description, start and end), and
    /// everything the model was told.
    async fn approved_action_then_activity(
        scene: &SpeechScene,
        action: Response,
        approval: Response,
    ) -> (Option<(String, i64, i64)>, String) {
        scene.responses.lock().unwrap().extend([
            action,
            approval,
            narrate("It is done."),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Do it.")
            .await
            .unwrap();
        wait_for_npc_work(scene).await;
        let character = scene
            .store
            .player_actor(&scene.first)
            .await
            .unwrap()
            .character_id();
        let activity = sqlx::query_as(
            "SELECT description, started, ends FROM character_activity WHERE character_id = ?",
        )
        .bind(character)
        .fetch_optional(&scene.store.pool())
        .await
        .unwrap();
        let told = format!(
            "{:?}",
            scene
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| &request.messages)
                .collect::<Vec<_>>()
        );
        assert!(failed_chat_turns(scene).await.is_empty());
        (activity, told)
    }

    #[tokio::test]
    async fn an_attempt_the_gm_says_takes_an_hour_makes_the_character_busy_for_an_hour() {
        let scene = speech_scene().await;
        let (activity, told) = approved_action_then_activity(
            &scene,
            tool_call(
                "attempt",
                serde_json::json!({"kind": "investigate", "description": "Read the ledger."}),
            ),
            approve_for(1, 3600),
        )
        .await;
        assert_eq!(activity, Some(("Read the ledger.".to_string(), 0, 3600)));
        assert!(
            told.contains("approved. busy until 01:00:00."),
            "the GM is told when it ends: {told}"
        );
    }

    /// A scene in which the GM answers `action` with `approvals`, each conditional on a save
    /// the actor can pass only on a 1, run until the actor fails it.
    async fn failed_save_scene(
        action: Response,
        approvals: Vec<Response>,
    ) -> (SpeechScene, String) {
        for _ in 0..20 {
            let scene = speech_scene().await;
            let (actor, _) = scene_characters(&scene).await;
            sqlx::query(
                "UPDATE character SET sheet = json_set(sheet, '$.dex', '0/0') WHERE id = ?",
            )
            .bind(actor)
            .execute(&scene.store.pool())
            .await
            .unwrap();
            {
                let mut responses = scene.responses.lock().unwrap();
                responses.push_back(action.clone());
                responses.extend(approvals.iter().cloned());
                responses.extend([narrate("It is done."), do_nothing(), do_nothing()]);
            }
            scene
                .game
                .player_message(scene.first.clone(), "Do it.")
                .await
                .unwrap();
            wait_for_npc_work(&scene).await;
            if saves_of(&scene.store, actor)
                .await
                .iter()
                .any(|save| !save.4)
            {
                let told = format!(
                    "{:?}",
                    scene
                        .requests
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|request| &request.messages)
                        .collect::<Vec<_>>()
                );
                return (scene, told);
            }
        }
        panic!("a save passed twenty times on a target of 0");
    }

    fn a_hard_save() -> serde_json::Value {
        serde_json::json!({"attribute": "dex", "modifier": 0, "reason": "the dash"})
    }

    #[tokio::test]
    async fn a_move_whose_save_fails_arrives_nowhere_even_when_approved_again() {
        let approve = tool_call(
            "approve_move",
            serde_json::json!({"action_id": 1, "position": "by the far wall", "seconds": 10, "required_save": a_hard_save()}),
        );
        let (scene, told) = failed_save_scene(
            tool_call("attempt", serde_json::json!({"kind": "move", "description": "Dash to the far wall."})),
            vec![
                approve.clone(),
                approve,
                tool_call(
                    "split_group",
                    serde_json::json!({"character_ids": [1], "current_group_name": "here", "new_group_name": "there"}),
                ),
            ],
        )
        .await;
        let (actor, _) = scene_characters(&scene).await;
        assert_eq!(saves_of(&scene.store, actor).await.len(), 1, "rolled once");
        let position: Option<String> = sqlx::query_scalar(
            "SELECT description FROM character_interaction_group WHERE character_id = ?",
        )
        .bind(actor)
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        assert_ne!(position.as_deref(), Some("by the far wall"));
        assert!(
            told.contains("a group changes only when a move is over"),
            "{told}"
        );
    }

    #[tokio::test]
    async fn a_take_whose_save_fails_leaves_the_item_where_it_was() {
        let (scene, told) = failed_save_scene(
            take_flour(true),
            vec![tool_call(
                "approve_action",
                serde_json::json!({"action_id": 1, "seconds": 10, "required_save": a_hard_save()}),
            )],
        )
        .await;
        let held: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_character JOIN item ON item.id = item_character.item_id \
             WHERE item.name = 'flour sack'",
        )
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        assert_eq!(held, 0);
        assert!(told.contains("failed the DEX save"), "{told}");
    }

    #[tokio::test]
    async fn an_approval_conditional_on_a_save_applies_only_if_the_character_passes() {
        // The modifier makes the target 30, which fails only on a 20, or 0, which passes only
        // on a 1, so each wanted outcome is almost always the first roll; what happened is read
        // from the roll made.
        for (dexterity, modifier, target, want_pass) in
            [("20/20", 10, 30, true), ("10/10", -10, 0, false)]
        {
            let mut rolled_as_wanted = false;
            for _ in 0..20 {
                let scene = speech_scene().await;
                let (climber, _) = scene_characters(&scene).await;
                sqlx::query(
                    "UPDATE character SET sheet = json_set(sheet, '$.dex', ?) WHERE id = ?",
                )
                .bind(dexterity)
                .bind(climber)
                .execute(&scene.store.pool())
                .await
                .unwrap();
                let (activity, told) = approved_action_then_activity(
                    &scene,
                    tool_call(
                        "attempt",
                        serde_json::json!({"kind": "open", "description": "Climb the wall."}),
                    ),
                    tool_call(
                        "approve_action",
                        serde_json::json!({"action_id": 1, "seconds": 60, "required_save": {"attribute": "dex", "modifier": modifier, "reason": "the climb"}}),
                    ),
                )
                .await;
                let saves = saves_of(&scene.store, climber).await;
                assert_eq!(saves.len(), 1, "rolled once: {saves:?}");
                let (attribute, applied, rolled_against, _, passed) = saves[0].clone();
                assert_eq!(
                    (attribute.as_str(), applied, rolled_against),
                    ("dex", modifier, target)
                );
                let approved: bool =
                    sqlx::query_scalar("SELECT approved FROM action WHERE pending_action_id = 1")
                        .fetch_one(&scene.store.pool())
                        .await
                        .unwrap();
                assert!(approved, "approved whether or not the character managed it");
                let doing = if passed {
                    "Climb the wall."
                } else {
                    "Climb the wall. (failed the DEX save)"
                };
                assert_eq!(
                    activity,
                    Some((doing.to_string(), 0, 60)),
                    "the time is spent either way"
                );
                let outcome = if passed {
                    "Action 1 approved. passed the DEX save"
                } else {
                    "Action 1 approved. failed the DEX save, so it was tried and not done"
                };
                assert!(told.contains(outcome), "{told}");
                assert!(failed_chat_turns(&scene).await.is_empty());
                if passed == want_pass {
                    rolled_as_wanted = true;
                    break;
                }
            }
            assert!(rolled_as_wanted, "DEX {dexterity}");
        }
    }

    #[tokio::test]
    async fn a_time_under_ten_seconds_is_ten_and_the_gm_is_told_so() {
        let scene = speech_scene().await;
        let (activity, told) = approved_action_then_activity(
            &scene,
            tool_call(
                "attempt",
                serde_json::json!({"kind": "look", "description": "Look at the door."}),
            ),
            approve_for(1, 3),
        )
        .await;
        assert_eq!(
            activity, None,
            "ten seconds is one short turn, not an activity"
        );
        assert!(
            told.contains("at least 10 seconds"),
            "the GM is told its time was raised: {told}"
        );
    }

    #[tokio::test]
    async fn taking_an_item_the_gm_says_takes_two_minutes_transfers_it_and_busies_the_character() {
        let scene = speech_scene().await;
        let (activity, _) =
            approved_action_then_activity(&scene, take_flour(true), approve_for(1, 120)).await;
        assert_eq!(activity, Some(("taking flour sack".to_string(), 0, 120)));
        let held: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM item_character JOIN item ON item.id = item_character.item_id \
             WHERE item.name = 'flour sack'",
        )
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        assert_eq!(held, 1);
    }

    #[tokio::test]
    async fn a_move_the_gm_says_takes_five_minutes_arrives_when_it_ends() {
        let scene = speech_scene().await;
        let position = || async {
            sqlx::query_scalar::<_, String>(
                "SELECT description FROM character_interaction_group WHERE character_id = ?",
            )
            .bind(scene.first.character_id)
            .fetch_one(&scene.store.pool())
            .await
            .unwrap()
        };
        let before = position().await;
        let (activity, _) = approved_action_then_activity(
            &scene,
            tool_call(
                "attempt",
                serde_json::json!({"kind": "move", "description": "the far wall"}),
            ),
            tool_call(
                "approve_move",
                serde_json::json!({"action_id": 1, "position": "by the far wall", "seconds": 300}),
            ),
        )
        .await;
        assert_eq!(activity, Some(("the far wall".to_string(), 0, 300)));
        assert_eq!(position().await, before, "still on the way");

        // Once the other player has caught up, the move ends and the character is there.
        set_ready_times(&scene.store, scene.second.character_id, 300).await;
        scene.responses.lock().unwrap().extend([
            narrate("You arrive."),
            do_nothing(),
            do_nothing(),
        ]);
        let_activities_end(&scene).await;
        assert_eq!(position().await, "by the far wall");
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    /// Wake the world's worker, then wait until `count` turns for `trigger` have finished and
    /// the NPC responses they opened are done.
    async fn let_turns_finish(scene: &SpeechScene, trigger: &str, count: i64) {
        let_presence_handlers_run(&scene.game, &scene.first).await;
        for _ in 0..400 {
            let finished: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM chat_turn WHERE trigger = ? AND finished_at IS NOT NULL",
            )
            .bind(trigger)
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
            if finished >= count {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        wait_for_npc_work(scene).await;
    }

    #[tokio::test]
    async fn a_long_move_is_checked_on_the_way_and_the_gm_sets_each_next_check() {
        let scene = speech_scene().await;
        let mover = scene.first.character_id;
        let waiting = || async {
            sqlx::query_scalar::<_, i64>("SELECT at FROM activity_check WHERE character_id = ?")
                .bind(mover)
                .fetch_optional(&scene.store.pool())
                .await
                .unwrap()
        };
        let (activity, told) = approved_action_then_activity(
            &scene,
            tool_call("attempt", serde_json::json!({"kind": "move", "description": "the far wall"})),
            tool_call(
                "approve_move",
                serde_json::json!({"action_id": 1, "position": "by the far wall", "seconds": 1200, "check_after": 300}),
            ),
        )
        .await;
        assert_eq!(activity, Some(("the far wall".to_string(), 0, 1200)));
        assert_eq!(waiting().await, Some(300));
        assert!(
            told.contains("busy until 00:20:00, checked at 00:05:00"),
            "the GM is told when the move ends and is checked: {told}"
        );
        // A check comes after the last one and before the end.
        let store = &scene.store;
        for seconds in [0, 1200, 1500] {
            assert!(
                store
                    .set_activity_check(mover, seconds)
                    .await
                    .unwrap()
                    .is_err()
            );
        }

        // The first check: the GM asks for the next, ten minutes in, and the move runs on.
        set_ready_times(store, scene.second.character_id, 300).await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "update_activity_check_time",
                serde_json::json!({"character_id": mover, "check_after": 600}),
            ),
            narrate("The path bends toward the brush."),
            do_nothing(),
            do_nothing(),
        ]);
        let_turns_finish(&scene, "activity check", 1).await;
        assert_eq!(waiting().await, Some(600));
        let checked: i64 =
            sqlx::query_scalar("SELECT checked FROM character_activity WHERE character_id = ?")
                .bind(mover)
                .fetch_one(&store.pool())
                .await
                .unwrap();
        assert_eq!(checked, 300);
        assert!(store.set_activity_check(mover, 300).await.unwrap().is_err());

        // The second check sets none, so the move runs to its end and arrives.
        set_ready_times(store, scene.second.character_id, 600).await;
        scene.responses.lock().unwrap().extend([
            narrate("Nothing stirs in the brush."),
            do_nothing(),
            do_nothing(),
        ]);
        let_turns_finish(&scene, "activity check", 2).await;
        assert_eq!(waiting().await, None);
        let position = || async {
            sqlx::query_scalar::<_, String>(
                "SELECT description FROM character_interaction_group WHERE character_id = ?",
            )
            .bind(mover)
            .fetch_one(&store.pool())
            .await
            .unwrap()
        };
        let before = position().await;
        assert_ne!(before, "by the far wall", "still on the way");
        set_ready_times(store, scene.second.character_id, 1200).await;
        scene.responses.lock().unwrap().extend([
            narrate("You reach the far wall."),
            do_nothing(),
            do_nothing(),
        ]);
        let_activities_end(&scene).await;
        assert_eq!(position().await, "by the far wall");
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn a_check_that_does_not_come_before_the_activitys_end_is_rejected() {
        let scene = speech_scene().await;
        let approve = |check_after: i64| {
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": 1, "seconds": 300, "check_after": check_after}),
            )
        };
        scene.responses.lock().unwrap().extend([
            tool_call(
                "wait",
                serde_json::json!({"description": "watch the door", "seconds": 300}),
            ),
            approve(300),
            approve(0),
            approve(120),
            narrate("It begins."),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Do it.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;
        let checks: Vec<i64> = sqlx::query_scalar("SELECT at FROM activity_check")
            .fetch_all(&scene.store.pool())
            .await
            .unwrap();
        assert_eq!(checks, [120]);
        let told = format!(
            "{:?}",
            scene
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| &request.messages)
                .collect::<Vec<_>>()
        );
        assert!(told.contains("this takes 300"), "{told}");
    }

    #[tokio::test]
    async fn a_group_does_not_change_when_a_long_move_is_approved() {
        let scene = speech_scene().await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "move", "description": "the far wall"}),
            ),
            tool_call(
                "approve_move",
                serde_json::json!({"action_id": 1, "position": "by the far wall", "seconds": 1200}),
            ),
            tool_call(
                "split_group",
                serde_json::json!({
                    "character_ids": [scene.first.character_id],
                    "current_group_name": "outside the hut",
                    "new_group_name": "at the far wall",
                }),
            ),
            narrate("It begins."),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Do it.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;
        let groups: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM interaction_group WHERE retired_at IS NULL")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        assert_eq!(groups, 1, "the move has only begun");
        let told = format!(
            "{:?}",
            scene
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| &request.messages)
                .collect::<Vec<_>>()
        );
        assert!(
            told.contains("The move has begun. Narrate it beginning"),
            "the GM is told the move has begun, not to apply group changes: {told}"
        );
        assert!(
            told.contains("a group changes only when a move is over"),
            "a split while the move runs is refused: {told}"
        );
    }

    #[tokio::test]
    async fn the_gm_can_regroup_characters_when_the_move_they_were_busy_with_ends() {
        let scene = speech_scene().await;
        approved_action_then_activity(
            &scene,
            tool_call(
                "attempt",
                serde_json::json!({"kind": "move", "description": "the far wall"}),
            ),
            tool_call(
                "approve_move",
                serde_json::json!({"action_id": 1, "position": "by the far wall", "seconds": 300}),
            ),
        )
        .await;
        let groups = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM interaction_group WHERE retired_at IS NULL",
            )
            .fetch_one(&scene.store.pool())
            .await
            .unwrap()
        };
        assert_eq!(
            groups().await,
            1,
            "nobody regrouped while the move was running"
        );

        // On the way the mover met another party, which the result of the move shows.
        set_ready_times(&scene.store, scene.second.character_id, 300).await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "split_group",
                serde_json::json!({
                    "character_ids": [scene.first.character_id],
                    "current_group_name": "outside the hut",
                    "new_group_name": "at the far wall",
                }),
            ),
            narrate("The traveller reaches the far wall."),
            narrate("You reach the far wall."),
            do_nothing(),
            do_nothing(),
        ]);
        let_activities_end(&scene).await;
        assert_eq!(
            groups().await,
            2,
            "the GM split the mover off when the move ended"
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn the_gm_can_make_a_character_of_its_group_busy() {
        let scene = speech_scene().await;
        let other = scene
            .store
            .player_actor(&scene.second)
            .await
            .unwrap()
            .character_id();
        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "look", "description": "I look at the hut."}),
            ),
            approve(1),
            tool_call(
                "replace_activity",
                serde_json::json!({
                    "character_id": other,
                    "description": "unconscious",
                    "seconds": 120,
                }),
            ),
            narrate("A beam falls and strikes Mara."),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Look at the hut.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        let activity: (String, i64, i64) = sqlx::query_as(
            "SELECT description, started, ends FROM character_activity WHERE character_id = ?",
        )
        .bind(other)
        .fetch_one(&scene.store.pool())
        .await
        .expect("the GM made the character busy");
        assert_eq!(activity, ("unconscious".to_string(), 0, 120));
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn replacing_a_running_activity_resolves_it_then_narrates_the_replacement_beginning() {
        let scene = speech_scene().await;
        let other = scene
            .store
            .player_actor(&scene.second)
            .await
            .unwrap()
            .character_id();
        insert_activity(&scene.store, other, 0, 600).await;
        // The interrupted activity was a move, which never gets where it was going.
        sqlx::query(
            "INSERT INTO activity_destination (character_id, position) VALUES (?, 'by the door')",
        )
        .bind(other)
        .execute(&scene.store.pool())
        .await
        .unwrap();
        let position_of = || async {
            sqlx::query_scalar::<_, String>(
                "SELECT description FROM character_interaction_group WHERE character_id = ?",
            )
            .bind(other)
            .fetch_one(&scene.store.pool())
            .await
            .unwrap()
        };
        let before = position_of().await;
        let replace = |description: &str, seconds: i64| {
            tool_call(
                "replace_activity",
                serde_json::json!({
                    "character_id": other,
                    "description": description,
                    "seconds": seconds,
                }),
            )
        };
        // The second replacement overwrites the first, which has not begun.
        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "look", "description": "I look at the hut."}),
            ),
            approve(1),
            replace("dazed", 30),
            replace("unconscious", 120),
            narrate("A beam falls from the roof."),
            do_nothing(),
            do_nothing(),
            narrate("The rest was barely begun."),
            narrate("The sleeper slumps unconscious."),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Look at the hut.")
            .await
            .unwrap();
        for _ in 0..400 {
            let begun: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM chat_turn WHERE trigger = 'activity begins' AND finished_at IS NOT NULL",
            )
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
            if begun == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        wait_for_npc_work(&scene).await;

        let activity: (String, i64, i64) = sqlx::query_as(
            "SELECT description, started, ends FROM character_activity WHERE character_id = ?",
        )
        .bind(other)
        .fetch_one(&scene.store.pool())
        .await
        .expect("the replacement is current");
        assert_eq!(
            activity,
            ("unconscious".to_string(), 0, 120),
            "the replacement begins where the interrupted activity did, and the last one queued wins"
        );
        assert_eq!(ready_times(&scene.store, other).await, (0, 0));
        let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM character_next_activity")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        assert_eq!(queued, 0);
        let destinations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM activity_destination")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        assert_eq!(destinations, 0);
        assert_eq!(
            position_of().await,
            before,
            "the interrupted move did not arrive"
        );
        let name = scene.store.character_name(other).await.unwrap();
        let told = format!(
            "{:?}",
            scene
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| &request.messages)
                .collect::<Vec<_>>()
        );
        assert!(
            told.contains("is resolved first, then dazed begins"),
            "the GM is told the replacement is queued: {told}"
        );
        assert!(
            told.contains(&format!(
                "{name}'s activity (resting) began at 00:00:00, was planned to end at 00:10:00, and was cut short at 00:00:00"
            )),
            "the GM is asked for the result of the interrupted activity: {told}"
        );
        assert!(
            told.contains(&format!(
                "{name} is now unconscious, from 00:00:00 until 00:02:00. Narrate it beginning"
            )),
            "the GM is then asked to narrate the replacement beginning: {told}"
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn a_busy_npc_is_offered_every_action_since_doing_one_cuts_its_activity_short() {
        let scene = speech_scene().await;
        let toma: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        insert_activity(&scene.store, toma, 0, 60).await;
        talk(&scene, [do_nothing(), do_nothing()]).await;

        let offered: Vec<usize> = scene
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.tools.iter().any(|tool| tool.name == "do_nothing"))
            .map(|request| request.tools.len())
            .collect();
        assert!(
            offered.len() >= 2 && offered.iter().all(|count| *count == offered[0]),
            "a busy NPC is offered what an idle one is: {offered:?}"
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn a_busy_character_can_still_ask_the_gm() {
        let scene = speech_scene().await;
        for member in [&scene.first, &scene.second] {
            scene
                .store
                .mark_character_present(member.character_id)
                .await
                .unwrap();
        }
        let busy = scene
            .store
            .player_actor(&scene.first)
            .await
            .unwrap()
            .character_id();
        insert_activity(&scene.store, busy, 0, 60).await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "ask_gm",
                serde_json::json!({"question": "What is the hut built from?"}),
            ),
            tool_call(
                "answer",
                serde_json::json!({"action_id": 1, "answer": "Warped boards."}),
            ),
        ]);

        scene
            .game
            .player_message(scene.first.clone(), "What is the hut built from?")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        assert_eq!(
            narrations(&scene.store, &scene.first).await,
            ["Warped boards."]
        );
    }

    /// A character digging until ten minutes in, in a group whose other characters have got to
    /// 100 seconds, so that is the time anything the digger does now cuts the digging short.
    async fn a_digger_in_a_group_that_has_got_to_100_seconds() -> (SpeechScene, i64) {
        let scene = speech_scene().await;
        let (digger, other) = scene_characters(&scene).await;
        insert_activity(&scene.store, digger, 0, 600).await;
        set_ready_times(&scene.store, other, 100).await;
        set_npc_ready_times(&scene.store, 100).await;
        (scene, digger)
    }

    async fn activities_of(store: &Store, character_id: i64) -> Vec<(String, i64, i64)> {
        sqlx::query_as(
            "SELECT description, started, ends FROM character_activity WHERE character_id = ?",
        )
        .bind(character_id)
        .fetch_all(&store.pool())
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_busy_characters_short_action_cuts_its_activity_short_where_the_group_has_got_to() {
        let (scene, digger) = a_digger_in_a_group_that_has_got_to_100_seconds().await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "look", "description": "I look around."}),
            ),
            approve(1),
            narrate("You glance around."),
            do_nothing(),
            do_nothing(),
            narrate("You had dug a little."),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Look around.")
            .await
            .unwrap();
        let_turns_finish(&scene, "activity interrupted", 1).await;
        wait_for_npc_work(&scene).await;

        assert!(
            activities_of(&scene.store, digger).await.is_empty(),
            "the digging was resolved and is over"
        );
        assert_eq!(
            ready_times(&scene.store, digger).await,
            (100, 110),
            "the look began at 100 seconds and used its action"
        );
        let name = scene.store.character_name(digger).await.unwrap();
        let told = format!(
            "{:?}",
            scene
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| &request.messages)
                .collect::<Vec<_>>()
        );
        assert!(
            told.contains("interrupts its activity at 00:01:40, which is resolved first"),
            "the GM is told what its approval did: {told}"
        );
        assert!(
            told.contains(&format!(
                "{name}'s activity (resting) began at 00:00:00, was planned to end at 00:10:00, and was cut short at 00:01:40"
            )),
            "the GM is told how far it got: {told}"
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn a_busy_characters_long_action_replaces_its_activity_from_the_time_it_was_cut_short() {
        let (scene, digger) = a_digger_in_a_group_that_has_got_to_100_seconds().await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "wait",
                serde_json::json!({"description": "rests by the fire", "seconds": 60}),
            ),
            approve_for(1, 60),
            narrate("You leave the digging and rest."),
            do_nothing(),
            do_nothing(),
            narrate("You had dug a little."),
            narrate("You settle by the fire."),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Rest by the fire for a minute.")
            .await
            .unwrap();
        let_turns_finish(&scene, "activity begins", 1).await;
        wait_for_npc_work(&scene).await;

        assert_eq!(
            activities_of(&scene.store, digger).await,
            [("rests by the fire".to_string(), 100, 160)],
            "the rest begins when the digging was cut short"
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn an_action_the_gm_rejects_does_not_interrupt_the_activity() {
        let (scene, digger) = a_digger_in_a_group_that_has_got_to_100_seconds().await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "look", "description": "I look around."}),
            ),
            tool_call(
                "reject_action",
                serde_json::json!({"action_id": 1, "reason": "You are deep in the pit."}),
            ),
            narrate("The pit walls close around you."),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Look around.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM character_next_activity")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        assert_eq!(queued, 0);
        assert_eq!(activities_of(&scene.store, digger).await.len(), 1);
    }

    #[tokio::test]
    async fn a_recorded_inference_keeps_the_tool_definitions_the_agent_was_given() {
        let scene = speech_scene().await;
        scene
            .speak(
                tool_call("speak", serde_json::json!({"words": "Hello all."})),
                serde_json::json!({"action_id": 1}),
            )
            .await;
        let inference: i64 =
            sqlx::query_scalar("SELECT id FROM inference WHERE agent_id = ? ORDER BY id LIMIT 1")
                .bind(scene.first.agent_id)
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        let recorded = scene.store.reconstruct_inference(inference).await.unwrap();
        let speak = recorded
            .request
            .tools
            .iter()
            .find(|tool| tool.name == "speak")
            .expect("the player agent's tools are recorded with the inference");
        assert!(!speak.description.is_empty());
        assert!(speak.schema["properties"]["words"]["description"].is_string());
    }

    #[tokio::test]
    async fn a_players_chat_marks_their_own_characters_speech_and_whispers() {
        let scene = speech_scene().await;
        scene
            .speak(
                tool_call("speak", serde_json::json!({"words": "Hello all."})),
                serde_json::json!({"action_id": 1}),
            )
            .await;
        scene
            .speak(
                tool_call(
                    "speak",
                    serde_json::json!({"private": true, "words": "Psst.", "to": [scene.names[1]]}),
                ),
                serde_json::json!({"action_id": 2}),
            )
            .await;
        let spoken = |chat: Vec<crate::store::PlayerChatEntry>| {
            chat.into_iter()
                .filter(|entry| entry.role == crate::llm::Role::Speech)
                .map(|entry| (entry.speaker.unwrap(), entry.mine, entry.whispered))
                .collect::<Vec<_>>()
        };
        let speaker = scene.names[0].clone();
        assert_eq!(
            spoken(scene.store.player_chat(&scene.first).await.unwrap()),
            vec![
                (speaker.clone(), true, false),
                (speaker.clone(), true, true)
            ]
        );
        assert_eq!(
            spoken(scene.store.player_chat(&scene.second).await.unwrap()),
            vec![(speaker.clone(), false, false), (speaker, false, true)]
        );
    }

    #[tokio::test]
    async fn a_whisper_is_heard_only_by_its_listeners_and_the_speaker() {
        let scene = speech_scene().await;
        scene
            .speak(
                tool_call(
                    "speak",
                    serde_json::json!({"private": true, "words": "Meet me at the mill.", "to": [scene.names[1]]}),
                ),
                serde_json::json!({"action_id": 1}),
            )
            .await;

        let expected = "Meet me at the mill.".to_string();
        assert_eq!(
            heard(&scene.store, &scene.second).await,
            std::slice::from_ref(&expected)
        );
        assert_eq!(heard(&scene.store, &scene.first).await, [expected]);
        assert!(
            heard_by_npc(&scene.store, "Toma").await.is_empty(),
            "an NPC that was not a listener must not receive the whisper"
        );
    }

    #[tokio::test]
    async fn the_gm_can_exclude_a_hearer_from_ordinary_speech() {
        let scene = speech_scene().await;
        scene
            .speak(
                tool_call("speak", serde_json::json!({"words": "Stand back."})),
                serde_json::json!({"action_id": 1, "exclude": [scene.names[1]]}),
            )
            .await;

        assert!(heard(&scene.store, &scene.second).await.is_empty());
        assert_eq!(heard_by_npc(&scene.store, "Toma").await.len(), 1);
    }

    #[tokio::test]
    async fn an_invalid_audience_is_returned_to_the_gm_and_nothing_is_resolved() {
        let scene = speech_scene().await;
        scene.responses.lock().unwrap().extend([
            tool_call("speak", serde_json::json!({"words": "Hello."})),
            tool_call(
                "approve_speech",
                serde_json::json!({"action_id": 1, "include": ["Nobody"]}),
            ),
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": 1, "seconds": 10}),
            ),
            narrate("A greeting."),
        ]);

        scene
            .game
            .player_message(scene.first.clone(), "Greet them.")
            .await
            .unwrap();

        let refusal = tool_results(&scene.requests.lock().unwrap()[2])
            .pop()
            .unwrap();
        assert!(
            refusal.contains("rejected") && refusal.contains("Nobody"),
            "the GM must see why the audience was refused: {refusal}"
        );
        assert_eq!(
            heard(&scene.store, &scene.second).await.len(),
            1,
            "the retry resolved it"
        );
    }

    #[tokio::test]
    async fn contradictory_or_impossible_audience_overrides_are_refused() {
        let scene = speech_scene().await;
        let listener = scene.names[1].clone();
        let speaker = scene.names[0].clone();
        scene.responses.lock().unwrap().extend([
            tool_call("speak", serde_json::json!({"words": "Hello."})),
            tool_call(
                "approve_speech",
                serde_json::json!({"action_id": 1, "include": [listener], "exclude": [listener]}),
            ),
            tool_call(
                "approve_speech",
                serde_json::json!({"action_id": 1, "exclude": [speaker]}),
            ),
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": 1, "seconds": 10}),
            ),
            narrate("A greeting."),
        ]);

        scene
            .game
            .player_message(scene.first.clone(), "Greet them.")
            .await
            .unwrap();

        let requests = scene.requests.lock().unwrap();
        let both = tool_results(&requests[2]).pop().unwrap();
        let speaker_excluded = tool_results(&requests[3]).pop().unwrap();
        assert!(both.contains("both included and excluded"), "{both}");
        assert!(
            speaker_excluded.contains("hears their own words"),
            "{speaker_excluded}"
        );
    }

    #[tokio::test]
    async fn the_gms_prefix_is_shown_to_every_hearer_before_the_words() {
        let scene = speech_scene().await;
        scene
            .speak(
                tool_call("speak", serde_json::json!({"words": "Run!"})),
                serde_json::json!({"action_id": 1, "prefix": "(Over the din)"}),
            )
            .await;

        let expected = "(Over the din) Run!".to_string();
        assert_eq!(
            heard(&scene.store, &scene.second).await,
            std::slice::from_ref(&expected)
        );
        assert_eq!(
            heard(&scene.store, &scene.first).await,
            std::slice::from_ref(&expected)
        );
        assert_eq!(heard_by_npc(&scene.store, "Toma").await, [expected]);
    }

    #[tokio::test]
    async fn only_the_speech_approval_offers_the_gm_a_choice_of_who_hears() {
        let scene = speech_scene().await;
        scene
            .speak(
                tool_call("speak", serde_json::json!({"words": "Hello."})),
                serde_json::json!({"action_id": 1}),
            )
            .await;
        let requests = scene.requests.lock().unwrap();
        let gm = requests
            .iter()
            .find(|request| {
                request
                    .tools
                    .iter()
                    .any(|tool| tool.name == "approve_action")
            })
            .expect("the GM was asked to approve");
        let arguments = |name: &str| {
            let tool = gm.tools.iter().find(|tool| tool.name == name).unwrap();
            let mut keys: Vec<&str> = tool.schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort();
            keys.join(",")
        };
        assert_eq!(
            arguments("approve_action"),
            "action_id,check_after,required_save,seconds"
        );
        assert_eq!(
            arguments("approve_speech"),
            "action_id,exclude,include,prefix"
        );
    }

    #[tokio::test]
    async fn a_prefix_on_something_that_is_not_speech_is_refused() {
        let scene = speech_scene().await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "look", "description": "the room"}),
            ),
            tool_call(
                "approve_speech",
                serde_json::json!({"action_id": 1, "prefix": "(Quietly)"}),
            ),
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": 1, "seconds": 10}),
            ),
            narrate("A bare room."),
        ]);

        scene
            .game
            .player_message(scene.first.clone(), "Look around.")
            .await
            .unwrap();

        let refusal = tool_results(&scene.requests.lock().unwrap()[2])
            .pop()
            .unwrap();
        assert!(refusal.contains("is not speech"), "{refusal}");

        // The invalid call is an error, not a normal path: it is recorded as
        // rejected and Developer Mode flags the tool result it produced.
        let owner = scene
            .store
            .find_or_create_user("warden@example.test", "Warden")
            .await
            .unwrap();
        scene
            .store
            .set_developer_mode(owner.id, scene.first.world_id, true)
            .await
            .unwrap();
        let gm_history = scene
            .store
            .interaction_group_chat(
                scene
                    .store
                    .character_interaction_group_id(scene.first.character_id)
                    .await
                    .unwrap(),
            )
            .await
            .unwrap();
        let entries = scene
            .store
            .chat_entries(owner.id, scene.first.world_id, gm_history.chat_id(), 200)
            .await
            .unwrap();
        let flagged: Vec<_> = entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry,
                    crate::store::RawHistoryEntry::Message {
                        output_rejected: true,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(flagged.len(), 1, "{entries:#?}");
    }

    #[tokio::test]
    async fn an_overlong_prefix_is_returned_to_the_gm() {
        let scene = speech_scene().await;
        scene.responses.lock().unwrap().extend([
            tool_call("speak", serde_json::json!({"words": "Hello."})),
            tool_call(
                "approve_speech",
                serde_json::json!({"action_id": 1, "prefix": "x".repeat(300)}),
            ),
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": 1, "seconds": 10}),
            ),
            narrate("A greeting."),
        ]);

        scene
            .game
            .player_message(scene.first.clone(), "Greet them.")
            .await
            .unwrap();

        let refusal = tool_results(&scene.requests.lock().unwrap()[2])
            .pop()
            .unwrap();
        assert!(refusal.contains("rejected"), "{refusal}");
        assert_eq!(
            heard(&scene.store, &scene.second).await.len(),
            1,
            "the retry without a prefix resolved it"
        );
    }

    /// Every tool call is followed directly by all of its batch's results.
    fn assert_results_follow_calls(messages: &[Message]) {
        for (index, message) in messages.iter().enumerate() {
            if let MessageContent::ToolCalls(calls) = &message.content {
                for offset in 1..=calls.len() {
                    assert!(
                        matches!(
                            messages.get(index + offset).map(|message| &message.content),
                            Some(MessageContent::ToolResult { .. })
                        ),
                        "result {offset} of {} must follow its calls directly: {messages:?}",
                        calls.len()
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn gm_narration_of_a_whisper_reaches_only_those_who_heard_it() {
        let scene = speech_scene().await;
        for member in [&scene.first, &scene.second] {
            scene
                .store
                .mark_character_present(member.character_id)
                .await
                .unwrap();
        }
        scene
            .speak(
                tool_call(
                    "speak",
                    serde_json::json!({"private": true, "words": "The cache is under the floor.", "to": ["Toma"]}),
                ),
                serde_json::json!({"action_id": 1}),
            )
            .await;

        let narrations = |chat: Vec<crate::store::PlayerChatEntry>| {
            chat.into_iter()
                .filter(|entry| entry.role == Role::Narration)
                .count()
        };
        assert_eq!(
            narrations(scene.store.player_chat(&scene.first).await.unwrap()),
            1,
            "the speaker is told how the GM describes it"
        );
        assert_eq!(
            narrations(scene.store.player_chat(&scene.second).await.unwrap()),
            0,
            "a connected player who was not a listener must not receive the narration of a private whisper"
        );
    }

    /// How many recorded requests were the GM's (the only agent that narrates),
    /// leaving out the NPCs' decisions about what it narrated.
    fn gm_requests(requests: &Arc<Mutex<Vec<crate::llm::Request>>>) -> usize {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| {
                request
                    .tools
                    .iter()
                    .any(|tool| tool.name == "narrate_group")
            })
            .count()
    }

    /// What each narration entry in a player's chat says.
    async fn narrations(store: &Store, member: &PlayerAgent) -> Vec<String> {
        store
            .player_chat(member)
            .await
            .unwrap()
            .into_iter()
            .filter(|entry| entry.role == Role::Narration)
            .map(|entry| entry.text)
            .collect()
    }

    /// `first` looks around, the GM approves and ends its turn with `narration`.
    /// Both players are connected so each can receive narration.
    /// `n` NPC decisions with nothing to add.
    fn quiet(n: usize) -> Vec<Response> {
        (0..n).map(|_| do_nothing()).collect()
    }

    /// `npc_script` is what the NPCs that receive the narration then answer.
    async fn look_and_narrate(scene: &SpeechScene, narration: Response, npc_script: Vec<Response>) {
        for member in [&scene.first, &scene.second] {
            scene
                .store
                .mark_character_present(member.character_id)
                .await
                .unwrap();
        }
        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "look", "description": "the room"}),
            ),
            approve(1),
            narration,
        ]);
        scene.responses.lock().unwrap().extend(npc_script);
        scene
            .game
            .player_message(scene.first.clone(), "Look around.")
            .await
            .unwrap();
        wait_for_npc_work(scene).await;
    }

    #[tokio::test]
    async fn actor_and_others_narration_gives_each_audience_only_its_own_text() {
        let scene = separate_narration_scene().await;
        look_and_narrate(
            &scene,
            tool_call(
                "narrate_actor_and_others",
                serde_json::json!({
                    "actor_text": "From the rock you see three guards.",
                    "others_text": "The adventurer climbs the rock.",
                }),
            ),
            quiet(2),
        )
        .await;

        assert_eq!(
            narrations(&scene.store, &scene.first).await,
            ["From the rock you see three guards."]
        );
        assert_eq!(
            narrations(&scene.store, &scene.second).await,
            ["The adventurer climbs the rock."]
        );
        // The player's request, two GM calls, then Mara and Toma: the GM's turn ended
        // with its narration, with no closing inference.
        assert_eq!(scene.requests.lock().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn excluded_and_unnamed_characters_receive_no_narration() {
        let scene = separate_narration_scene().await;
        look_and_narrate(
            &scene,
            tool_call(
                "narrate_actor_and_others",
                serde_json::json!({
                    "actor_text": "You see the guards.",
                    "others_text": "The adventurer looks over the wall.",
                    "exclude_character_ids": [scene.second.character_id],
                }),
            ),
            quiet(2),
        )
        .await;
        assert_eq!(
            narrations(&scene.store, &scene.first).await,
            ["You see the guards."]
        );
        assert!(narrations(&scene.store, &scene.second).await.is_empty());

        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "look", "description": "the sky"}),
            ),
            approve(2),
            tool_call(
                "narrate_characters",
                serde_json::json!({
                    "character_ids": [scene.second.character_id],
                    "text": "A cold wind touches only you.",
                }),
            ),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Look up.")
            .await
            .unwrap();
        assert_eq!(
            narrations(&scene.store, &scene.second).await,
            ["A cold wind touches only you."]
        );
        assert_eq!(narrations(&scene.store, &scene.first).await.len(), 1);
    }

    /// An `ask_gm` is a question to the GM: it offers only `answer` and
    /// `reject_action`, and the answer reaches the asker alone.
    #[tokio::test]
    async fn the_gm_answers_an_ask_to_the_asker_alone_or_rejects_it() {
        let scene = speech_scene().await;
        for member in [&scene.first, &scene.second] {
            scene
                .store
                .mark_character_present(member.character_id)
                .await
                .unwrap();
        }
        let ask = |question: &str| tool_call("ask_gm", serde_json::json!({"question": question}));
        scene.responses.lock().unwrap().extend([
            ask("What is the hut built from?"),
            tool_call(
                "answer",
                serde_json::json!({"action_id": 1, "answer": "Warped boards."}),
            ),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "What is the hut built from?")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;
        assert_eq!(
            narrations(&scene.store, &scene.first).await,
            ["Warped boards."]
        );
        assert!(narrations(&scene.store, &scene.second).await.is_empty());
        {
            let requests = scene.requests.lock().unwrap();
            let gm = &requests[1];
            let mut tools: Vec<_> = gm.tools.iter().map(|tool| tool.name.as_str()).collect();
            tools.sort();
            assert_eq!(tools, ["answer", "reject_action"]);
        }

        scene.responses.lock().unwrap().extend([
            ask("Toma speaks up: \"Leave my door alone.\""),
            tool_call(
                "reject_action",
                serde_json::json!({"action_id": 2, "reason": "That is speech; use speak."}),
            ),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Say something.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;
        assert_eq!(
            narrations(&scene.store, &scene.first).await,
            ["Warped boards.", "That is speech; use speak."]
        );
        assert!(narrations(&scene.store, &scene.second).await.is_empty());
        let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pending_action")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        assert_eq!(pending, 0);
        assert_no_rejected_output(&scene.store).await;
    }

    #[tokio::test]
    async fn the_gm_may_approve_and_narrate_in_one_response() {
        let scene = speech_scene().await;
        for member in [&scene.first, &scene.second] {
            scene
                .store
                .mark_character_present(member.character_id)
                .await
                .unwrap();
        }
        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "look", "description": "the room"}),
            ),
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve".into(),
                    name: "approve_action".into(),
                    arguments: serde_json::json!({"action_id": 1, "seconds": 10}).to_string(),
                },
                ToolCall {
                    id: "narrate".into(),
                    name: "narrate_group".into(),
                    arguments: serde_json::json!({"text": "The room is bare."}).to_string(),
                },
            ])),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Look around.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        assert_eq!(
            narrations(&scene.store, &scene.second).await,
            ["The room is bare."]
        );
        // The player's request, one GM response holding both calls, then Mara and
        // Toma.
        assert_eq!(scene.requests.lock().unwrap().len(), 4);
        let rejected: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_execution WHERE status = 'rejected'")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        assert_eq!(rejected, 0);
    }

    #[tokio::test]
    async fn narrating_nothing_ends_the_turn_and_delivers_nothing() {
        let scene = speech_scene().await;
        look_and_narrate(
            &scene,
            tool_call("narrate_nothing", serde_json::json!({})),
            quiet(0),
        )
        .await;

        assert!(narrations(&scene.store, &scene.first).await.is_empty());
        assert!(narrations(&scene.store, &scene.second).await.is_empty());
        assert_eq!(scene.requests.lock().unwrap().len(), 3);
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn invalid_narration_is_answered_to_the_gm_flagged_and_delivers_nothing() {
        let scene = speech_scene().await;
        for member in [&scene.first, &scene.second] {
            scene
                .store
                .mark_character_present(member.character_id)
                .await
                .unwrap();
        }
        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "look", "description": "the room"}),
            ),
            // Narrating before the action is decided.
            tool_call("narrate_group", serde_json::json!({"text": "Too early."})),
            approve(1),
            // A character who is not in the interaction group.
            tool_call(
                "narrate_characters",
                serde_json::json!({"character_ids": [999_999], "text": "To a stranger."}),
            ),
            // More than one narration in a response.
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "one".into(),
                    name: "narrate_group".into(),
                    arguments: serde_json::json!({"text": "First."}).to_string(),
                },
                ToolCall {
                    id: "two".into(),
                    name: "narrate_nothing".into(),
                    arguments: "{}".into(),
                },
            ])),
            // Plain text instead of a narrate tool, long enough to be shown shortened.
            response(Content::Text(format!(
                "The room is empty. {}",
                "Dust. ".repeat(100)
            ))),
            narrate("The room is bare."),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Look around.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        for member in [&scene.first, &scene.second] {
            assert_eq!(
                narrations(&scene.store, member).await,
                ["The room is bare."],
                "only the valid narration is delivered"
            );
        }
        let rejected: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_execution WHERE status = 'rejected'")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        assert_eq!(
            rejected, 4,
            "early, foreign, and both calls of the mixed response"
        );
        let refused: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM message WHERE reply_rejected = 1")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        assert_eq!(refused, 1, "the plain-text reply is flagged");
        let last_gm_request = scene.requests.lock().unwrap()[6].clone();
        assert!(
            matches!(&last_gm_request.messages.last().unwrap().content,
                MessageContent::Text(text) if text.contains("narrate_group")),
            "the GM is told how to end its turn: {:?}",
            last_gm_request.messages.last()
        );
        // The refused reply is shown by its start; the record keeps all of it.
        let cut = crate::prompts::current()
            .unwrap()
            .history
            .refused_reply_cut
            .clone();
        let refused = &last_gm_request.messages[last_gm_request.messages.len() - 2];
        assert!(
            matches!(&refused.content, MessageContent::Text(text)
                if text.starts_with("The room is empty. Dust.")
                    && text.ends_with(&cut)
                    && text.chars().count() < 500),
            "{:?}",
            refused.content
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[test]
    fn speech_must_name_who_hears_it_only_when_private() {
        let valid = |arguments: serde_json::Value| validate_speak_action(&arguments.to_string());
        assert!(valid(serde_json::json!({"words": "Hi."})).is_ok());
        assert!(valid(serde_json::json!({"words": "Hi.", "to": ["Toma"]})).is_ok());
        assert!(valid(serde_json::json!({"words": "Hi.", "to": ["Toma", "Mara"]})).is_ok());
        assert!(valid(serde_json::json!({"words": "Hi.", "private": true})).is_err());
        assert!(
            valid(serde_json::json!({"words": "Hi.", "private": true, "to": ["Toma", "Mara"]}))
                .is_ok()
        );
        assert!(valid(serde_json::json!({"words": " ", "to": ["Toma"]})).is_err());
    }

    #[tokio::test]
    async fn each_attempt_kind_reaches_the_gm_with_its_kind_and_is_resolved_like_any_action() {
        let scene = speech_scene().await;
        // An ask is a question to the GM, judged in its own request.
        let kinds = ["look", "investigate", "open", "gesture"];
        let approved_before: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM action WHERE approved = 1")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        for (index, kind) in kinds.iter().enumerate() {
            scene.responses.lock().unwrap().extend([
                tool_call(
                    "attempt",
                    serde_json::json!({"kind": kind, "description": "the shutters"}),
                ),
                approve(i64::try_from(index).unwrap() + 1),
                tool_call("narrate_nothing", serde_json::json!({})),
            ]);
            scene
                .game
                .player_message(scene.first.clone(), "Try the shutters.")
                .await
                .unwrap();
            // One action in a short turn: the player ends it before the next.
            scene
                .store
                .end_turn(scene.first.character_id)
                .await
                .unwrap();
        }

        {
            let requests = scene.requests.lock().unwrap();
            // The player agent is offered one attempt tool, not one per kind.
            let offered = requests[0]
                .tools
                .iter()
                .filter(|tool| tool.name == "attempt")
                .count();
            assert_eq!(offered, 1);
            // The GM is told which kind was used, and the arguments it carried.
            for (index, kind) in kinds.iter().enumerate() {
                let asked = requests.iter().any(|request| {
                    matches!(request.messages.last().map(|message| &message.content),
                        Some(MessageContent::Text(text))
                            if text.contains(&format!("takes action {}: a `{kind}` request", index + 1))
                                && text.contains("the shutters"))
                });
                assert!(asked, "the GM was not asked about a `{kind}` attempt");
            }
        }
        let approved: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM action WHERE approved = 1")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        assert_eq!(approved - approved_before, 4);
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    async fn character_id(scene: &SpeechScene, name: &str) -> i64 {
        sqlx::query_scalar("SELECT id FROM character WHERE name = ?")
            .bind(name)
            .fetch_one(&scene.store.pool())
            .await
            .unwrap()
    }

    async fn items_held(scene: &SpeechScene) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM item_character")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap()
    }

    fn take_flour(committed: bool) -> Response {
        tool_call(
            "take",
            serde_json::json!({"item": "flour sack", "committed": committed}),
        )
    }

    fn intervention_check(action_id: i64, character_ids: &[i64]) -> Response {
        tool_call(
            "intervention_check",
            serde_json::json!({"action_id": action_id, "character_ids": character_ids}),
        )
    }

    #[tokio::test]
    async fn an_npcs_spoken_objection_can_stop_a_tentative_take_before_it_happens() {
        let scene = speech_scene().await;
        let toma = character_id(&scene, "Toma").await;
        let speaker = scene.names[0].clone();
        let held_before = items_held(&scene).await;
        scene.responses.lock().unwrap().extend([
            take_flour(false),
            intervention_check(1, &[toma]),
            // Toma answers the check with a warning.
            propose("Don't touch that sack!", &speaker, 2),
            // The take is not speech, but the reaction is: its hearing controls
            // must still be there to use.
            tool_call(
                "approve_speech",
                serde_json::json!({"action_id": 2, "prefix": "Across the room:"}),
            ),
            tool_call(
                "reject_action",
                serde_json::json!({"action_id": 1, "reason": "Toma stops you."}),
            ),
            tool_call("narrate_nothing", serde_json::json!({})),
            // Mara hears Toma's warning and has nothing to add.
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Take the flour sack.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        assert_eq!(
            items_held(&scene).await,
            held_before,
            "the take was stopped"
        );
        assert!(
            heard(&scene.store, &scene.first)
                .await
                .contains(&"Across the room: Don't touch that sack!".to_string()),
            "the warning was said, with the GM's prefix, before the take was decided"
        );
        assert!(
            scene
                .requests
                .lock()
                .unwrap()
                .iter()
                .flat_map(tool_results)
                .any(|result| result.contains("Toma proposes action 2")),
            "the GM was told Toma's reaction and its action id"
        );
        // Approving the reaction leaves the take undecided and says so, instead
        // of telling the GM to narrate; deciding the take last does tell it.
        let results: Vec<String> = scene
            .requests
            .lock()
            .unwrap()
            .iter()
            .flat_map(tool_results)
            .collect();
        let after_reaction = results
            .iter()
            .find(|result| result.starts_with("Action 2 approved"))
            .expect("the reaction's approval result");
        assert!(
            after_reaction.ends_with("Still to decide: action 1."),
            "{after_reaction}"
        );
        let after_take = results
            .iter()
            .find(|result| result.starts_with("Action 1 rejected"))
            .expect("the take's rejection result");
        assert!(
            after_take.ends_with("End your turn with a narrate tool."),
            "{after_take}"
        );
        // Toma was asked inside the GM's call, as its child.
        let asked_in_call: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_turn JOIN npc_agent ON npc_agent.agent_id = agent_turn.agent_id \
             WHERE npc_agent.character_id = ? AND agent_turn.parent_tool_execution_id IS NOT NULL",
        )
        .bind(toma)
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        assert_eq!(asked_in_call, 1);
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn a_committed_take_goes_ahead_and_the_gm_is_told_it_is_committed() {
        let scene = speech_scene().await;
        let held_before = items_held(&scene).await;
        scene.responses.lock().unwrap().extend([
            take_flour(true),
            approve(1),
            tool_call("narrate_nothing", serde_json::json!({})),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Take the flour sack anyway.")
            .await
            .unwrap();

        assert_eq!(items_held(&scene).await, held_before + 1);
        let told = scene.requests.lock().unwrap().iter().any(|request| {
            matches!(request.messages.last().map(|message| &message.content),
                Some(MessageContent::Text(text)) if text.contains("\"committed\":true"))
        });
        assert!(told, "the GM's request says the take is committed");
    }

    #[tokio::test]
    async fn an_intervention_check_asks_npcs_and_says_who_it_did_not_ask_instead_of_refusing() {
        let scene = speech_scene().await;
        let player = scene.first.character_id;
        let toma = character_id(&scene, "Toma").await;
        scene.responses.lock().unwrap().extend([
            take_flour(false),
            intervention_check(1, &[player]),
            intervention_check(9, &[toma]),
            intervention_check(1, &[]),
            intervention_check(1, &[i64::MAX]),
            approve(1),
            tool_call("narrate_nothing", serde_json::json!({})),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Take the flour sack.")
            .await
            .unwrap();

        let rejected: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_execution WHERE status = 'rejected'")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        assert_eq!(
            rejected, 3,
            "another action, nobody and a stranger are refused; the actor is reported"
        );
        let results: Vec<String> = scene
            .requests
            .lock()
            .unwrap()
            .iter()
            .flat_map(tool_results)
            .collect();
        assert!(
            results.iter().any(
                |result| result.starts_with("Nobody intervenes in action 1.")
                    && result.contains("(taking the action)")
            ),
            "{results:?}"
        );
        assert_eq!(decisions_asked(&scene, "Toma").await, 0);
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    fn calls(calls: &[(&str, serde_json::Value)]) -> Response {
        response(Content::ToolCalls(
            calls
                .iter()
                .map(|(name, arguments)| ToolCall {
                    id: format!("{name}-call"),
                    name: (*name).into(),
                    arguments: arguments.to_string(),
                })
                .collect(),
        ))
    }

    async fn reply_status(scene: &SpeechScene, character_id: i64) -> Vec<String> {
        sqlx::query_scalar("SELECT status FROM pending_reply WHERE character_id = ? ORDER BY rowid")
            .bind(character_id)
            .fetch_all(&scene.store.pool())
            .await
            .unwrap()
    }

    async fn chat_texts(scene: &SpeechScene, member: &PlayerAgent) -> Vec<String> {
        scene
            .store
            .player_chat(member)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.text)
            .collect()
    }

    #[tokio::test]
    async fn a_player_asked_in_an_intervention_check_answers_and_the_gm_decides_once_everyone_has()
    {
        let scene = speech_scene().await;
        let toma = character_id(&scene, "Toma").await;
        let second = scene.second.character_id;
        let speaker = scene.names[0].clone();
        let held_before = items_held(&scene).await;
        scene.responses.lock().unwrap().extend([
            take_flour(false),
            // The second player is asked before Toma decides.
            calls(&[(
                "intervention_check",
                serde_json::json!({"action_id": 1, "character_ids": [second, toma]}),
            )]),
            propose("Wait!", &speaker, 2),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Take the flour sack.")
            .await
            .unwrap();

        assert_eq!(items_held(&scene).await, held_before, "the GM is waiting");
        assert!(
            chat_texts(&scene, &scene.second)
                .await
                .iter()
                .any(|text| text.contains("is about to act: a `take` request")),
            "the question reaches the asked player's chat"
        );
        assert_eq!(reply_status(&scene, second).await, ["open"]);
        let told: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(recorded_content.body, '$.content.value') FROM tool_execution              JOIN recorded_content ON recorded_content.id = tool_execution.result_content_id",
        )
        .fetch_all(&scene.store.pool())
        .await
        .unwrap();
        assert!(
            told.iter()
                .any(|result| result.contains("The GM asked others whether")),
            "the acting player's own call is told the GM is waiting: {told:?}"
        );

        // Two earlier misses: answering resets the count.
        sqlx::query("UPDATE world_member SET missed_replies = 2 WHERE user_id = ?")
            .bind(scene.second.user_id)
            .execute(&scene.store.pool())
            .await
            .unwrap();
        scene.responses.lock().unwrap().extend([
            do_nothing(),
            approve(1),
            approve(2),
            tool_call("narrate_nothing", serde_json::json!({})),
            do_nothing(),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.second.clone(), "I let it happen.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        assert_eq!(items_held(&scene).await, held_before + 1);
        assert_eq!(reply_status(&scene, second).await, ["answered"]);
        let missed: i64 =
            sqlx::query_scalar("SELECT missed_replies FROM world_member WHERE user_id = ?")
                .bind(scene.second.user_id)
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        assert_eq!(missed, 0);
        let told_gm = scene.requests.lock().unwrap().iter().any(|request| {
            matches!(request.messages.last().map(|message| &message.content),
                Some(MessageContent::Text(text))
                    if text.contains("Everyone you asked about action 1 has answered.")
                        && text.contains("does nothing."))
        });
        assert!(told_gm, "the GM's next turn carries the answer");
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn a_player_who_does_not_answer_in_time_does_nothing_and_three_misses_in_a_row_make_them_away()
     {
        let scene = speech_scene_with_rules(
            Limits::default(),
            GameSettings {
                player_response_timeout: 0,
                ..GameSettings::default()
            },
        )
        .await;
        let second = scene.second.character_id;
        let mut changes = scene.game.subscribe(&scene.second).await.unwrap();
        for action_id in 1..=3 {
            scene.responses.lock().unwrap().extend([
                tool_call(
                    "attempt",
                    serde_json::json!({"kind": "look", "description": "look around"}),
                ),
                intervention_check(action_id, &[second]),
                // The deadline passes at once; the GM then decides.
                approve(action_id),
                narrate("You look around."),
            ]);
            scene
                .game
                .player_message(scene.first.clone(), "Look around.")
                .await
                .unwrap();
            let_presence_handlers_run(&scene.game, &scene.first).await;
            assert!(scene.responses.lock().unwrap().is_empty());
        }
        assert_eq!(
            reply_status(&scene, second).await,
            ["timed_out", "timed_out", "timed_out"]
        );
        let mut away = false;
        while let Ok(change) = changes.try_recv() {
            away |= change
                == ChatChange::Away {
                    character_id: second,
                };
        }
        assert!(away, "the third miss in a row ends their connection");
        let members = scene
            .store
            .world_members(scene.first.world_id)
            .await
            .unwrap();
        assert!(
            members
                .iter()
                .any(|member| member.user_id == scene.second.user_id && member.away)
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn calls_after_a_waiting_intervention_check_do_not_run() {
        let scene = speech_scene().await;
        let second = scene.second.character_id;
        let held_before = items_held(&scene).await;
        scene.responses.lock().unwrap().extend([
            take_flour(false),
            calls(&[
                (
                    "intervention_check",
                    serde_json::json!({"action_id": 1, "character_ids": [second]}),
                ),
                (
                    "approve_action",
                    serde_json::json!({"action_id": 1, "seconds": 10}),
                ),
            ]),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Take the flour sack.")
            .await
            .unwrap();

        assert_eq!(items_held(&scene).await, held_before);
        let not_run: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_execution WHERE status = 'unexecuted'")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        assert_eq!(not_run, 1);
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn a_proposed_reaction_must_be_decided_before_the_gm_narrates() {
        let scene = speech_scene().await;
        let toma = character_id(&scene, "Toma").await;
        let speaker = scene.names[0].clone();
        scene.responses.lock().unwrap().extend([
            take_flour(false),
            intervention_check(1, &[toma]),
            propose("Wait!", &speaker, 2),
            approve(1),
            // Narrating while Toma's reaction is undecided is refused.
            tool_call("narrate_nothing", serde_json::json!({})),
            approve(2),
            tool_call("narrate_nothing", serde_json::json!({})),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Take the flour sack.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        let rejected: Vec<String> = sqlx::query_scalar(
            "SELECT content_text FROM (SELECT json_extract(recorded_content.body, '$.content.value') AS content_text \
             FROM tool_execution JOIN recorded_content ON recorded_content.id = tool_execution.result_content_id \
             WHERE tool_execution.status = 'rejected')",
        )
        .fetch_all(&scene.store.pool())
        .await
        .unwrap();
        assert!(
            matches!(rejected.as_slice(), [one] if one.contains("action 2 is not yet approved or rejected")),
            "{rejected:?}"
        );
        assert!(
            heard(&scene.store, &scene.first)
                .await
                .contains(&"Wait!".to_string())
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn an_intervention_check_where_nobody_objects_changes_nothing() {
        let scene = speech_scene().await;
        let toma = character_id(&scene, "Toma").await;
        let mara = character_id(&scene, "Mara").await;
        let held_before = items_held(&scene).await;
        scene.responses.lock().unwrap().extend([
            take_flour(false),
            intervention_check(1, &[toma, mara]),
            do_nothing(),
            do_nothing(),
            approve(1),
            tool_call("narrate_nothing", serde_json::json!({})),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Take the flour sack.")
            .await
            .unwrap();

        let told = tool_results(&scene.requests.lock().unwrap()[4]);
        assert!(
            told.iter()
                .any(|result| result.contains("Nobody intervenes in action 1")),
            "{told:?}"
        );
        assert_eq!(items_held(&scene).await, held_before + 1);
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    /// How many decisions each NPC has been asked for, by name.
    async fn decisions_asked(scene: &SpeechScene, name: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM npc_candidate JOIN character ON character.id = npc_candidate.character_id \
             WHERE character.name = ? AND npc_candidate.decision_agent_turn_id IS NOT NULL",
        )
        .bind(name)
        .fetch_one(&scene.store.pool())
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn an_npc_that_received_narration_answers_it_and_its_decision_names_only_its_own_message()
    {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        look_and_narrate(
            &scene,
            narrate("A cold wind blows through the hut."),
            // Mara proposes to speak and Toma has nothing to add; the GM judges
            // Mara's words and conveys nothing more; Toma hears them.
            vec![
                propose("Close the shutters.", &speaker, 2),
                do_nothing(),
                approve(2),
                tool_call("narrate_nothing", serde_json::json!({})),
                do_nothing(),
            ],
        )
        .await;

        for npc in ["Mara", "Toma"] {
            assert_eq!(
                narrated_to_npc(&scene.store, npc).await,
                ["A cold wind blows through the hut."],
                "{npc} perceived the narration in its own history"
            );
        }
        assert!(
            heard(&scene.store, &scene.first)
                .await
                .contains(&"Close the shutters.".to_string()),
            "Mara's answer to the narration was said"
        );
        // Every decision was caused only by messages in the deciding NPC's
        // own history, never by another NPC's copy.
        let foreign: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM npc_candidate \
             JOIN agent_turn ON agent_turn.id = npc_candidate.decision_agent_turn_id \
             JOIN chat_turn_cause ON chat_turn_cause.child_chat_turn_id = agent_turn.chat_turn_id \
             JOIN history_entry ON history_entry.id = chat_turn_cause.source_message_id \
             WHERE history_entry.chat_id <> agent_turn.chat_id",
        )
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        let own: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM npc_candidate \
             JOIN agent_turn ON agent_turn.id = npc_candidate.decision_agent_turn_id \
             JOIN chat_turn_cause ON chat_turn_cause.child_chat_turn_id = agent_turn.chat_turn_id \
             JOIN history_entry ON history_entry.id = chat_turn_cause.source_message_id \
             WHERE history_entry.chat_id = agent_turn.chat_id",
        )
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        assert_eq!(foreign, 0);
        assert!(own >= 2, "each decision names the message it answers");
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn an_npc_is_not_asked_about_the_narration_of_its_own_words() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        scene.responses.lock().unwrap().extend([
            // The player speaks to Toma; the GM narrates it to everyone who heard.
            tool_call(
                "speak",
                serde_json::json!({"words": "Where is the flour?", "to": ["Toma"]}),
            ),
            approve(1),
            narrate("Toma looks up."),
            // Mara answers and Toma stays quiet; the GM then narrates Mara's words.
            propose("In the hut.", &speaker, 2),
            do_nothing(),
            approve(2),
            narrate("Mara speaks."),
            // Only Toma, who did not speak, is asked about that.
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        assert_eq!(decisions_asked(&scene, "Mara").await, 1);
        assert_eq!(decisions_asked(&scene, "Toma").await, 2);
        assert!(
            narrated_to_npc(&scene.store, "Mara")
                .await
                .contains(&"Mara speaks.".to_string()),
            "Mara still perceives the narration of her own words"
        );
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn an_npc_excluded_from_narration_neither_receives_it_nor_is_asked() {
        let scene = speech_scene().await;
        let toma: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        look_and_narrate(
            &scene,
            tool_call(
                "narrate_group",
                serde_json::json!({
                    "text": "Mara hears something Toma does not.",
                    "exclude_character_ids": [toma],
                }),
            ),
            // Only Mara is told, so only Mara decides.
            quiet(1),
        )
        .await;

        assert_eq!(
            narrated_to_npc(&scene.store, "Mara").await,
            ["Mara hears something Toma does not."]
        );
        assert!(narrated_to_npc(&scene.store, "Toma").await.is_empty());
        assert_eq!(decisions_asked(&scene, "Mara").await, 1);
        assert_eq!(decisions_asked(&scene, "Toma").await, 0);
        assert!(failed_chat_turns(&scene).await.is_empty());
    }

    #[tokio::test]
    async fn a_batch_of_two_speech_calls_keeps_each_result_directly_after_the_calls() {
        let scene = speech_scene().await;
        scene.responses.lock().unwrap().extend([
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "say-a".into(),
                    name: "speak".into(),
                    arguments: serde_json::json!({"words": "One."}).to_string(),
                },
                ToolCall {
                    id: "say-b".into(),
                    name: "speak".into(),
                    arguments: serde_json::json!({"words": "Two."}).to_string(),
                },
            ])),
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": 1, "seconds": 10}),
            ),
            narrate("The first lands."),
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": 2, "seconds": 10}),
            ),
            narrate("The second lands."),
        ]);

        scene
            .game
            .player_message(scene.first.clone(), "Say two things.")
            .await
            .unwrap();

        let chat = scene.store.agent_chat(scene.first.agent_id).await.unwrap();
        let prompt_parts = scene.store.live_prompt_parts(chat).await.unwrap();
        let messages = scene
            .store
            .request_for_prompt_parts(chat.agent_id(), &prompt_parts, Sampling::default())
            .await
            .unwrap()
            .messages;
        assert_results_follow_calls(&messages);
    }

    /// Wait until the world has no NPC work left, as seen through its
    /// completed steps' notifications and the stored response collections.
    async fn wait_for_npc_work(scene: &SpeechScene) {
        wait_for_npc_work_of(&scene.game, &scene.store, &scene.first).await;
    }

    async fn wait_for_npc_work_of<B>(game: &Arc<Game<B>>, store: &Store, watcher: &PlayerAgent)
    where
        B: Backend + Send + Sync + 'static,
    {
        let mut notices = game.subscribe(watcher).await.unwrap();
        for _ in 0..400 {
            let open: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM npc_response_collection WHERE state IN ('collecting', 'selected', 'executing')",
            )
            .fetch_one(&store.pool())
            .await
            .unwrap();
            if open == 0 {
                return;
            }
            let _ =
                tokio::time::timeout(std::time::Duration::from_millis(25), notices.recv()).await;
        }
        panic!("NPC work did not finish");
    }

    fn propose(words: &str, to: &str, eagerness: u8) -> Response {
        tool_call(
            "speak",
            serde_json::json!({
                "words": words, "to": [to],
                "eagerness": eagerness,
            }),
        )
    }

    #[tokio::test]
    async fn an_npc_answers_speech_it_hears_through_its_own_agent_and_the_gm() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        scene.responses.lock().unwrap().extend([
            // The player's turn: say to Toma, the GM approves and narrates.
            tool_call(
                "speak",
                serde_json::json!({"words": "Where is the flour?", "to": ["Toma"]}),
            ),
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": 1, "seconds": 10}),
            ),
            narrate("Toma looks up."),
            // Mara, then Toma, each decide for themselves.
            tool_call("do_nothing", serde_json::json!({})),
            propose("In the hut.", &speaker, 2),
            // The GM judges Toma's response.
            approve(2),
            narrate("The hut is quiet."),
            // Mara hears Toma and has nothing to add: the talk ends.
            tool_call("do_nothing", serde_json::json!({})),
        ]);

        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        let expected = "In the hut.".to_string();
        assert!(
            heard(&scene.store, &scene.first).await.contains(&expected),
            "the player hears Toma: {:?}",
            heard(&scene.store, &scene.first).await
        );
        assert!(
            heard(&scene.store, &scene.second).await.contains(&expected),
            "so does the other player, who was not even addressed"
        );
        // Toma's own history: what it heard, its decision and result, then its words.
        assert!(
            heard_by_npc(&scene.store, "Toma").await.contains(&expected),
            "Toma keeps what it said"
        );
        let calls = scene.requests.lock().unwrap().len();
        assert_eq!(calls, 8, "the talk stops once nobody wants to add anything");
        let causes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_turn_cause")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        assert!(
            causes >= 2,
            "the follow-up turns are linked to what caused them"
        );
        let failed: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM chat_turn WHERE error IS NOT NULL")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        assert_eq!(failed, 0);
    }

    /// The scripted model responses of a player saying `words` to Toma, then the GM
    /// approving and narrating.
    fn say_to_toma(words: &str) -> Vec<Response> {
        vec![
            tool_call("speak", serde_json::json!({"words": words, "to": ["Toma"]})),
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": 1, "seconds": 10}),
            ),
            narrate("Toma looks up."),
        ]
    }

    fn do_nothing() -> Response {
        tool_call("do_nothing", serde_json::json!({}))
    }

    /// The GM approving an action as one that takes a short turn.
    fn approve(action_id: i64) -> Response {
        approve_for(action_id, 10)
    }

    /// The GM approving an action that takes `seconds`.
    fn approve_for(action_id: i64, seconds: i64) -> Response {
        tool_call(
            "approve_action",
            serde_json::json!({ "action_id": action_id, "seconds": seconds}),
        )
    }

    /// Run a player turn that Mara and Toma (in that order) then answer.
    async fn talk(scene: &SpeechScene, script: impl IntoIterator<Item = Response>) {
        scene
            .responses
            .lock()
            .unwrap()
            .extend(say_to_toma("Where is the flour?"));
        scene.responses.lock().unwrap().extend(script);
        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        wait_for_npc_work(scene).await;
    }

    fn requests_made(scene: &SpeechScene) -> usize {
        scene.requests.lock().unwrap().len()
    }

    async fn failed_chat_turns(scene: &SpeechScene) -> Vec<String> {
        sqlx::query_scalar("SELECT error FROM chat_turn WHERE error IS NOT NULL ORDER BY id")
            .fetch_all(&scene.store.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_most_eager_npc_wins_and_the_loser_reconsiders_what_it_heard() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        talk(
            &scene,
            [
                propose("Ask the miller.", &speaker, 1),
                propose("It is in the hut.", &speaker, 3),
                // Only the winner reaches the GM.
                approve(2),
                narrate("The hut is quiet."),
                // Mara heard Toma and reconsiders instead of playing her stale response.
                do_nothing(),
            ],
        )
        .await;

        let chat = heard(&scene.store, &scene.first).await;
        assert!(chat.contains(&"It is in the hut.".to_string()), "{chat:?}");
        assert!(
            !chat.iter().any(|line| line.contains("Ask the miller.")),
            "the loser's superseded proposal is never said: {chat:?}"
        );
        assert_eq!(failed_chat_turns(&scene).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn every_npc_decision_ends_with_the_question_of_whether_it_has_something_new() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        talk(
            &scene,
            [
                propose("Ask the miller.", &speaker, 1),
                propose("It is in the hut.", &speaker, 3),
                approve(2),
                narrate("The hut is quiet."),
                do_nothing(),
            ],
        )
        .await;

        let question = prompts::current().unwrap().npc.before_deciding.clone();
        let requests = scene.requests.lock().unwrap();
        let decisions: Vec<_> = requests
            .iter()
            .filter(|request| request.tools.iter().any(|tool| tool.name == "do_nothing"))
            .collect();
        assert_eq!(decisions.len(), 3, "two answers and one reconsideration");
        for decision in decisions {
            let MessageContent::Text(last) = &decision.messages.last().unwrap().content else {
                panic!("a decision ended with something other than text");
            };
            assert_eq!(*last, question);
        }
    }

    /// One player turn: a take is approved and its narration delivered, then the
    /// player's next action asks Toma to intervene. `hold` stops the player's
    /// inference that follows the delivered narration.
    /// One player turn of two takes: the first is approved and narrated, and the
    /// GM then asks Toma about the second.
    async fn take_then_a_second_take_that_asks_toma(scene: &SpeechScene, toma: i64) {
        let take = |id: &str, item: &str| ToolCall {
            id: id.into(),
            name: "take".into(),
            arguments: serde_json::json!({"item": item, "committed": false}).to_string(),
        };
        scene.responses.lock().unwrap().extend([
            response(Content::ToolCalls(vec![
                take("take-1", "flour sack"),
                take("take-2", "emergency cache"),
            ])),
            approve(1),
            narrate("You lift the flour sack."),
            intervention_check(2, &[toma]),
        ]);
    }

    #[tokio::test]
    async fn replies_to_delivered_narration_wait_for_the_turn_that_caused_it_to_end() {
        let (backend, requests) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "ready-1".into(),
                name: "ready_to_begin".into(),
                arguments: "{}".into(),
            }])),
            narrate("The hut stands silent."),
            tool_call(
                "narrate_actor_and_others",
                serde_json::json!({
                    "actor_text": "The charcoal hut is quiet.",
                    "others_text": "The Adventurer ducks inside.",
                }),
            ),
            response(Content::Text(String::new())),
            do_nothing(),
            do_nothing(),
        ]);
        let (reached, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let gate = Arc::clone(&backend.gate);
        // Request 4 is the player agent's inference after the narration was delivered.
        *gate.lock().unwrap() = Some(Gate {
            request: 4,
            reached: Arc::clone(&reached),
            release: Arc::clone(&release),
        });
        let (game, store, _db, member) = blank_opening_game(backend).await;
        let creation = store
            .begin_chat_turn(member.world_id, "complete creation")
            .await
            .unwrap();
        store
            .roll_hit_protection(&member, creation.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&member, creation.id, None)
            .await
            .unwrap();
        let _connection = game.connect(&member).await.unwrap();
        let playing = {
            let game = Arc::clone(&game);
            let member = member.clone();
            tokio::spawn(async move { game.player_message(member, "Begin play.").await })
        };
        reached.notified().await;

        // The narration is in the NPCs' histories, but nobody has been asked yet.
        let asked = |npc: &'static str| {
            let pool = store.pool();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM npc_candidate JOIN character ON character.id = npc_candidate.character_id WHERE character.name = ? AND npc_candidate.decision_agent_turn_id IS NOT NULL",
                )
                .bind(npc)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        for npc in ["Mara", "Toma"] {
            assert!(
                !narrated_to_npc(&store, npc).await.is_empty(),
                "{npc} has the narration"
            );
            assert_eq!(asked(npc).await, 0, "{npc} responded before the turn ended");
        }
        assert_eq!(requests.lock().unwrap().len(), 4);
        release.notify_one();
        playing.await.unwrap().unwrap();
        wait_for_npc_work_of(&game, &store, &member).await;
        for npc in ["Mara", "Toma"] {
            assert_eq!(asked(npc).await, 1, "{npc} is asked once the turn ends");
        }
    }

    #[tokio::test]
    async fn a_failed_check_in_a_turn_keeps_what_the_turn_already_did_and_starts_no_replies() {
        let scene = speech_scene().await;
        let toma = character_id(&scene, "Toma").await;
        take_then_a_second_take_that_asks_toma(&scene, toma).await;
        // Toma's answer to the check is malformed: eagerness outside 1 to 3.
        scene.responses.lock().unwrap().push_back(tool_call(
            "speak",
            serde_json::json!({"words": "Stop.", "eagerness": 4}),
        ));
        let _ = scene
            .game
            .player_message(scene.first.clone(), "Take everything.")
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // The check failed visibly, attributed to asking Toma.
        let errors = failed_chat_turns(&scene).await;
        assert!(
            errors.iter().any(
                |error| error.contains("whether to intervene") && error.contains("eagerness 4")
            ),
            "{errors:?}"
        );
        // What the turn had already done stays, and nothing unsuccessful follows.
        assert_eq!(
            holder_of(&scene, "flour sack").await,
            Some(scene.names[0].clone())
        );
        assert_eq!(holder_of(&scene, "emergency cache").await, None);
        assert_eq!(
            narrated_to_npc(&scene.store, "Toma").await,
            ["You lift the flour sack."]
        );
        for npc in ["Mara", "Toma"] {
            assert_eq!(
                decisions_asked(&scene, npc).await,
                0,
                "{npc} responded to a failed turn"
            );
        }
        let inferences: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM inference")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        assert_eq!(
            inferences, 5,
            "Toma's failed answer is one of the turn's inferences"
        );
        // The world still accepts input.
        scene
            .responses
            .lock()
            .unwrap()
            .extend([response(Content::Text("Hello again.".into()))]);
        scene
            .game
            .player_message(scene.second.clone(), "Hello?")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_check_inside_a_turn_spends_the_turns_own_budget() {
        let scene = speech_scene_with_limits(Limits {
            max_inferences_total: 4,
            ..Limits::default()
        })
        .await;
        let toma = character_id(&scene, "Toma").await;
        take_then_a_second_take_that_asks_toma(&scene, toma).await;
        let _ = scene
            .game
            .player_message(scene.first.clone(), "Take everything.")
            .await;

        let errors = failed_chat_turns(&scene).await;
        assert!(
            errors
                .iter()
                .any(|error| error.contains("max_inferences_total")),
            "{errors:?}"
        );
        assert_eq!(
            requests_made(&scene),
            4,
            "Toma was not given a fresh allowance"
        );
    }

    fn propose_taking(item: &str, eagerness: u8) -> Response {
        tool_call(
            "take",
            serde_json::json!({"item": item, "eagerness": eagerness}),
        )
    }

    async fn holder_of(scene: &SpeechScene, item: &str) -> Option<String> {
        sqlx::query_scalar(
            "SELECT character.name FROM item_character              JOIN item ON item.id = item_character.item_id              JOIN character ON character.id = item_character.character_id              WHERE item.name = ?",
        )
        .bind(item)
        .fetch_optional(&scene.store.pool())
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn an_npc_may_take_an_item_through_the_gm_like_a_player() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        talk(
            &scene,
            [
                propose_taking("flour sack", 3),
                propose("Leave it.", &speaker, 1),
                // Only the winner reaches the GM.
                approve(2),
                narrate("Mara snatches up the flour sack."),
                do_nothing(),
            ],
        )
        .await;

        assert_eq!(
            holder_of(&scene, "flour sack").await.as_deref(),
            Some("Mara")
        );
        // What Mara now carries is part of what she and the GM are shown.
        let mara = character_id(&scene, "Mara").await;
        let carried =
            |items: &[crate::store::SceneItem]| items.iter().any(|item| item.name == "flour sack");
        assert!(carried(
            &scene.store.npc_scene(mara).await.unwrap().inventory
        ));
        let chat: i64 =
            sqlx::query_scalar("SELECT chat_id FROM interaction_group WHERE world_id = ? LIMIT 1")
                .bind(scene.first.world_id)
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        let gm_scene = scene
            .store
            .gm_scene(scene.first.world_id, chat)
            .await
            .unwrap();
        let gm_view = gm_scene
            .characters
            .iter()
            .find(|character| character.id == mara)
            .unwrap();
        assert!(carried(&gm_view.inventory), "the GM sees what Mara carries");
        let chat = heard(&scene.store, &scene.first).await;
        assert!(
            !chat.iter().any(|line| line.contains("Leave it.")),
            "the loser's reply is never said: {chat:?}"
        );
        assert_eq!(failed_chat_turns(&scene).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_eagerness_tie_between_an_action_and_speech_has_one_winner() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        talk(
            &scene,
            [
                propose_taking("flour sack", 2),
                propose("Leave it.", &speaker, 2),
                approve(2),
                narrate("One of them acts first."),
                do_nothing(),
            ],
        )
        .await;

        let most_selected_together: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(winners), 0) FROM (SELECT COUNT(*) AS winners \
             FROM npc_candidate WHERE selected = 1 GROUP BY collection_id)",
        )
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        assert_eq!(
            most_selected_together, 1,
            "an action tied with speech is not done together with it"
        );
        assert_eq!(failed_chat_turns(&scene).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn tied_responses_are_approved_one_at_a_time_before_anyone_reconsiders() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        talk(
            &scene,
            [
                propose("Ask the miller.", &speaker, 2),
                propose("It is in the hut.", &speaker, 2),
                approve(2),
                narrate("Mara speaks over Toma."),
                tool_call(
                    "approve_speech",
                    serde_json::json!({"action_id": 3, "prefix": "(Together)"}),
                ),
                narrate("Toma speaks over Mara."),
                // Only now does each hear the other's reply, and have nothing to add.
                do_nothing(),
                do_nothing(),
            ],
        )
        .await;

        let chat = heard(&scene.store, &scene.first).await;
        assert!(chat.contains(&"Ask the miller.".to_string()));
        assert!(chat.contains(&"(Together) It is in the hut.".to_string()));
        let utterances: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM speech JOIN action ON action.id = speech.action_id WHERE action.chat_turn_id > 3",
        )
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        assert_eq!(utterances, 2, "each reply is its own utterance");
        // Each approval was a separate GM turn that knew the replies overlapped,
        // and each reconsideration came after both were said.
        let requests = scene.requests.lock().unwrap();
        // The tied responses were composed at the same moment: neither NPC's
        // first decision shows the other's response, and both saw the same
        // history after their own role and situation.
        let decisions: Vec<_> = requests
            .iter()
            .filter(|request| request.tools.iter().any(|tool| tool.name == "do_nothing"))
            .take(2)
            .collect();
        assert_eq!(decisions.len(), 2);
        assert!(
            decisions[0].messages.len() > 1,
            "the decision has heard history"
        );
        assert_eq!(
            decisions[0].messages[1..],
            decisions[1].messages[1..],
            "both NPCs decide against the same heard history"
        );
        for decision in &decisions {
            assert!(
                !format!("{:?}", decision.messages).contains("It is in the hut."),
                "a first decision already showed another NPC's response"
            );
        }
        let gm_requests = requests
            .iter()
            .filter(|request| {
                request
                    .messages
                    .iter()
                    .any(|message| match &message.content {
                        MessageContent::Text(text) => text.contains("composed at the same moment"),
                        _ => false,
                    })
            })
            .count();
        assert_eq!(
            gm_requests, 4,
            "two GM turns, each with a tool and a narration request"
        );
        assert_eq!(requests.len(), 11);
    }

    /// The scripted answers of a talk where Toma responds and Mara has nothing to
    /// add, after the player's own turn.
    fn toma_replies_then_the_talk_ends(speaker: &str) -> Vec<Response> {
        let mut script = say_to_toma("Where is the flour?");
        script.extend([
            do_nothing(),
            propose("In the hut.", speaker, 2),
            approve(2),
            narrate("The hut is quiet."),
            do_nothing(),
        ]);
        script
    }

    /// Prints what each agent's request is made of, from the requests the
    /// production path sent in one player turn and the NPC responds to it
    /// (plans/llm-context-size.md). Run with `--ignored --nocapture`.
    #[tokio::test]
    #[ignore = "prints a measurement table; run with --nocapture"]
    async fn context_size_by_agent_and_part() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        scene
            .responses
            .lock()
            .unwrap()
            .extend(toma_replies_then_the_talk_ends(&speaker));
        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        println!("request  agent    tools  system  history   total (characters)");
        for (number, request) in scene.requests.lock().unwrap().iter().enumerate() {
            let opening = request
                .messages
                .iter()
                .find_map(|message| match &message.content {
                    MessageContent::Text(text) if message.role == Role::System => {
                        Some(text.as_str())
                    }
                    _ => None,
                });
            let agent = if request
                .tools
                .iter()
                .any(|tool| tool.name == "approve_action")
            {
                "GM"
            } else if opening.is_some_and(|text| text.contains("alongside others")) {
                "NPC"
            } else {
                "player"
            };
            let tools = serde_json::to_string(&request.tools).unwrap().len();
            let (system, history): (Vec<_>, Vec<_>) = request
                .messages
                .iter()
                .partition(|message| message.role == Role::System);
            let (system, history) = (
                serde_json::to_string(&system).unwrap().len(),
                serde_json::to_string(&history).unwrap().len(),
            );
            println!(
                "{:>7}  {agent:<6} {tools:>6} {system:>7} {history:>8} {:>7}",
                number + 1,
                tools + system + history
            );
        }
    }

    /// The scenario the product offers is edited on its own; the tests use a
    /// fixed copy (`testdata/hut_scenario.json`), so this checks the real one.
    #[tokio::test]
    async fn the_checked_in_bread_thief_scenario_installs_and_exports_unchanged() {
        let (backend, _requests) = ScriptedBackend::recording([]);
        let (_game, store, _db, first, _second) = two_player_bread_thief_game(backend).await;
        let owner = store
            .find_or_create_user("scenario-check@example.test", "Scenario check")
            .await
            .unwrap();
        let scenario = Scenario::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scenarios/bread_thief.json"
        ))
        .unwrap();
        let installed = store.install_scenario(&owner, &scenario).await.unwrap();
        assert_ne!(installed.world_id, first.world_id);
        assert_eq!(
            store.export_scenario(installed.world_id).await.unwrap(),
            scenario
        );
    }

    #[tokio::test]
    async fn a_raised_hand_stops_the_next_npc_step_and_never_mind_continues_it() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        let (reached, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        // Request 5 is the first NPC's decision, after the player's own three.
        *scene.gate.lock().unwrap() = Some(Gate {
            request: 4,
            reached: Arc::clone(&reached),
            release: Arc::clone(&release),
        });
        scene
            .responses
            .lock()
            .unwrap()
            .extend(toma_replies_then_the_talk_ends(&speaker));
        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        reached.notified().await;

        scene.game.interrupt(&scene.first).await.unwrap();
        assert!(scene.game.hand_raised(&scene.first).await.unwrap());
        release.notify_one();

        // The decision in flight finishes; nothing else starts.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(requests_made(&scene), 4);
        scene.game.never_mind(&scene.first).unwrap();
        assert!(!scene.game.hand_raised(&scene.first).await.unwrap());
        wait_for_npc_work(&scene).await;
        assert!(
            heard(&scene.store, &scene.first)
                .await
                .contains(&"In the hut.".to_string())
        );
        assert_eq!(requests_made(&scene), 8);
    }

    #[tokio::test]
    async fn sending_lowers_the_hand_and_npc_work_follows_the_input() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        scene
            .responses
            .lock()
            .unwrap()
            .extend(toma_replies_then_the_talk_ends(&speaker));
        scene.game.interrupt(&scene.first).await.unwrap();
        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        // No Never mind: sending was enough.
        wait_for_npc_work(&scene).await;
        assert!(
            heard(&scene.store, &scene.first)
                .await
                .contains(&"In the hut.".to_string())
        );
        assert!(!scene.game.hand_raised(&scene.first).await.unwrap());
    }

    #[tokio::test]
    async fn another_players_message_leaves_a_raised_hand_up_and_the_replies_wait_for_it() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        scene
            .responses
            .lock()
            .unwrap()
            .extend(toma_replies_then_the_talk_ends(&speaker));
        scene.game.interrupt(&scene.first).await.unwrap();

        scene
            .game
            .player_message(scene.second.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();

        // The first player can still finish typing: the hand stays up and the
        // NPCs start nothing until it comes down.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(scene.game.hand_raised(&scene.first).await.unwrap());
        assert_eq!(
            requests_made(&scene),
            3,
            "no NPC work started with the hand up"
        );
        scene.game.never_mind(&scene.first).unwrap();
        wait_for_npc_work(&scene).await;
        assert!(
            heard(&scene.store, &scene.second)
                .await
                .contains(&"In the hut.".to_string())
        );
    }

    #[tokio::test]
    async fn a_queued_message_runs_once_even_if_nobody_waits_for_it() {
        let scene = speech_scene().await;
        scene
            .responses
            .lock()
            .unwrap()
            .push_back(response(Content::Text("Hello.".into())));

        // The caller, for instance a browser connection, goes away at once.
        drop(
            scene
                .game
                .queue_player_message(scene.first.clone(), "Sent and forgotten.")
                .await
                .unwrap(),
        );

        let mut finished = 0;
        for _ in 0..200 {
            finished = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM chat_turn                  WHERE trigger = 'player message' AND finished_at IS NOT NULL",
            )
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
            if finished > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(finished, 1, "the queued turn did not run");
        let sent = scene
            .store
            .player_chat(&scene.first)
            .await
            .unwrap()
            .into_iter()
            .filter(|entry| entry.text == "Sent and forgotten.")
            .count();
        assert_eq!(sent, 1, "the message was stored once");
        assert_eq!(failed_chat_turns(&scene).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn never_mind_without_a_raised_hand_changes_nothing() {
        let scene = speech_scene().await;
        let mut changes = scene.game.hands_changed(&scene.first).unwrap();
        changes.mark_unchanged();
        scene.game.never_mind(&scene.first).unwrap();
        assert!(!changes.has_changed().unwrap(), "nothing was lowered");
        assert!(!scene.game.hand_raised(&scene.first).await.unwrap());
    }

    #[tokio::test]
    async fn an_interrupt_during_the_players_own_turn_holds_the_replies_that_follow() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        let (reached, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        // Request 2 is the GM judging the player's own speech.
        *scene.gate.lock().unwrap() = Some(Gate {
            request: 2,
            reached: Arc::clone(&reached),
            release: Arc::clone(&release),
        });
        scene
            .responses
            .lock()
            .unwrap()
            .extend(toma_replies_then_the_talk_ends(&speaker));
        let speaking = {
            let game = Arc::clone(&scene.game);
            let member = scene.first.clone();
            tokio::spawn(async move { game.player_message(member, "Ask Toma.").await })
        };
        reached.notified().await;

        // Accepted at once. The turn is not cancelled and runs to its end.
        scene.game.interrupt(&scene.first).await.unwrap();
        assert!(scene.game.hand_raised(&scene.first).await.unwrap());
        release.notify_one();
        speaking.await.unwrap().unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            requests_made(&scene),
            3,
            "no NPC work started with the hand up"
        );
        scene.game.never_mind(&scene.first).unwrap();
        wait_for_npc_work(&scene).await;
    }

    #[tokio::test]
    async fn a_hand_comes_down_when_its_player_disconnects_and_others_stay_up() {
        let scene = speech_scene().await;
        let first = scene.game.connect(&scene.first).await.unwrap();
        let _second = scene.game.connect(&scene.second).await.unwrap();
        scene.game.interrupt(&scene.first).await.unwrap();
        scene.game.interrupt(&scene.second).await.unwrap();
        assert!(scene.game.hand_raised(&scene.first).await.unwrap());

        scene.game.disconnect(&scene.first, first).await.unwrap();
        assert!(!scene.game.hand_raised(&scene.first).await.unwrap());
        assert!(scene.game.hand_raised(&scene.second).await.unwrap());
    }

    /// One interaction group's raised hand must not stop another interaction group's NPCs, even when the
    /// held interaction group's collection is the older one.
    #[tokio::test]
    async fn a_raised_hand_does_not_hold_back_another_interaction_group() {
        let scene = speech_scene().await;
        let id_of = |name: &'static str| {
            let pool = scene.store.pool();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT id FROM character WHERE name = ?")
                    .bind(name)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        let toma = id_of("Toma").await;
        let outside_speaker = scene.names[0].clone();
        let (reached, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        // The interaction group splits: first with Mara outside, second with Toma inside.
        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "move", "description": "the room"}),
            ),
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve".into(),
                    name: "approve_move".into(),
                    arguments: serde_json::json!({"action_id": 1, "position": "by the door", "seconds": 10}).to_string(),
                },
                ToolCall {
                    id: "split".into(),
                    name: "split_group".into(),
                    arguments: serde_json::json!({
                        "character_ids": [scene.second.character_id, toma], "current_group_name": "outside the hut", "new_group_name": "inside the hut" })
                    .to_string(),
                },
            ])),
            narrate("The group parts."),
            narrate("You arrive inside."),
        ]);
        scene
            .game
            .player_message(scene.second.clone(), "Look around.")
            .await
            .unwrap();
        let before = requests_made(&scene);

        // Inside, the second player speaks to Toma, whose decision is held in flight.
        // Request numbers continue from the split turn.
        *scene.gate.lock().unwrap() = Some(Gate {
            request: before + 4,
            reached: Arc::clone(&reached),
            release: Arc::clone(&release),
        });
        scene.responses.lock().unwrap().extend([
            tool_call(
                "speak",
                serde_json::json!({"words": "Where is the flour?", "to": ["Toma"]}),
            ),
            approve(2),
            narrate("Toma looks up."),
            // Toma decides (held in flight below), and has nothing to say.
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.second.clone(), "Ask Toma.")
            .await
            .unwrap();
        reached.notified().await;
        // While that decision runs, the inside player raises a hand, and the
        // outside player speaks to Mara (queued behind the running step).
        scene.game.interrupt(&scene.second).await.unwrap();
        scene.responses.lock().unwrap().extend([
            tool_call(
                "speak",
                serde_json::json!({"words": "Where is the flour?", "to": ["Mara"]}),
            ),
            approve(3),
            narrate("Mara looks up."),
            // Mara, outside, answers; nobody else is left to react.
            propose("It is in the hut.", &outside_speaker, 2),
            approve(4),
            narrate("Mara speaks."),
        ]);
        let asking = {
            let game = Arc::clone(&scene.game);
            let member = scene.first.clone();
            tokio::spawn(async move { game.player_message(member, "Ask Mara.").await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        release.notify_one();
        asking.await.unwrap().unwrap();

        // The outside interaction group's NPC answers although the older inside collection waits.
        let mut answered = false;
        for _ in 0..200 {
            if heard(&scene.store, &scene.first)
                .await
                .iter()
                .any(|line| line.contains("It is in the hut."))
            {
                answered = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let collections: Vec<(i64, i64, String)> = sqlx::query_as(
            "SELECT id, interaction_group_id, state FROM npc_response_collection ORDER BY id",
        )
        .fetch_all(&scene.store.pool())
        .await
        .unwrap();
        assert!(
            answered,
            "the held group stopped the other group's NPCs; requests {} collections {collections:?} first heard {:?} failed {:?}",
            requests_made(&scene),
            heard(&scene.store, &scene.first).await,
            failed_chat_turns(&scene).await
        );
        assert!(scene.game.hand_raised(&scene.second).await.unwrap());
        scene.game.never_mind(&scene.second).unwrap();
        wait_for_npc_work(&scene).await;
    }

    #[tokio::test]
    async fn a_clean_stop_between_tied_responses_resumes_with_only_the_remaining_one() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        let (reached, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        // Request 7 is the GM narrating Mara's approved response.
        *scene.gate.lock().unwrap() = Some(Gate {
            request: 7,
            reached: Arc::clone(&reached),
            release: Arc::clone(&release),
        });
        scene
            .responses
            .lock()
            .unwrap()
            .extend(say_to_toma("Where is the flour?"));
        scene.responses.lock().unwrap().extend([
            propose("Ask the miller.", &speaker, 2),
            propose("It is in the hut.", &speaker, 2),
            approve(2),
            narrate("Mara speaks."),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        reached.notified().await;
        let stopping_game = Arc::clone(&scene.game);
        let shutdown = tokio::spawn(async move { stopping_game.shutdown().await });
        let mut stopping = scene.game.stopping.subscribe();
        world::stopped(&mut stopping).await;
        release.notify_one();
        shutdown.await.unwrap().unwrap();

        let (executed, state): (i64, String) = sqlx::query_as(
            "SELECT COUNT(execution_chat_turn_id), (SELECT state FROM npc_response_collection WHERE state <> 'superseded' ORDER BY id LIMIT 1)              FROM npc_candidate WHERE selected = 1",
        )
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        assert_eq!((executed, state.as_str()), (1, "selected"));
        assert_eq!(requests_made(&scene), 7, "no step started while stopping");

        // A new process picks up the remaining reply and nothing is replayed.
        scene.store.close_interrupted_turns().await.unwrap();
        let (backend, requests) = ScriptedBackend::recording([
            approve(3),
            narrate("Toma speaks."),
            do_nothing(),
            do_nothing(),
        ]);
        let limits = Limits::default();
        let restarted = Game::new(
            scene.store.clone(),
            World::load(&scene.store).await.unwrap(),
            InferenceScheduler::new(backend, limits)
                .unwrap()
                .foreground(),
            limits,
            "scripted".into(),
            Sampling {
                temperature: 0.0,
                ..Default::default()
            },
        );
        for _ in 0..400 {
            let open: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM npc_response_collection WHERE state IN ('collecting', 'selected', 'executing')",
            )
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
            if open == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(requests.lock().unwrap().len(), 4);
        let chat = heard(&scene.store, &scene.first).await;
        assert_eq!(
            chat.iter()
                .filter(
                    |line| line.contains("Ask the miller.") || line.contains("It is in the hut.")
                )
                .count(),
            2,
            "{chat:?}"
        );
        let failed: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM npc_discussion WHERE state = 'failed'")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        assert_eq!(failed, 0, "the restart did not fail the discussion");
        drop(restarted);
    }

    #[tokio::test]
    async fn human_input_between_tied_responses_replaces_the_unsaid_one() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        let (reached, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        // Request 7 is the GM narrating Mara's approved response.
        *scene.gate.lock().unwrap() = Some(Gate {
            request: 7,
            reached: Arc::clone(&reached),
            release: Arc::clone(&release),
        });
        scene
            .responses
            .lock()
            .unwrap()
            .extend(say_to_toma("Where is the flour?"));
        scene.responses.lock().unwrap().extend([
            propose("Ask the miller.", &speaker, 2),
            propose("It is in the hut.", &speaker, 2),
            approve(2),
            narrate("Mara speaks."),
            // The other player interrupts before Toma's response is taken to the GM.
            tool_call("speak", serde_json::json!({"words": "Hold on."})),
            approve(3),
            narrate("The room stills."),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        reached.notified().await;
        let interrupting = {
            let game = Arc::clone(&scene.game);
            let member = scene.second.clone();
            tokio::spawn(async move { game.player_message(member, "Interrupt.").await })
        };
        // Let the interruption reach the world queue before the step ends.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        release.notify_one();
        interrupting.await.unwrap().unwrap();
        wait_for_npc_work(&scene).await;

        let chat = heard(&scene.store, &scene.first).await;
        assert!(chat.iter().any(|line| line.contains("Ask the miller.")));
        assert!(chat.iter().any(|line| line.contains("Hold on.")));
        assert!(
            !chat.iter().any(|line| line.contains("It is in the hut.")),
            "the reply composed before the interruption was not said: {chat:?}"
        );
        assert_eq!(failed_chat_turns(&scene).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn tied_whispers_to_different_people_stay_private_to_their_listeners() {
        let scene = speech_scene().await;
        let [first_name, second_name] = scene.names.clone();
        talk(
            &scene,
            [
                tool_call(
                    "speak",
                    serde_json::json!({"private": true, "words": "Mara whispers: trust me.", "to": [first_name], "eagerness": 2}),
                ),
                tool_call(
                    "speak",
                    serde_json::json!({"private": true, "words": "Toma whispers: not him.", "to": [second_name], "eagerness": 2}),
                ),
                approve(2),
                narrate("Mara leans toward the first adventurer."),
                approve(3),
                narrate("Toma leans toward the second adventurer."),
            ],
        )
        .await;

        for (player, own, other) in [
            (&scene.first, "trust me", "not him"),
            (&scene.second, "not him", "trust me"),
        ] {
            let seen: Vec<String> = scene
                .store
                .player_chat(player)
                .await
                .unwrap()
                .into_iter()
                .filter(|entry| matches!(entry.role, Role::Speech | Role::Narration))
                .map(|entry| entry.text)
                .collect();
            assert!(seen.iter().any(|text| text.contains(own)), "{seen:?}");
            assert!(
                !seen.iter().any(|text| text.contains(other)),
                "a private whisper reached a bystander: {seen:?}"
            );
        }
        // Narration of one whisper does not reach the other's listener.
        let second_chat = scene.store.player_chat(&scene.second).await.unwrap();
        assert!(
            !second_chat
                .iter()
                .any(|entry| entry.text.contains("Mara leans")),
            "{second_chat:?}"
        );
        assert_eq!(failed_chat_turns(&scene).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn narration_of_a_rejected_whisper_reaches_only_its_speaker() {
        let scene = speech_scene().await;
        // Narration reaches connected players only.
        let _first = scene.game.connect(&scene.first).await.unwrap();
        let _second = scene.game.connect(&scene.second).await.unwrap();
        scene.responses.lock().unwrap().extend([
            tool_call(
                "speak",
                serde_json::json!({"private": true, "words": "The key is under the stone.", "to": ["Toma"]}),
            ),
            tool_call(
                "reject_action",
                serde_json::json!({"action_id": 1, "reason": "Toma cannot hear over the noise."}),
            ),
            narrate("You whisper about the key under the stone, but Toma cannot hear you."),
        ]);
        scene
            .game
            .player_message(
                scene.first.clone(),
                "Whisper the key's hiding place to Toma.",
            )
            .await
            .unwrap();

        let texts = |chat: Vec<crate::store::PlayerChatEntry>| {
            chat.into_iter()
                .filter(|entry| entry.role == Role::Narration)
                .map(|entry| entry.text)
                .collect::<Vec<_>>()
        };
        let speaker = texts(scene.store.player_chat(&scene.first).await.unwrap());
        assert!(
            speaker.iter().any(|text| text.contains("under the stone")),
            "the speaker is told what happened: {speaker:?}"
        );
        let bystander = texts(scene.store.player_chat(&scene.second).await.unwrap());
        assert!(
            bystander.is_empty(),
            "a rejected whisper's words must not reach a bystander: {bystander:?}"
        );
    }

    #[tokio::test]
    async fn a_new_character_arriving_changes_what_npcs_see_of_the_scene() {
        let scene = speech_scene().await;
        let interaction_group: i64 =
            sqlx::query_scalar("SELECT id FROM interaction_group WHERE retired_at IS NULL LIMIT 1")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        let revision = |store: Store| async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT scene_revision FROM interaction_group WHERE id = ?",
            )
            .bind(interaction_group)
            .fetch_one(&store.pool())
            .await
            .unwrap()
        };
        let before = revision(scene.store.clone()).await;

        scene
            .store
            .create_player_character(scene.first.user_id, scene.first.world_id)
            .await
            .unwrap();

        assert_eq!(revision(scene.store.clone()).await, before + 1);
    }

    #[tokio::test]
    async fn developer_mode_links_an_npc_response_to_the_speech_that_caused_it() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        talk(
            &scene,
            [
                do_nothing(),
                propose("In the hut.", &speaker, 2),
                approve(2),
                narrate("The hut is quiet."),
                do_nothing(),
            ],
        )
        .await;
        let owner = scene.first.user_id;
        let world = scene.first.world_id;
        scene
            .store
            .set_developer_mode(owner, world, true)
            .await
            .unwrap();

        let root: i64 =
            sqlx::query_scalar("SELECT id FROM chat_turn WHERE trigger = 'player message'")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        let trigger_of = |id: i64| {
            let pool = scene.store.pool();
            async move {
                sqlx::query_scalar::<_, String>("SELECT trigger FROM chat_turn WHERE id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        // A decision is caused by the human speech; the spoken reply by the
        // decision that proposed it.
        for (trigger, cause_trigger) in [
            ("npc response", "player message"),
            ("npc speech", "npc response"),
        ] {
            let reply: i64 = sqlx::query_scalar(
                "SELECT id FROM chat_turn WHERE trigger = ? ORDER BY id LIMIT 1",
            )
            .bind(trigger)
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
            let inspection = scene
                .store
                .chat_turn_inspection(owner, world, reply)
                .await
                .unwrap();
            assert!(
                !inspection.caused_by.is_empty(),
                "{trigger} {reply} has a cause"
            );
            for cause in &inspection.caused_by {
                assert_eq!(trigger_of(*cause).await, cause_trigger);
            }
            if trigger == "npc speech" {
                // Opening the reply shows the decision that proposed it.
                for cause in &inspection.caused_by {
                    assert!(
                        inspection
                            .nodes
                            .iter()
                            .any(|node| node.inference.chat_turn_id == Some(*cause)),
                        "the speech turn includes the NPC's decision from turn {cause}"
                    );
                }
            }
        }
        let human = scene
            .store
            .chat_turn_inspection(owner, world, root)
            .await
            .unwrap();
        assert!(human.caused_by.is_empty());
    }

    #[tokio::test]
    async fn splitting_the_interaction_group_drops_replies_chosen_for_the_old_one() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        let (reached, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        *scene.gate.lock().unwrap() = Some(Gate {
            request: 7,
            reached: Arc::clone(&reached),
            release: Arc::clone(&release),
        });
        let id_of = |name: &'static str| {
            let pool = scene.store.pool();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT id FROM character WHERE name = ?")
                    .bind(name)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        let toma = id_of("Toma").await;
        scene
            .responses
            .lock()
            .unwrap()
            .extend(say_to_toma("Where is the flour?"));
        scene.responses.lock().unwrap().extend([
            propose("Ask the miller.", &speaker, 2),
            propose("It is in the hut.", &speaker, 2),
            approve(2),
            narrate("Mara speaks."),
            // While Toma's chosen response waits, the other player splits the interaction group.
            tool_call(
                "attempt",
                serde_json::json!({"kind": "move", "description": "the room"}),
            ),
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve".into(),
                    name: "approve_move".into(),
                    arguments: serde_json::json!({"action_id": 3, "position": "by the door", "seconds": 10}).to_string(),
                },
                ToolCall {
                    id: "split".into(),
                    name: "split_group".into(),
                    arguments: serde_json::json!({
                        "character_ids": [scene.second.character_id, toma], "current_group_name": "outside the hut", "new_group_name": "inside the hut" })
                    .to_string(),
                },
            ])),
            narrate("The group parts."),
            narrate("You arrive inside."),
            // Mara hears the departure, and Toma, with the other player, the arrival.
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        reached.notified().await;
        let splitting = {
            let game = Arc::clone(&scene.game);
            let member = scene.second.clone();
            tokio::spawn(async move { game.player_message(member, "Look around.").await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        release.notify_one();
        splitting.await.unwrap().unwrap();
        wait_for_npc_work(&scene).await;

        let chat = heard(&scene.store, &scene.first).await;
        assert!(
            !chat.iter().any(|line| line.contains("It is in the hut.")),
            "a reply chosen for the group that no longer exists was said: {chat:?}"
        );
        let open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM npc_response_collection WHERE state IN ('collecting', 'selected', 'executing')",
        )
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        assert_eq!(open, 0);
        assert_eq!(failed_chat_turns(&scene).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_player_who_loses_access_between_tied_responses_does_not_hear_the_second() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        // A guest who has joined the interaction group, and will be removed from the world.
        let owner = scene.first.user_id;
        let world = scene.first.world_id;
        let invitation = scene
            .store
            .create_invitation(owner, world, Some(1))
            .await
            .unwrap();
        let guest_user = scene
            .store
            .find_or_create_user("guest@example.test", "Guest")
            .await
            .unwrap();
        let guest = scene
            .store
            .accept_invitation(&guest_user, &invitation.token)
            .await
            .unwrap();
        let (reached, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        *scene.gate.lock().unwrap() = Some(Gate {
            request: 7,
            reached: Arc::clone(&reached),
            release: Arc::clone(&release),
        });
        scene
            .responses
            .lock()
            .unwrap()
            .extend(say_to_toma("Where is the flour?"));
        scene.responses.lock().unwrap().extend([
            propose("Ask the miller.", &speaker, 2),
            propose("It is in the hut.", &speaker, 2),
            approve(2),
            narrate("Mara speaks."),
            approve(3),
            narrate("Toma speaks."),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        reached.notified().await;
        scene
            .store
            .remove_member(owner, world, guest_user.id)
            .await
            .unwrap();
        release.notify_one();
        wait_for_npc_work(&scene).await;

        let first = heard(&scene.store, &scene.first).await;
        assert!(
            first.contains(&"It is in the hut.".to_string()),
            "{first:?}"
        );
        let heard_by_guest = |speaker: &'static str| {
            let pool = scene.store.pool();
            let agent_id = guest.agent_id;
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM message                      JOIN history_entry ON history_entry.id = message.id                      JOIN agent_history ON agent_history.chat_id = history_entry.chat_id                      WHERE agent_history.agent_id = ? AND message.action_id IN                            (SELECT action_id FROM speech WHERE speaker_name = ?)",
                )
                .bind(agent_id)
                .bind(speaker)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        assert_eq!(
            heard_by_guest("Mara").await,
            1,
            "the guest heard the first reply"
        );
        assert_eq!(
            heard_by_guest("Toma").await,
            0,
            "the removed guest was given the second reply"
        );
        assert_eq!(failed_chat_turns(&scene).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn merging_interaction_groups_drops_replies_chosen_for_the_interaction_group_that_no_longer_exists()
     {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        let call = |name: &str, arguments: serde_json::Value| ToolCall {
            id: name.into(),
            name: name.into(),
            arguments: arguments.to_string(),
        };
        // The second player parts from everyone else.
        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "move", "description": "the room"}),
            ),
            response(Content::ToolCalls(vec![
                call("approve_move", serde_json::json!({"action_id": 1, "position": "by the door", "seconds": 10})),
                call(
                    "split_group",
                    serde_json::json!({
                        "character_ids": [scene.second.character_id], "current_group_name": "outside the hut", "new_group_name": "inside the hut" }),
                ),
            ])),
            narrate("The group parts."),
            narrate("You arrive inside."),
            // Mara and Toma, left in the hut, hear the narration.
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Look around.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;
        let interaction_groups: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM interaction_group WHERE retired_at IS NULL ORDER BY id",
        )
        .fetch_all(&scene.store.pool())
        .await
        .unwrap();
        assert_eq!(interaction_groups.len(), 2);

        // Tied replies in the hut; between them the other player merges the interaction groups.
        let (reached, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        // Three requests for the speech turn, two decisions, then the GM turn
        // approving and narrating Mara's response.
        let held = scene.requests.lock().unwrap().len() + 7;
        *scene.gate.lock().unwrap() = Some(Gate {
            request: held,
            reached: Arc::clone(&reached),
            release: Arc::clone(&release),
        });
        scene.responses.lock().unwrap().extend([
            tool_call(
                "speak",
                serde_json::json!({"words": "Where is the flour?", "to": ["Toma"]}),
            ),
            approve(2),
            narrate("Toma looks up."),
            propose("Ask the miller.", &speaker, 2),
            propose("It is in the hut.", &speaker, 2),
            approve(3),
            narrate("Mara speaks."),
            tool_call(
                "attempt",
                serde_json::json!({"kind": "move", "description": "the yard"}),
            ),
            response(Content::ToolCalls(vec![
                call(
                    "approve_move",
                    serde_json::json!({"action_id": 4, "position": "by the door", "seconds": 10}),
                ),
                call(
                    "move_to_group",
                    serde_json::json!({
                        "character_ids": [scene.second.character_id],
                        "group_id": interaction_groups[0],
                        "current_group_name": "the yard",
                        "joined_group_name": "everyone at the hut",
                    }),
                ),
            ])),
            narrate("They come together."),
            narrate("The player arrives."),
            // Mara and Toma hear the narration.
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        reached.notified().await;
        let merging = {
            let game = Arc::clone(&scene.game);
            let member = scene.second.clone();
            tokio::spawn(async move { game.player_message(member, "Look outside.").await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        release.notify_one();
        merging.await.unwrap().unwrap();
        wait_for_npc_work(&scene).await;

        let chat = heard(&scene.store, &scene.first).await;
        assert!(chat.contains(&"Ask the miller.".to_string()), "{chat:?}");
        assert!(
            !chat.iter().any(|line| line.contains("It is in the hut.")),
            "a reply chosen for the group that no longer exists was said: {chat:?}"
        );
        assert_eq!(failed_chat_turns(&scene).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_discussion_interrupted_during_an_approval_fails_visibly_and_never_replays() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        scene.hang_when_empty.store(true, Ordering::SeqCst);
        scene
            .responses
            .lock()
            .unwrap()
            .extend(say_to_toma("Where is the flour?"));
        scene.responses.lock().unwrap().extend([
            propose("Ask the miller.", &speaker, 2),
            propose("It is in the hut.", &speaker, 2),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        // Four turn requests and two decisions, then the GM is asked to approve.
        for _ in 0..200 {
            if scene.requests.lock().unwrap().len() > 6 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(requests_made(&scene), 6, "the approval is in flight");

        scene.store.close_interrupted_turns().await.unwrap();

        let (state, pending): (String, i64) = sqlx::query_as(
            "SELECT (SELECT state FROM npc_discussion), (SELECT COUNT(*) FROM pending_action)",
        )
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        assert_eq!(state, "failed");
        assert_eq!(
            pending, 0,
            "the interrupted approval leaves nothing to approve later"
        );
        assert!(
            scene
                .store
                .next_npc_step(scene.first.world_id, &[])
                .await
                .unwrap()
                .is_none(),
            "an interrupted step is never replayed"
        );
        let spoken = heard(&scene.store, &scene.first).await;
        assert!(
            !spoken.iter().any(|line| line.contains("Ask the miller.")),
            "an unapproved reply was said: {spoken:?}"
        );
        let shown = scene.store.player_chat(&scene.first).await.unwrap();
        assert!(shown.iter().any(|entry| entry.role == Role::System));
    }

    #[tokio::test]
    async fn speech_in_one_interaction_group_gives_the_other_interaction_group_no_opportunity() {
        let scene = speech_scene().await;
        let id_of = |name: &'static str| {
            let pool = scene.store.pool();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT id FROM character WHERE name = ?")
                    .bind(name)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        let toma = id_of("Toma").await;
        // Split first: the first player stays with Mara, the second with Toma.
        scene.responses.lock().unwrap().extend([
            tool_call(
                "attempt",
                serde_json::json!({"kind": "move", "description": "the room"}),
            ),
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve".into(),
                    name: "approve_move".into(),
                    arguments: serde_json::json!({"action_id": 1, "position": "by the door", "seconds": 10}).to_string(),
                },
                ToolCall {
                    id: "split".into(),
                    name: "split_group".into(),
                    arguments: serde_json::json!({
                        "character_ids": [scene.second.character_id, toma], "current_group_name": "outside the hut", "new_group_name": "inside the hut" })
                    .to_string(),
                },
            ])),
            narrate("The group parts."),
            narrate("You arrive inside."),
            // Mara hears the departure and Toma the arrival.
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Look around.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;
        // Speaking to Mara outside gives only Mara an opportunity.
        scene.responses.lock().unwrap().extend([
            tool_call(
                "speak",
                serde_json::json!({"words": "Is Toma well?", "to": ["Mara"]}),
            ),
            approve(2),
            narrate("Mara listens."),
            do_nothing(),
        ]);
        let before = scene.requests.lock().unwrap().len();
        scene
            .game
            .player_message(scene.first.clone(), "Ask Mara about Toma.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        assert_eq!(
            scene.requests.lock().unwrap().len() - before,
            4,
            "the player, two GM calls and one decision, only Mara's"
        );
        let toma_heard = heard_by_npc(&scene.store, "Toma").await;
        assert!(toma_heard.is_empty(), "{toma_heard:?}");
        assert_eq!(failed_chat_turns(&scene).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_rejected_gm_request_is_compacted_and_the_turn_continues_with_valid_history() {
        // The cut between summarised and raw messages can fall anywhere,
        // including between a tool call and its result.
        for keep_raw_messages in [1, 2, 4, 7] {
            overflowing_gm_history_recovers(keep_raw_messages).await;
        }
    }

    async fn overflowing_gm_history_recovers(keep_raw_messages: usize) {
        let (backend, requests) = ScriptedBackend::recording([]);
        let responses = Arc::clone(&backend.responses);
        let fixed_context = Arc::clone(&backend.fixed_context);
        let limits = Limits {
            keep_raw_messages,
            ..Limits::default()
        };
        let (game, store, _db, first, _second) =
            two_player_bread_thief_game_with_limits(backend, limits).await;
        // Sized so the third action overflows with the GM packet as it is; change the packet and this
        // moves with it (5400 before the interaction group description was dropped).
        fixed_context.max_chars.store(5310, Ordering::SeqCst);

        let narration =
            "The words hang in the smoky air of the hut while everyone waits. ".repeat(8);
        let mut gm_chat = 0;
        for index in 0..8 {
            let chat_turn = store
                .begin_chat_turn(first.world_id, "capacity scenario")
                .await
                .unwrap();
            let arguments =
                serde_json::json!({"words": format!("Line {index}."), "to": ["Toma"]}).to_string();
            let requesting = crate::store::record_tool_call_for_test(
                &store,
                store.agent_chat(first.agent_id).await.unwrap(),
                Some(chat_turn.id),
                &format!("say-{index}"),
                "speak",
                &arguments,
            )
            .await;
            let pending = store
                .create_pending_action(
                    &store.player_actor(&first).await.unwrap(),
                    chat_turn.id,
                    requesting,
                    "speak",
                    &arguments,
                )
                .await
                .unwrap();
            gm_chat = pending.gm_chat_id;
            responses.lock().unwrap().extend([
                tool_call(
                    "approve_action",
                    serde_json::json!({"action_id": pending.id, "seconds": 10}),
                ),
                narrate(&narration),
            ]);
            // Recovery that stops making progress loops forever; fail instead.
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                game.arbitrate(
                    pending,
                    Budget::new(limits),
                    CallContext::root(Some(chat_turn.id)),
                    None,
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("action {index} did not finish: recovery made no progress"))
            .unwrap_or_else(|error| panic!("action {index} did not resolve: {error:#}"));
        }

        assert!(
            fixed_context.rejections.load(Ordering::SeqCst) >= 1,
            "the scenario must overflow the context at least once"
        );
        let summary = store.latest_summary_for_chat(gm_chat).await.unwrap();
        assert!(
            summary.is_some_and(|summary| summary.reason == "capacity_recovery"),
            "the overflow was recovered by compaction"
        );
        // The compaction names the request that did not fit as its cause.
        let cause_error: Option<String> = sqlx::query_scalar(
            "SELECT cause.error FROM summary              JOIN inference ON inference.id = summary.inference_id              JOIN agent_turn ON agent_turn.id = inference.agent_turn_id              JOIN inference AS cause ON cause.id = agent_turn.cause_inference_id              WHERE summary.reason = 'capacity_recovery' ORDER BY summary.id DESC LIMIT 1",
        )
        .fetch_optional(&store.pool())
        .await
        .unwrap()
        .flatten();
        assert!(
            cause_error.is_some_and(|error| error.contains("fixed context capacity")),
            "the summary does not point at the rejected request"
        );
        // Every request the GM sent, accepted or not, kept each tool result
        // after the call that produced it.
        for request in requests.lock().unwrap().iter() {
            let mut open_calls: Vec<String> = Vec::new();
            for message in &request.messages {
                match &message.content {
                    MessageContent::ToolCalls(calls) => {
                        open_calls = calls.iter().map(|call| call.id.clone()).collect();
                    }
                    MessageContent::ToolResult { tool_call_id, .. } => {
                        assert!(
                            open_calls.contains(tool_call_id),
                            "a tool result lost its call: {tool_call_id} in {:?}",
                            request.messages
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    #[tokio::test]
    async fn when_every_npc_stays_silent_the_gm_is_never_asked() {
        let scene = speech_scene().await;
        talk(&scene, [do_nothing(), do_nothing()]).await;

        assert_eq!(
            scene.requests.lock().unwrap().len(),
            5,
            "four turn inferences plus one decision for each NPC, nothing more"
        );
        assert_eq!(failed_chat_turns(&scene).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_malformed_decision_fails_the_discussion_visibly_and_play_continues() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        talk(
            &scene,
            [
                do_nothing(),
                // Eagerness outside 1 to 3.
                tool_call(
                    "speak",
                    serde_json::json!({
                        "words": "Hi.", "to": [speaker],
                        "eagerness": 4,
                    }),
                ),
            ],
        )
        .await;

        let errors = failed_chat_turns(&scene).await;
        assert!(
            errors.iter().any(|error| error.contains("eagerness 4")),
            "{errors:?}"
        );
        let shown: Vec<String> = scene
            .store
            .player_chat(&scene.first)
            .await
            .unwrap()
            .into_iter()
            .filter(|entry| entry.role == Role::System)
            .map(|entry| entry.text)
            .collect();
        assert!(
            shown.iter().any(|text| text.contains("eagerness 4")),
            "the player is shown the failure where they spoke: {shown:?}"
        );
        // No further model work followed, and the world still accepts input.
        assert_eq!(scene.requests.lock().unwrap().len(), 5);
        scene
            .responses
            .lock()
            .unwrap()
            .extend([response(Content::Text("Hello again.".into()))]);
        scene
            .game
            .player_message(scene.second.clone(), "Hello?")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_failure_is_shown_after_what_happened_before_it_not_under_its_trigger() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        talk(
            &scene,
            [
                do_nothing(),
                propose("It is in the hut.", &speaker, 2),
                approve(2),
                narrate("Toma answers."),
                // The other NPC then reconsiders, and its answer is malformed.
                tool_call(
                    "speak",
                    serde_json::json!({"words": "Hm.", "to": [speaker], "eagerness": 4}),
                ),
            ],
        )
        .await;

        let chat = scene.store.player_chat(&scene.first).await.unwrap();
        let position = |wanted: &dyn Fn(&crate::store::PlayerChatEntry) -> bool| {
            chat.iter().position(wanted).expect("entry is in the chat")
        };
        let said = position(&|entry| entry.text.contains("It is in the hut."));
        let failed = position(&|entry| entry.role == Role::System);
        assert!(
            failed > said,
            "the error follows the reply it came after: {chat:?}"
        );
        // Resuming from the last message still brings the error, once.
        let later = scene
            .store
            .player_chat_after(&scene.first, Some(chat[said].id - 1))
            .await
            .unwrap();
        assert_eq!(
            later
                .iter()
                .filter(|entry| entry.role == Role::System)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn only_approved_replies_are_published_and_a_rejection_is_final() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        talk(
            &scene,
            [
                propose("Ask the miller.", &speaker, 2),
                propose("It is in the hut.", &speaker, 2),
                tool_call(
                    "reject_action",
                    serde_json::json!({"action_id": 2, "reason": "Mara is gagged."}),
                ),
                narrate("Mara strains against the gag."),
                approve(3),
                narrate("Only Toma speaks."),
                // Mara reconsiders after hearing Toma.
                do_nothing(),
            ],
        )
        .await;

        let chat = heard(&scene.store, &scene.first).await;
        assert!(chat.iter().any(|line| line.contains("It is in the hut.")));
        assert!(
            !chat.iter().any(|line| line.contains("Ask the miller.")),
            "a rejected reply publishes nothing and is not retried: {chat:?}"
        );
    }

    #[tokio::test]
    async fn approving_a_different_action_is_returned_to_the_gm_and_nothing_is_published() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        talk(
            &scene,
            [
                do_nothing(),
                propose("It is in the hut.", &speaker, 2),
                // Not the presented action.
                approve(99),
                approve(2),
                narrate("Toma answers."),
                do_nothing(),
            ],
        )
        .await;

        let refused = scene.requests.lock().unwrap().iter().any(|request| {
            tool_results(request)
                .iter()
                .any(|result| result.contains("was presented action 2"))
        });
        assert!(refused, "the GM saw why its first approval was refused");
        let chat = heard(&scene.store, &scene.first).await;
        assert_eq!(
            chat.iter()
                .filter(|line| line.contains("It is in the hut."))
                .count(),
            1,
            "the reply was published once: {chat:?}"
        );
    }

    #[tokio::test]
    async fn a_whisper_gives_only_its_listeners_an_opportunity() {
        let scene = speech_scene().await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "speak",
                serde_json::json!({"private": true, "words": "Keep this quiet.", "to": ["Toma"]}),
            ),
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": 1, "seconds": 10}),
            ),
            narrate("Toma leans in."),
            // Only Toma heard it, so only Toma decides.
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Whisper to Toma.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        assert_eq!(scene.requests.lock().unwrap().len(), 4);
        let candidates: i64 =
            sqlx::query_scalar("SELECT COUNT(DISTINCT character_id) FROM npc_candidate")
                .fetch_one(&scene.store.pool())
                .await
                .unwrap();
        assert_eq!(candidates, 1, "Mara did not hear it and is not asked");
    }

    #[tokio::test]
    async fn speech_nobody_among_the_npcs_heard_starts_no_discussion() {
        let scene = speech_scene().await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "speak",
                serde_json::json!({"private": true, "words": "Psst.", "to": [scene.names[1]]}),
            ),
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": 1, "seconds": 10}),
            ),
            narrate("A quiet word."),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Whisper to the other player.")
            .await
            .unwrap();

        let collections: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM npc_response_collection")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        assert_eq!(collections, 0);
        assert_eq!(scene.requests.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn new_human_speech_supersedes_unanswered_work_and_is_answered_together() {
        let scene = speech_scene().await;
        let (first_name, second_name) = (scene.names[0].clone(), scene.names[1].clone());
        // Both players speak before any NPC runs: events queue ahead of NPC steps.
        scene
            .responses
            .lock()
            .unwrap()
            .extend(say_to_toma("First point."));
        scene.responses.lock().unwrap().extend([
            tool_call(
                "speak",
                serde_json::json!({"words": "Second point.", "to": ["Toma"]}),
            ),
            tool_call(
                "approve_action",
                serde_json::json!({"action_id": 2, "seconds": 10}),
            ),
            narrate("Toma listens."),
            // One decision each for Mara and Toma, about both things said.
            do_nothing(),
            propose("Fine, I will answer.", &first_name, 1),
            approve(3),
            narrate("Toma answers."),
            do_nothing(),
        ]);
        let first = {
            let game = Arc::clone(&scene.game);
            let member = scene.first.clone();
            tokio::spawn(async move { game.player_message(member, "Point one.").await })
        };
        let second = {
            let game = Arc::clone(&scene.game);
            let member = scene.second.clone();
            tokio::spawn(async move { game.player_message(member, "Point two.").await })
        };
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        wait_for_npc_work(&scene).await;

        let _ = second_name;
        let decisions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM npc_candidate WHERE decision_agent_turn_id IS NOT NULL",
        )
        .fetch_one(&scene.store.pool())
        .await
        .unwrap();
        // Mara and Toma decided once about both points, then Mara once more
        // after hearing Toma: not a decision per point per NPC.
        assert_eq!(decisions, 3, "stale work was superseded, not played");
        assert!(
            heard(&scene.store, &scene.second)
                .await
                .iter()
                .any(|line| line.contains("Fine, I will answer."))
        );
        assert_eq!(failed_chat_turns(&scene).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_exhausted_budget_fails_the_discussion_without_a_fresh_allowance() {
        let scene = speech_scene_with_limits(Limits {
            max_inferences_total: 5,
            ..Limits::default()
        })
        .await;
        let speaker = scene.names[0].clone();
        talk(
            &scene,
            [
                propose("Ask the miller.", &speaker, 2),
                propose("It is in the hut.", &speaker, 2),
                // The GM's judging would be the sixth inference.
            ],
        )
        .await;

        let errors = failed_chat_turns(&scene).await;
        assert!(
            errors
                .iter()
                .any(|error| error.contains("max_inferences_total")),
            "the limit is reported to the players: {errors:?}"
        );
        assert!(
            !heard(&scene.store, &scene.first)
                .await
                .iter()
                .any(|line| line.contains("Ask the miller.") || line.contains("It is in the hut.")),
            "no dropped-then-replayed reply"
        );
    }

    #[tokio::test]
    async fn a_discussion_interrupted_mid_decision_fails_visibly_on_restart() {
        let scene = speech_scene().await;
        scene.hang_when_empty.store(true, Ordering::SeqCst);
        // The player's turn completes; the first NPC decision never returns.
        scene
            .responses
            .lock()
            .unwrap()
            .extend(say_to_toma("Where is the flour?"));
        scene
            .game
            .player_message(scene.first.clone(), "Ask Toma about the flour.")
            .await
            .unwrap();
        for _ in 0..200 {
            if scene.requests.lock().unwrap().len() > 4 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(
            scene.requests.lock().unwrap().len(),
            4,
            "a decision is in flight"
        );

        scene.store.close_interrupted_turns().await.unwrap();

        let state: String = sqlx::query_scalar("SELECT state FROM npc_discussion")
            .fetch_one(&scene.store.pool())
            .await
            .unwrap();
        assert_eq!(state, "failed");
        assert!(
            scene
                .store
                .next_npc_step(scene.first.world_id, &[])
                .await
                .unwrap()
                .is_none(),
            "an interrupted step is never replayed"
        );
        let shown = scene.store.player_chat(&scene.first).await.unwrap();
        assert!(
            shown.iter().any(|entry| entry.role == Role::System),
            "the player is told the conversation was interrupted"
        );
    }

    #[tokio::test]
    async fn heard_speech_keeps_its_speaker_name_after_a_rename() {
        let scene = speech_scene().await;
        scene
            .speak(
                tool_call("speak", serde_json::json!({"words": "Good morning."})),
                serde_json::json!({"action_id": 1}),
            )
            .await;

        sqlx::query("UPDATE character SET name = 'Someone Else' WHERE id = ?")
            .bind(scene.first.character_id)
            .execute(&scene.store.pool())
            .await
            .unwrap();

        assert_eq!(
            heard(&scene.store, &scene.second).await,
            ["Good morning.".to_string()]
        );
        // The chat carries who said it as structure, under the name used then.
        let speakers: Vec<_> = scene
            .store
            .player_chat(&scene.second)
            .await
            .unwrap()
            .into_iter()
            .filter(|entry| entry.role == Role::Speech)
            .map(|entry| entry.speaker)
            .collect();
        assert_eq!(speakers, [Some(scene.names[0].clone())]);
    }

    #[tokio::test]
    async fn an_npc_is_shown_authored_speech_with_its_speaker_as_structure() {
        let scene = speech_scene().await;
        let speaker = scene.names[0].clone();
        talk(&scene, [do_nothing(), do_nothing()]).await;

        // Toma's decision request holds the player's words as authored, with
        // the source alongside, though the words name nobody.
        let requests = scene.requests.lock().unwrap();
        let heard = requests
            .iter()
            .flat_map(|request| &request.messages)
            .find_map(|message| match &message.content {
                MessageContent::Speech(speech) => Some(speech.clone()),
                _ => None,
            })
            .expect("an NPC was shown the speech");
        assert_eq!(heard.text, "Where is the flour?");
        assert_eq!(heard.speaker, speaker);
        assert_eq!(heard.addressee, None);
        assert_eq!(heard.kind, "say");
    }

    #[tokio::test]
    async fn speech_recorded_before_authored_text_keeps_its_fixed_wording() {
        let scene = speech_scene().await;
        scene
            .speak(
                tool_call(
                    "speak",
                    serde_json::json!({"words": "Good morning.", "to": ["Toma"]}),
                ),
                serde_json::json!({"action_id": 1}),
            )
            .await;
        // Older records stored who was addressed; new speech does not.
        sqlx::query(
            "UPDATE speech SET text_format = 'legacy', addressed_name = 'Toma', \
             addressed_character_id = (SELECT id FROM character WHERE name = 'Toma')",
        )
        .execute(&scene.store.pool())
        .await
        .unwrap();

        let expected = format!("{} says to Toma: Good morning.", scene.names[0]);
        assert_eq!(
            heard(&scene.store, &scene.second).await,
            std::slice::from_ref(&expected)
        );
        assert_eq!(heard_by_npc(&scene.store, "Toma").await, [expected]);
    }

    #[tokio::test]
    async fn speech_to_someone_who_is_not_here_is_refused_before_anything_is_submitted() {
        let scene = speech_scene().await;
        scene.responses.lock().unwrap().extend([
            tool_call(
                "speak",
                serde_json::json!({"private": true, "words": "Psst.", "to": ["Nobody"]}),
            ),
            response(Content::Text("Nobody answers.".into())),
        ]);

        let actions_before = scene.store.action_counts().await.unwrap();

        scene
            .game
            .player_message(scene.first.clone(), "Whisper to nobody.")
            .await
            .unwrap();

        let refusal = tool_results(&scene.requests.lock().unwrap()[1])
            .pop()
            .unwrap();
        assert!(
            refusal.contains("Nobody") && refusal.contains("is not in this group"),
            "{refusal}"
        );
        assert!(heard(&scene.store, &scene.second).await.is_empty());
        assert_eq!(
            scene.store.action_counts().await.unwrap(),
            actions_before,
            "nothing was submitted for the GM"
        );
    }

    #[tokio::test]
    async fn shutdown_does_not_start_presence_narration() {
        let (backend, started, release, requests) = DelayedBackend::new();
        let (game, _store, _db, first, second) = two_player_bread_thief_game(backend).await;
        let active_game = Arc::clone(&game);
        let active_member = first.clone();
        let active = tokio::spawn(async move {
            active_game
                .player_message(active_member, "Describe the scene.")
                .await
        });
        started.notified().await;
        // Arrival narration is due, but the worker is busy with the active turn.
        let _first_connection = game.connect(&first).await.unwrap();
        let _second_connection = game.connect(&second).await.unwrap();

        let stopping_game = Arc::clone(&game);
        let shutdown = tokio::spawn(async move { stopping_game.shutdown().await });
        release.notify_one();
        active.await.unwrap().unwrap();
        shutdown.await.unwrap().unwrap();
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "only the accepted turn may use the model while stopping"
        );
    }

    #[tokio::test]
    async fn interaction_group_changes_preserve_presence_and_wake_existing_viewers() {
        // Mara and Toma decide about the arrival they are told of.
        let (backend, _) =
            ScriptedBackend::recording([narrate("Both arrive."), do_nothing(), do_nothing()]);
        let responses = Arc::clone(&backend.responses);
        let (game, store, _db, first, second) =
            two_player_bread_thief_game_with_deadline(backend, 3600).await;
        let first_connection = game.connect(&first).await.unwrap();
        let second_connection = game.connect(&second).await.unwrap();
        deliver_presence_deadline(&game, &store, &first).await;
        wait_for_npc_work_of(&game, &store, &first).await;
        game.disconnect(&second, second_connection).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        game.connect(&second).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        let original = store
            .character_interaction_group_id(first.character_id)
            .await
            .unwrap();
        let before = store.presence_narration(original).await.unwrap();
        assert_eq!(
            before.last_announced_character_ids,
            [first.character_id, second.character_id]
        );
        assert!(before.due_at.is_some());
        let mut old_subscription = game.subscribe(&second).await.unwrap();
        let toma: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        responses.lock().unwrap().extend([
            response(Content::ToolCalls(vec![ToolCall {
                id: "look-1".into(),
                name: "attempt".into(),
                arguments: r#"{"kind":"move","description":"room"}"#.into(),
            }])),
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve-1".into(),
                    name: "approve_move".into(),
                    arguments: r#"{"action_id":1,"position":"by the door","seconds":10}"#.into(),
                },
                ToolCall {
                    id: "split-1".into(),
                    name: "split_group".into(),
                    arguments: serde_json::json!({
                        "character_ids": [toma], "current_group_name": "outside the hut", "new_group_name": "inside the hut" })
                    .to_string(),
                },
            ])),
            narrate("Split narration."),
            narrate("Toma is inside."),
            response(Content::Text("Done.".into())),
            // Mara, with the players, hears the narration, and Toma the arrival.
            do_nothing(),
            do_nothing(),
        ]);
        game.player_message(first.clone(), "Look and split.")
            .await
            .unwrap();
        wait_for_npc_work_of(&game, &store, &first).await;
        let players = store
            .character_interaction_group_id(second.character_id)
            .await
            .unwrap();
        let alone = store.character_interaction_group_id(toma).await.unwrap();
        let split_state = store.presence_narration(players).await.unwrap();
        let split_preserved =
            split_state.last_announced_character_ids == before.last_announced_character_ids;
        let split_deadline = split_state.due_at.is_some();
        let split_stored = store
            .player_chat(&second)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.text == "Split narration.");
        let split_live = old_subscription.try_recv().is_ok();
        let mut split_subscription = game.subscribe(&second).await.unwrap();
        assert_eq!(split_state.due_at, before.due_at);
        assert!(
            store
                .consume_presence_deadline(original, before.generation)
                .await
                .unwrap()
                .is_none()
        );
        let alone_state = store.presence_narration(alone).await.unwrap();
        assert!(alone_state.waiting_for_return);
        store
            .schedule_presence_deadline(alone, 1800, alone_state.generation)
            .await
            .unwrap();
        let earliest = store.presence_narration(alone).await.unwrap().due_at;
        let players_members = store
            .interaction_group_character_ids(players)
            .await
            .unwrap();
        responses.lock().unwrap().extend([
            response(Content::ToolCalls(vec![ToolCall {
                id: "look-2".into(),
                name: "attempt".into(),
                arguments: r#"{"kind":"move","description":"room"}"#.into(),
            }])),
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve-2".into(),
                    name: "approve_move".into(),
                    arguments: r#"{"action_id":2,"position":"by the door","seconds":10}"#.into(),
                },
                ToolCall {
                    id: "merge-1".into(),
                    name: "move_to_group".into(),
                    arguments: serde_json::json!({
                        "character_ids": players_members,
                        "group_id": alone,
                        "current_group_name": "the players",
                        "joined_group_name": "reunited",
                    })
                    .to_string(),
                },
            ])),
            narrate("Merge narration."),
            narrate("You arrive together."),
            response(Content::Text("Done.".into())),
            // Mara and Toma hear the narration.
            do_nothing(),
            do_nothing(),
        ]);
        store.end_turn(first.character_id).await.unwrap();
        game.player_message(first.clone(), "Look and merge.")
            .await
            .unwrap();
        wait_for_npc_work_of(&game, &store, &first).await;
        let merged = store
            .character_interaction_group_id(second.character_id)
            .await
            .unwrap();
        let merge_state = store.presence_narration(merged).await.unwrap();
        let merge_preserved =
            merge_state.last_announced_character_ids == before.last_announced_character_ids;
        let merge_deadline = merge_state.due_at.is_some();
        assert_eq!(merge_state.due_at, earliest);
        let merge_stored = store
            .player_chat(&second)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.text == "You arrive together.");
        let merge_live = split_subscription.try_recv().is_ok();
        game.disconnect(&first, first_connection).await.unwrap();
        assert!(
            split_stored && merge_stored,
            "real narration must have reached the passive player's durable chat"
        );
        assert!(
            split_preserved
                && split_deadline
                && merge_preserved
                && merge_deadline
                && split_live
                && merge_live,
            "topology changes must preserve presence and wake existing passive viewers"
        );
    }

    #[tokio::test]
    async fn narration_failure_rolls_back_every_recipient() {
        let (backend, _) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "look-1".into(),
                name: "attempt".into(),
                arguments: r#"{"kind":"look","description":"room"}"#.into(),
            }])),
            response(Content::ToolCalls(vec![ToolCall {
                id: "approve-1".into(),
                name: "approve_action".into(),
                arguments: r#"{"action_id":1,"seconds":10}"#.into(),
            }])),
            narrate("Atomic delivery probe."),
        ]);
        let (game, store, _db, first, second) =
            two_player_bread_thief_game_with_deadline(backend, 3600).await;
        game.connect(&first).await.unwrap();
        game.connect(&second).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        let chat = store.agent_chat(second.agent_id).await.unwrap();
        // Deliberate write-fault injection, not fixture seeding or a product workaround.
        let trigger = format!(
            "CREATE TRIGGER review_fail_recipient BEFORE INSERT ON message WHEN NEW.role = '\"Narration\"' AND (SELECT chat_id FROM history_entry WHERE id = NEW.id) = {} BEGIN SELECT RAISE(ABORT, 'review recipient failure'); END",
            chat.chat_id()
        );
        sqlx::query(&trigger).execute(&store.pool()).await.unwrap();
        let (actions_before, pending_before) = store.action_counts().await.unwrap();
        let result = game.player_message(first.clone(), "Look.").await;
        let error = result.expect_err("fault injection must reach the real delivery path");
        assert!(format!("{error:#}").contains("review recipient failure"));
        let first_has = store
            .player_chat(&first)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.text == "Atomic delivery probe.");
        let second_has = store
            .player_chat(&second)
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.text == "Atomic delivery probe.");
        assert!(
            !first_has && !second_has,
            "failed delivery must roll back all recipient references"
        );
        assert_eq!(
            store.action_counts().await.unwrap(),
            (actions_before + 1, pending_before)
        );
        let recorded: i64 = sqlx::query_scalar("SELECT count(*) FROM inference JOIN recorded_content ON recorded_content.id = inference.output WHERE recorded_content.body LIKE '%Atomic delivery probe.%'")
            .fetch_one(&store.pool()).await.unwrap();
        assert_eq!(
            recorded, 1,
            "delivery rollback must retain the generated model result"
        );
    }

    async fn two_player_bread_thief_game<B>(
        backend: B,
    ) -> (
        Arc<Game<B>>,
        Store,
        crate::store::TestDatabase,
        PlayerAgent,
        PlayerAgent,
    )
    where
        B: Backend + Send + Sync + 'static,
    {
        two_player_bread_thief_game_with_deadline(backend, 0).await
    }

    async fn two_player_bread_thief_game_with_deadline<B>(
        backend: B,
        presence_departure_seconds: u64,
    ) -> (
        Arc<Game<B>>,
        Store,
        crate::store::TestDatabase,
        PlayerAgent,
        PlayerAgent,
    )
    where
        B: Backend + Send + Sync + 'static,
    {
        two_player_bread_thief_game_with_limits(
            backend,
            Limits {
                presence_departure_seconds,
                ..Limits::default()
            },
        )
        .await
    }

    async fn two_player_bread_thief_game_with_limits<B>(
        backend: B,
        limits: Limits,
    ) -> (
        Arc<Game<B>>,
        Store,
        crate::store::TestDatabase,
        PlayerAgent,
        PlayerAgent,
    )
    where
        B: Backend + Send + Sync + 'static,
    {
        two_player_bread_thief_game_with_rules(backend, limits, GameSettings::default()).await
    }

    async fn two_player_bread_thief_game_with_rules<B>(
        backend: B,
        limits: Limits,
        rules: GameSettings,
    ) -> (
        Arc<Game<B>>,
        Store,
        crate::store::TestDatabase,
        PlayerAgent,
        PlayerAgent,
    )
    where
        B: Backend + Send + Sync + 'static,
    {
        let greedy = Sampling {
            temperature: 0.0,
            ..Default::default()
        };
        two_player_bread_thief_game_with_sampling(backend, limits, rules, greedy).await
    }

    /// The two-player game with the given sampling. Real-model scenarios pass the
    /// device model's, so the agents are sampled as in production; scripted ones
    /// use `two_player_bread_thief_game_with_rules`, which is greedy.
    async fn two_player_bread_thief_game_with_sampling<B>(
        backend: B,
        limits: Limits,
        rules: GameSettings,
        sampling: Sampling,
    ) -> (
        Arc<Game<B>>,
        Store,
        crate::store::TestDatabase,
        PlayerAgent,
        PlayerAgent,
    )
    where
        B: Backend + Send + Sync + 'static,
    {
        let scenario = Scenario::hut();
        two_player_game_in(scenario, backend, limits, rules, sampling).await
    }

    /// The two-player game in the given scenario.
    async fn two_player_game_in<B>(
        scenario: Scenario,
        backend: B,
        limits: Limits,
        rules: GameSettings,
        sampling: Sampling,
    ) -> (
        Arc<Game<B>>,
        Store,
        crate::store::TestDatabase,
        PlayerAgent,
        PlayerAgent,
    )
    where
        B: Backend + Send + Sync + 'static,
    {
        let db = crate::store::TestDatabase::new("presence-test");
        let store = Store::open(db.path()).await.unwrap();
        let owner = store
            .find_or_create_user("warden@example.test", "Warden")
            .await
            .unwrap();
        let installed = store.install_scenario(&owner, &scenario).await.unwrap();
        let companion = store
            .create_player_character(owner.id, installed.world_id)
            .await
            .unwrap();
        // Presence narration only applies after character creation. Prepare
        // both players through the real creation records so these tests model
        // playable characters rather than silently exercising the unready
        // guard.
        for player in [&installed.member, &companion] {
            let creation = store
                .begin_chat_turn(installed.world_id, "presence test character creation")
                .await
                .unwrap();
            store
                .roll_hit_protection(player, creation.id, None)
                .await
                .unwrap();
            store
                .roll_attributes(player, creation.id, None)
                .await
                .unwrap();
            store
                .ready_to_begin(player, creation.id, None)
                .await
                .unwrap();
        }
        set_npc_ready_times(&store, NPCS_PARKED).await;
        let scheduler = InferenceScheduler::new(backend, limits).unwrap();
        let game = Game::with_rules(
            store.clone(),
            World::load(&store).await.unwrap(),
            scheduler.foreground(),
            limits,
            "scripted".into(),
            sampling,
            rules,
        );
        (game, store, db, installed.member, companion)
    }

    async fn let_presence_handlers_run<B: Backend + Send + Sync + 'static>(
        game: &Game<B>,
        member: &PlayerAgent,
    ) {
        let (reply, completed) = oneshot::channel();
        game.world(member.world_id)
            .unwrap()
            .sender
            .send(WorldEvent::FinalResponse(reply))
            .await
            .unwrap();
        completed.await.unwrap();
    }

    /// Deliver a scheduled deadline deterministically through the same world
    /// queue as production, without sleeping through a departure window.
    async fn deliver_presence_deadline<B: Backend + Send + Sync + 'static>(
        game: &Game<B>,
        store: &Store,
        member: &PlayerAgent,
    ) {
        let_presence_handlers_run(game, member).await;
        let interaction_group_id = store
            .character_interaction_group_id(member.character_id)
            .await
            .unwrap();
        let narration = store
            .presence_narration(interaction_group_id)
            .await
            .unwrap();
        assert!(
            narration.due_at.is_some(),
            "the transition must schedule a deadline"
        );
        game.world(member.world_id)
            .unwrap()
            .sender
            .send(WorldEvent::PresenceDeadline {
                interaction_group_id,
                generation: narration.generation,
            })
            .await
            .unwrap();
        let_presence_handlers_run(game, member).await;
    }

    #[tokio::test]
    async fn first_arrival_after_an_empty_period_narrates_after_its_deadline() {
        let (backend, recorded_requests) =
            ScriptedBackend::recording([narrate("Someone arrives.")]);
        let (game, _store, _db, first, _second) = two_player_bread_thief_game(backend).await;

        // The interaction group has never been announced online before: this is "first
        // arrival after an empty period," which is delayed behind the
        // departure deadline (here, zero seconds), not immediate.
        let _first_connection = game.connect(&first).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        assert_eq!(recorded_requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn restart_recovers_connections_and_durable_windows() {
        for returning in 0..=2 {
            // Mara and Toma decide about each narration they are told of.
            let (backend, requests) = ScriptedBackend::recording([
                narrate("Both arrive."),
                do_nothing(),
                do_nothing(),
                narrate("One returns, one remains away."),
                do_nothing(),
                do_nothing(),
            ]);
            let (game, store, db, first, second) =
                two_player_bread_thief_game_with_deadline(backend, 3600).await;
            let connection = game.connect(&first).await.unwrap();
            game.connect(&second).await.unwrap();
            deliver_presence_deadline(&game, &store, &first).await;
            wait_for_npc_work_of(&game, &store, &first).await;
            game.disconnect(&first, connection).await.unwrap();
            let_presence_handlers_run(&game, &first).await;
            let interaction_group = store
                .character_interaction_group_id(first.character_id)
                .await
                .unwrap();
            let departing = store.presence_narration(interaction_group).await.unwrap();
            store
                .schedule_presence_deadline(interaction_group, 30, departing.generation)
                .await
                .unwrap();
            let before = store.presence_narration(interaction_group).await.unwrap();
            let backend = game.backend.clone();
            let closed = game.world(first.world_id).unwrap().sender.clone();
            drop(game);
            closed.closed().await;
            drop(store);
            let store = Store::open(db.path()).await.unwrap();
            store.recover_presence().await.unwrap();
            assert!(
                store
                    .party_presence(first.character_id)
                    .await
                    .unwrap()
                    .iter()
                    .all(|member| !member.online)
            );
            let recovered = store.presence_narration(interaction_group).await.unwrap();
            assert_eq!(
                recovered.last_announced_character_ids,
                before.last_announced_character_ids
            );
            assert_eq!(recovered.due_at, before.due_at);
            assert!(recovered.waiting_for_return);
            assert!(
                store
                    .next_presence_deadline(first.world_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .2
                    > 0
            );
            if returning == 0 {
                store
                    .schedule_presence_deadline(interaction_group, -1, recovered.generation)
                    .await
                    .unwrap();
            }
            let game = Game::new(
                store.clone(),
                World::load(&store).await.unwrap(),
                backend,
                Limits {
                    presence_departure_seconds: 3600,
                    ..Default::default()
                },
                "scripted".into(),
                Sampling::default(),
            );
            if returning > 0 {
                game.connect(&first).await.unwrap();
            }
            if returning == 2 {
                game.connect(&second).await.unwrap();
            }
            let_presence_handlers_run(&game, &first).await;
            if returning > 0 {
                assert!(
                    store
                        .next_presence_deadline(first.world_id)
                        .await
                        .unwrap()
                        .unwrap()
                        .2
                        > 30,
                    "the first real return starts a full new window"
                );
            }
            assert_eq!(
                gm_requests(&requests),
                1,
                "future windows wait; empty expired windows make no model call"
            );
            if returning > 0 {
                deliver_presence_deadline(&game, &store, &first).await;
                wait_for_npc_work_of(&game, &store, &first).await;
            }
            let settled = store.presence_narration(interaction_group).await.unwrap();
            assert!(settled.due_at.is_none());
            assert_eq!(settled.waiting_for_return, returning == 0);
            assert_eq!(gm_requests(&requests), if returning == 1 { 2 } else { 1 });
            // A consumed generation cannot deliver a second narration.
            game.handle_presence_deadline(interaction_group, recovered.generation)
                .await
                .unwrap();
            assert_eq!(gm_requests(&requests), if returning == 1 { 2 } else { 1 });
        }
    }

    #[tokio::test]
    async fn failed_presence_delivery_preserves_snapshot_and_reports_once() {
        let (backend, requests) = ScriptedBackend::recording([narrate("Undelivered arrival.")]);
        let (game, store, _db, first, second) =
            two_player_bread_thief_game_with_deadline(backend, 3600).await;
        // Joins the interaction group before the failure, so it is a member who perceived it.
        let viewer = store
            .find_or_create_user("presence-viewer@example.test", "Viewer")
            .await
            .unwrap();
        let invitation = store
            .create_invitation(first.user_id, first.world_id, None)
            .await
            .unwrap();
        let viewer = store
            .accept_invitation(&viewer, &invitation.token)
            .await
            .unwrap();
        game.connect(&first).await.unwrap();
        game.connect(&second).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        let interaction_group = store
            .character_interaction_group_id(first.character_id)
            .await
            .unwrap();
        let before = store.presence_narration(interaction_group).await.unwrap();
        let chat = store.agent_chat(second.agent_id).await.unwrap();
        let trigger = format!(
            "CREATE TRIGGER fail_presence_delivery BEFORE INSERT ON message WHEN NEW.role = '\"Narration\"' AND (SELECT chat_id FROM history_entry WHERE id = NEW.id) = {} BEGIN SELECT RAISE(ABORT, 'presence recipient failure'); END",
            chat.chat_id()
        );
        sqlx::query(&trigger).execute(&store.pool()).await.unwrap();
        let mut notices = game.subscribe(&first).await.unwrap();
        deliver_presence_deadline(&game, &store, &first).await;
        let after = store.presence_narration(interaction_group).await.unwrap();
        assert_eq!(
            after.last_announced_character_ids,
            before.last_announced_character_ids
        );
        assert!(after.due_at.is_none());
        for member in [&first, &second] {
            assert!(
                !store
                    .player_chat(member)
                    .await
                    .unwrap()
                    .iter()
                    .any(|entry| entry.text == "Undelivered arrival.")
            );
        }
        let ChatChange::Failed { chat_turn_id } = notices.try_recv().unwrap() else {
            panic!("failed delivery must not announce successful entries")
        };
        assert!(
            game.player_chat_error(&first, chat_turn_id)
                .await
                .unwrap()
                .unwrap()
                .text
                .contains("presence recipient failure")
        );
        let mut foreign = first.clone();
        foreign.world_id += 1;
        assert!(
            game.player_chat_error(&foreign, chat_turn_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            game.player_chat_error(&viewer, chat_turn_id)
                .await
                .unwrap()
                .is_some()
        );
        store
            .remove_member(first.user_id, first.world_id, viewer.user_id)
            .await
            .unwrap();
        assert!(
            game.player_chat_error(&viewer, chat_turn_id)
                .await
                .unwrap()
                .is_none(),
            "a live ban revokes recorded failure access"
        );
        let_presence_handlers_run(&game, &first).await;
        assert_eq!(
            requests.lock().unwrap().len(),
            1,
            "delivery failure must not rerun inference"
        );
        assert!(matches!(
            notices.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn arrival_into_an_already_announced_occupied_interaction_group_narrates_immediately() {
        let (backend, recorded_requests) = ScriptedBackend::recording([
            narrate("Someone arrives."),
            narrate("Someone else arrives."),
        ]);
        let (game, _store, _db, first, second) = two_player_bread_thief_game(backend).await;

        let _first_connection = game.connect(&first).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        assert_eq!(
            recorded_requests.lock().unwrap().len(),
            1,
            "the group's first-ever online character settles its own delayed announcement"
        );

        let _second_connection = game.connect(&second).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        assert_eq!(
            recorded_requests.lock().unwrap().len(),
            2,
            "arrival into a group already announced as occupied narrates immediately, no delay"
        );
    }

    #[tokio::test]
    async fn departure_narrates_after_its_deadline() {
        let (backend, recorded_requests) = ScriptedBackend::recording([
            narrate("Someone arrives."),
            narrate("Someone else arrives."),
            narrate("Someone leaves."),
        ]);
        let (game, _store, _db, first, second) = two_player_bread_thief_game(backend).await;
        let first_connection = game.connect(&first).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        let _second_connection = game.connect(&second).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        assert_eq!(
            recorded_requests.lock().unwrap().len(),
            2,
            "the first character's own delayed arrival and the second's immediate arrival already narrated"
        );

        game.disconnect(&first, first_connection).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        assert_eq!(
            recorded_requests.lock().unwrap().len(),
            3,
            "the departure narrates once its (here, zero-second) deadline elapses"
        );
    }

    #[tokio::test]
    async fn returning_before_the_deadline_cancels_the_departure() {
        let (backend, recorded_requests) = ScriptedBackend::recording([
            narrate("Someone arrives."),
            do_nothing(),
            do_nothing(),
            narrate("Someone else arrives."),
            do_nothing(),
            do_nothing(),
        ]);
        let (game, store, _db, first, second) =
            two_player_bread_thief_game_with_deadline(backend, 60).await;
        // Keep the departure window open until both transport changes have completed.
        let interaction_group_id = store
            .character_interaction_group_id(first.character_id)
            .await
            .unwrap();
        let first_connection = game.connect(&first).await.unwrap();
        deliver_presence_deadline(&game, &store, &first).await;
        wait_for_npc_work_of(&game, &store, &first).await;
        let _second_connection = game.connect(&second).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        wait_for_npc_work_of(&game, &store, &first).await;
        assert_eq!(gm_requests(&recorded_requests), 2);

        game.disconnect(&first, first_connection).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        // Reconnect inside the scheduled departure window, then deliver its deadline.
        let _first_connection_again = game.connect(&first).await.unwrap();
        deliver_presence_deadline(&game, &store, &first).await;
        assert_eq!(
            gm_requests(&recorded_requests),
            2,
            "returning before the deadline must cancel the departure without ever narrating it"
        );
        let narration = store
            .presence_narration(interaction_group_id)
            .await
            .unwrap();
        assert!(
            narration.due_at.is_none(),
            "the cancelled departure must not leave a stale pending deadline"
        );
    }

    #[tokio::test]
    async fn an_empty_interaction_group_narrates_nothing_on_the_deadline() {
        // Mara and Toma each decide about every arrival they are told of.
        let (backend, recorded_requests) = ScriptedBackend::recording([
            narrate("Someone arrives."),
            do_nothing(),
            do_nothing(),
            narrate("Someone else arrives."),
            do_nothing(),
            do_nothing(),
        ]);
        let (game, store, _db, first, second) =
            two_player_bread_thief_game_with_deadline(backend, 60).await;
        let first_connection = game.connect(&first).await.unwrap();
        deliver_presence_deadline(&game, &store, &first).await;
        wait_for_npc_work_of(&game, &store, &first).await;
        let told: i64 = sqlx::query_scalar(
            "SELECT COUNT(DISTINCT character_id) FROM npc_candidate WHERE decision_agent_turn_id IS NOT NULL",
        )
        .fetch_one(&store.pool())
        .await
        .unwrap();
        assert_eq!(
            told, 2,
            "an arrival is narrated to the NPCs, who may respond"
        );
        let second_connection = game.connect(&second).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        wait_for_npc_work_of(&game, &store, &first).await;
        assert_eq!(gm_requests(&recorded_requests), 2);

        game.disconnect(&first, first_connection).await.unwrap();
        game.disconnect(&second, second_connection).await.unwrap();
        deliver_presence_deadline(&game, &store, &first).await;
        assert_eq!(
            gm_requests(&recorded_requests),
            2,
            "an empty group retains the difference without running an inference"
        );
        let interaction_group = store
            .character_interaction_group_id(first.character_id)
            .await
            .unwrap();
        let empty = store.presence_narration(interaction_group).await.unwrap();
        assert_eq!(
            empty.last_announced_character_ids,
            [first.character_id, second.character_id]
        );
        assert!(empty.waiting_for_return);
        game.connect(&first).await.unwrap();
        game.connect(&second).await.unwrap();
        let_presence_handlers_run(&game, &first).await;
        assert_eq!(
            gm_requests(&recorded_requests),
            2,
            "the same returning group still waits through its window"
        );
        deliver_presence_deadline(&game, &store, &first).await;
        assert_eq!(
            gm_requests(&recorded_requests),
            2,
            "an unchanged returned set needs no repeated narration"
        );
        assert!(
            !store
                .presence_narration(interaction_group)
                .await
                .unwrap()
                .waiting_for_return
        );
    }

    #[tokio::test]
    async fn interaction_group_tools_reject_foreign_worlds_before_compaction_or_mutation() {
        for case in 0..2 {
            let (backend, requests) = ScriptedBackend::recording([]);
            let responses = Arc::clone(&backend.responses);
            let (game, store, _db, member, _) = two_player_bread_thief_game(backend).await;
            let owner = store
                .find_or_create_user("other@example.test", "Other")
                .await
                .unwrap();
            let mut scenario = Scenario::hut();
            let mut second_interaction_group = scenario.interaction_groups[0].clone();
            second_interaction_group.name = "other group".into();
            scenario.npcs[0].interaction_group = second_interaction_group.name.clone();
            scenario.interaction_groups.push(second_interaction_group);
            let other = store.install_scenario(&owner, &scenario).await.unwrap();
            game.start_world(World::install(&game.worlds, other.world_id));
            let foreign_interaction_groups: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM interaction_group WHERE world_id = ? ORDER BY id",
            )
            .bind(other.world_id)
            .fetch_all(&store.pool())
            .await
            .unwrap();
            let local_interaction_group = store
                .character_interaction_group_id(member.character_id)
                .await
                .unwrap();
            // Every potential merge source exceeds the real preparation threshold.
            for interaction_group in [
                local_interaction_group,
                foreign_interaction_groups[0],
                foreign_interaction_groups[1],
            ] {
                let chat = store
                    .interaction_group_chat(interaction_group)
                    .await
                    .unwrap();
                let chat_turn = store
                    .begin_chat_turn(chat.world_id(), "source history")
                    .await
                    .unwrap();
                for _ in 0..=Limits::default().merge_chat_messages {
                    store
                        .append_instruction(
                            chat,
                            &Message::text(Role::User, "Earlier scene."),
                            chat_turn.id,
                        )
                        .await
                        .unwrap();
                }
                store.finish_chat_turn(chat_turn.id, None).await.unwrap();
            }
            let characters: Vec<i64> = sqlx::query_scalar(
                "SELECT character_id FROM character_interaction_group WHERE interaction_group_id = ? ORDER BY character_id",
            )
            .bind(foreign_interaction_groups[0])
            .fetch_all(&store.pool())
            .await
            .unwrap();
            let (name, arguments) = match case {
                0 => (
                    "split_group",
                    serde_json::json!({
                    "character_ids": characters, "current_group_name": "outside the hut", "new_group_name": "inside the hut" }),
                ),
                _ => (
                    "move_to_group",
                    serde_json::json!({
                    "character_ids": [member.character_id],
                    "group_id": foreign_interaction_groups[0],
                    }),
                ),
            };
            let before_interaction_groups: Vec<(i64, i64, Option<String>)> =
                sqlx::query_as("SELECT id, chat_id, retired_at FROM interaction_group ORDER BY id")
                    .fetch_all(&store.pool())
                    .await
                    .unwrap();
            let before_members: Vec<(i64, i64)> = sqlx::query_as(
                "SELECT character_id, interaction_group_id FROM character_interaction_group ORDER BY character_id",
            )
            .fetch_all(&store.pool())
            .await
            .unwrap();
            responses.lock().unwrap().extend([
                response(Content::ToolCalls(vec![ToolCall {
                    id: "look-1".into(),
                    name: "attempt".into(),
                    arguments: r#"{"kind":"look","description":"Look around."}"#.into(),
                }])),
                response(Content::ToolCalls(vec![
                    ToolCall {
                        id: "invalid-change".into(),
                        name: name.into(),
                        arguments: arguments.to_string(),
                    },
                    ToolCall {
                        id: "approve-1".into(),
                        name: "approve_action".into(),
                        arguments: r#"{"action_id":1,"seconds":10}"#.into(),
                    },
                ])),
                narrate("The scene is unchanged."),
                response(Content::Text("Done.".into())),
            ]);
            game.player_message(member.clone(), "Look around.")
                .await
                .unwrap();
            let after_interaction_groups: Vec<(i64, i64, Option<String>)> =
                sqlx::query_as("SELECT id, chat_id, retired_at FROM interaction_group ORDER BY id")
                    .fetch_all(&store.pool())
                    .await
                    .unwrap();
            let after_members: Vec<(i64, i64)> = sqlx::query_as(
                "SELECT character_id, interaction_group_id FROM character_interaction_group ORDER BY character_id",
            )
            .fetch_all(&store.pool())
            .await
            .unwrap();
            assert_eq!(
                after_interaction_groups, before_interaction_groups,
                "group structure changed in case {case}"
            );
            assert_eq!(
                after_members, before_members,
                "membership changed in case {case}"
            );
            assert!(
                store.pending_compactions().await.unwrap().is_empty(),
                "case {case} queued compaction"
            );
            let summaries: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM summary")
                .fetch_one(&store.pool())
                .await
                .unwrap();
            assert_eq!(summaries, 0, "case {case} ran compaction");
            assert_eq!(
                requests.lock().unwrap().len(),
                3,
                "case {case} ran extra model work"
            );
            let statuses: Vec<String> = sqlx::query_scalar("SELECT tool_execution.status FROM tool_execution JOIN inference ON inference.id = tool_execution.inference_id WHERE inference.agent_id = ? ORDER BY tool_execution.ordinal")
                .bind(store.interaction_group_chat(local_interaction_group).await.unwrap().agent_id())
                .fetch_all(&store.pool()).await.unwrap();
            assert_eq!(
                statuses,
                // The invalid change, its approval sibling, then the narration.
                ["rejected", "completed", "completed"],
                "case {case} lost the ordinary sibling result"
            );
        }
    }

    #[tokio::test]
    async fn party_presence_reports_interaction_group_members_and_online_state() {
        let (backend, _recorded_requests) = ScriptedBackend::recording([]);
        let (game, store, _db, first, second) = two_player_bread_thief_game(backend).await;
        let first_connection = game.connect(&first).await.unwrap();

        let party = store.party_presence(first.character_id).await.unwrap();
        let names_online: Vec<(bool, &str)> = party
            .iter()
            .map(|member| (member.online, member.name.as_str()))
            .collect();
        // Bread Thief's interaction group also has Mara and Toma (NPCs, never online).
        assert_eq!(
            party.len(),
            4,
            "the Adventurer, the companion, Mara and Toma"
        );
        assert_eq!(
            names_online.iter().filter(|(online, _)| *online).count(),
            1,
            "only the connected Adventurer is online"
        );
        assert!(
            party
                .iter()
                .any(|member| member.name.starts_with("Mara") || member.name == "Mara")
        );

        game.disconnect(&first, first_connection).await.unwrap();
        let party_after = store.party_presence(second.character_id).await.unwrap();
        assert!(
            party_after.iter().all(|member| !member.online),
            "nobody remains connected after the sole connection closes"
        );
    }

    #[tokio::test]
    async fn live_narration_does_not_cross_interaction_groups_sharing_one_location() {
        let (backend, _) = ScriptedBackend::recording([]);
        let script = Arc::clone(&backend.responses);
        let (game, store, _db, first, second) = two_player_bread_thief_game(backend).await;
        let interaction_group_id = store
            .character_interaction_group_id(first.character_id)
            .await
            .unwrap();
        let split = serde_json::json!({
            "character_ids": [second.character_id], "current_group_name": "outside the hut", "new_group_name": "inside the hut" })
        .to_string();
        script.lock().unwrap().extend([
            response(Content::ToolCalls(vec![ToolCall {
                id: "look-1".into(),
                name: "attempt".into(),
                arguments: r#"{"kind":"move","description":"the room"}"#.into(),
            }])),
            response(Content::ToolCalls(vec![
                ToolCall {
                    id: "approve-1".into(),
                    name: "approve_move".into(),
                    arguments: r#"{"action_id":1,"position":"by the door","seconds":10}"#.into(),
                },
                ToolCall {
                    id: "split-1".into(),
                    name: "split_group".into(),
                    arguments: split,
                },
            ])),
            narrate("The group splits up."),
            narrate("You arrive on your own."),
            // Mara and Toma, left with the first interaction group, hear it.
            do_nothing(),
            do_nothing(),
            response(Content::ToolCalls(vec![ToolCall {
                id: "look-2".into(),
                name: "attempt".into(),
                arguments: r#"{"kind":"look","description":"the room"}"#.into(),
            }])),
            response(Content::ToolCalls(vec![ToolCall {
                id: "approve-2".into(),
                name: "approve_action".into(),
                arguments: r#"{"action_id":2,"seconds":10}"#.into(),
            }])),
            narrate("Only the first group should see this."),
            do_nothing(),
            do_nothing(),
        ]);
        store
            .mark_character_present(first.character_id)
            .await
            .unwrap();
        store
            .mark_character_present(second.character_id)
            .await
            .unwrap();
        let presence = store
            .presence_narration(interaction_group_id)
            .await
            .unwrap();
        store
            .announce_presence(
                interaction_group_id,
                &[first.character_id, second.character_id],
                presence.generation,
            )
            .await
            .unwrap();
        game.player_message(first.clone(), "Look around and split up.")
            .await
            .unwrap();
        wait_for_npc_work_of(&game, &store, &first).await;
        assert!(
            store
                .player_chat(&first)
                .await
                .unwrap()
                .iter()
                .any(|entry| entry.text == "The group splits up."),
            "the GM's narration reaches the group that perceived the move"
        );
        let second_chat = store.player_chat(&second).await.unwrap();
        assert!(
            second_chat
                .iter()
                .any(|entry| entry.text == "The group splits up."),
            "the character who left perceived the departure, which the GM narrated before the regrouping"
        );
        assert!(
            second_chat
                .iter()
                .any(|entry| entry.text == "You arrive on your own."),
            "the group arrived in has its own GM narrate the arrival"
        );
        assert!(
            !store
                .player_chat(&first)
                .await
                .unwrap()
                .iter()
                .any(|entry| entry.text == "You arrive on your own."),
            "the arrival is narrated only to the group arrived in"
        );
        assert_ne!(
            store
                .character_interaction_group_id(first.character_id)
                .await
                .unwrap(),
            store
                .character_interaction_group_id(second.character_id)
                .await
                .unwrap()
        );
        for member in [&first, &second] {
            let interaction_group = store
                .character_interaction_group_id(member.character_id)
                .await
                .unwrap();
            let presence = store.presence_narration(interaction_group).await.unwrap();
            assert_eq!(presence.last_announced_character_ids, [member.character_id]);
            assert!(!presence.waiting_for_return);
        }
        assert_eq!(
            store.player_location_id(&first).await.unwrap(),
            store.player_location_id(&second).await.unwrap()
        );
        let mut first_receiver = game.subscribe(&first).await.unwrap();
        let mut second_receiver = game.subscribe(&second).await.unwrap();
        game.player_message(first.clone(), "Look around again.")
            .await
            .unwrap();
        assert_eq!(first_receiver.recv().await.unwrap(), ChatChange::Entries);
        assert_eq!(second_receiver.try_recv().unwrap(), ChatChange::Entries);
        assert!(
            store
                .player_chat(&first)
                .await
                .unwrap()
                .iter()
                .any(|entry| entry.text == "Only the first group should see this.")
        );
        assert!(
            !store
                .player_chat(&second)
                .await
                .unwrap()
                .iter()
                .any(|entry| entry.text == "Only the first group should see this."),
            "reloaded history must preserve the same isolation as live narration"
        );
    }

    #[tokio::test]
    async fn concurrent_viewers_share_one_server_owned_opening() {
        let (backend, started, release, requests) = DelayedBackend::new();
        let (game, store, _db, member) = blank_opening_game(backend).await;
        let first_game = Arc::clone(&game);
        let first_member = member.clone();
        let first = tokio::spawn(async move { first_game.wait_for_opening(first_member).await });
        started.notified().await;

        let second_game = Arc::clone(&game);
        let second_member = member.clone();
        let second = tokio::spawn(async move { second_game.wait_for_opening(second_member).await });
        tokio::task::yield_now().await;
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "a second viewer must observe the existing opening, not invoke the model"
        );

        release.notify_waiters();
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert!(
            !store
                .live_prompt_parts(store.agent_chat(member.agent_id).await.unwrap())
                .await
                .unwrap()
                .is_empty(),
            "the shared opening must finish with stored player-agent history"
        );
    }

    #[tokio::test]
    async fn opening_corrects_a_rejected_tool_call_before_becoming_stored() {
        let (backend, requests) = ScriptedBackend::recording([
            response(Content::ToolCalls(vec![ToolCall {
                id: "bad-1".into(),
                name: "not_a_creation_tool".into(),
                arguments: "{}".into(),
            }])),
            response(Content::Text(
                "Welcome. Let us make your Adventurer.".into(),
            )),
        ]);
        let (game, store, _db, member) = blank_opening_game(backend).await;

        game.wait_for_opening(member.clone()).await.unwrap();
        assert_eq!(requests.lock().unwrap().len(), 2);
        assert!(
            matches!(
                requests.lock().unwrap()[1].messages.last().map(|message| &message.content),
                Some(MessageContent::ToolResult { content, .. })
                    if content.contains("Tool `not_a_creation_tool` is unavailable")
            ),
            "the correction inference must receive the rejected call as a tool result"
        );
        assert!(
            store
                .player_chat(&member)
                .await
                .unwrap()
                .iter()
                .any(|entry| entry.role == Role::Assistant),
            "a later opening must persist the reply that makes reconnects viewers only"
        );
    }

    /// The request each kind of agent is sent in a short scripted game, as the
    /// running system builds it: the GM deciding actions, a player acting, a
    /// player asked whether they intervene, and an NPC deciding.
    async fn one_request_per_kind_of_agent() -> Vec<(&'static str, crate::llm::Request)> {
        let scene = speech_scene().await;
        let toma = character_id(&scene, "Toma").await;
        let second = scene.second.character_id;
        let speaker = scene.names[0].clone();
        scene.responses.lock().unwrap().extend([
            take_flour(false),
            calls(&[(
                "intervention_check",
                serde_json::json!({"action_id": 1, "character_ids": [second, toma]}),
            )]),
            propose("Wait!", &speaker, 2),
        ]);
        scene
            .game
            .player_message(scene.first.clone(), "Take the flour sack.")
            .await
            .unwrap();
        scene.responses.lock().unwrap().extend([
            do_nothing(),
            approve(1),
            approve(2),
            tool_call("narrate_nothing", serde_json::json!({})),
            do_nothing(),
            do_nothing(),
            do_nothing(),
        ]);
        scene
            .game
            .player_message(scene.second.clone(), "I let it happen.")
            .await
            .unwrap();
        wait_for_npc_work(&scene).await;

        let requests = scene.requests.lock().unwrap().clone();
        let has = |request: &crate::llm::Request, tool: &str| {
            request.tools.iter().any(|candidate| candidate.name == tool)
        };
        let opening = |request: &crate::llm::Request| {
            request
                .messages
                .iter()
                .find_map(|message| match &message.content {
                    MessageContent::Text(text) if message.role == Role::System => {
                        Some(text.clone())
                    }
                    _ => None,
                })
        };
        let pick = |wanted: &dyn Fn(&crate::llm::Request) -> bool| {
            requests
                .iter()
                .find(|request| wanted(request))
                .expect("the scripted game produces this kind of request")
                .clone()
        };
        vec![
            ("GM", pick(&|request| has(request, "split_group"))),
            ("player", pick(&|request| has(request, "party_presence"))),
            (
                "asked player",
                pick(&|request| {
                    has(request, "do_nothing")
                        && !has(request, "party_presence")
                        && !opening(request).is_some_and(|text| text.contains("alongside others"))
                }),
            ),
            (
                "NPC",
                pick(&|request| {
                    has(request, "do_nothing")
                        && opening(request).is_some_and(|text| text.contains("alongside others"))
                }),
            ),
        ]
    }

    #[tokio::test]
    async fn each_kind_of_agent_is_offered_its_tools() {
        let kinds = one_request_per_kind_of_agent().await;
        let counts: Vec<(&str, usize)> = kinds
            .iter()
            .map(|(kind, request)| (*kind, request.tools.len()))
            .collect();
        assert_eq!(
            counts,
            [("GM", 17), ("player", 7), ("asked player", 6), ("NPC", 7)]
        );
    }

    /// The GM is offered every tool on every turn and the context is small, so the tool text is
    /// paid on every request. A new tool or longer text has to show here first, not when a scene
    /// overflows the context (the opening scene did, at 4097 of 4096 tokens).
    #[tokio::test]
    async fn the_gm_tools_stay_within_their_share_of_the_context() {
        const GM_TOOLS_BUDGET_CHARACTERS: usize = 8_500;
        let kinds = one_request_per_kind_of_agent().await;
        let gm = &kinds
            .iter()
            .find(|(kind, _)| *kind == "GM")
            .expect("the GM's request")
            .1;
        let size = serde_json::to_string(&gm.tools).unwrap().len();
        println!("GM tools: {size} characters");
        assert!(
            size <= GM_TOOLS_BUDGET_CHARACTERS,
            "the GM's tools are {size} characters; the budget is {GM_TOOLS_BUDGET_CHARACTERS}"
        );
    }

    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn a_fixed_seed_repeats_the_same_sampled_output() {
        let model = DeviceModel::load().await;
        crate::mistralrs_backend::tests::a_fixed_seed_repeats_the_same_sampled_output(
            &model.backend,
        )
        .await;
    }

    async fn real_model_opening_reaches_a_stored_player_reply(model: &DeviceModel) {
        // This is deliberately the same server-owned opening path the web
        // socket awaits, rather than a direct backend request. A successful
        // return proves the agent settled and its player-visible reply
        // committed to stored history.
        let (backend, model_path, sampling, limits) = model.parts();
        let observed_prompts = model.observed();
        let (game, store, _db, member) =
            opening_game_with_limits(backend, model_path, sampling, limits).await;

        game.wait_for_opening(member.clone())
            .await
            .expect("the real opening must complete");
        assert_eq!(
            store
                .inference_count()
                .await
                .expect("opening inference count should load"),
            1,
            "the real opening must wait for the player instead of calling a creation tool"
        );
        let opening = store
            .reconstruct_inference(1)
            .await
            .expect("opening inference should reconstruct");
        assert_eq!(
            opening
                .request
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["roll_hit_protection", "roll_attributes", "ready_to_begin"],
            "the real opening must present the model's complete creation interface"
        );
        let prompt = opening
            .model_prompt
            .as_ref()
            .expect("normal game inference retains model prompt evidence");
        {
            let observed_prompts = observed_prompts.lock().unwrap();
            assert_eq!(
                observed_prompts.len(),
                1,
                "the opening must format and tokenize exactly one model request"
            );
            let observed = &observed_prompts[0];
            assert_eq!(
                opening.request, observed.request,
                "inspection must preserve the exact request Game sent to the model"
            );
            assert_eq!(
                prompt, &observed.prompt,
                "inspection must reconstruct the exact prompt the model received"
            );
            let evidence = opening
                .prompt_evidence
                .as_ref()
                .expect("normal game inference retains prompt checksums");
            assert_eq!(
                evidence.tokens_hash,
                crate::store::PromptEvidence::tokens_hash(&observed.tokens),
                "inspection must retain the token checksum observed at the model boundary"
            );
            assert_eq!(evidence.max_output_tokens, limits.max_output_tokens);
        }
        assert!(prompt.contains("roll_hit_protection") && prompt.contains("ready_to_begin"));
        let player_chat = store
            .player_chat(&member)
            .await
            .expect("opening history should load");
        assert!(
            player_chat
                .iter()
                .any(|entry| entry.role == Role::Assistant && !entry.text.trim().is_empty()),
            "the completed opening must leave a player-visible assistant reply"
        );
        assert_no_rejected_output(&store).await;
        game.shutdown().await.unwrap();
    }

    /// Character creation finishes through ready_to_begin and the GM's opening
    /// reaches the player. Action routing and transfers have their own scenarios.
    async fn real_model_finishes_creation_and_the_gm_opens(model: &DeviceModel) {
        let (backend, model_path, configured, limits) = model.parts();
        // Greedy: this asserts the model follows specific instructions, so it
        // must not depend on a sampling draw.
        let sampling = Sampling {
            temperature: 0.0,
            ..configured
        };
        let (game, store, _db, member) =
            opening_game_with_limits(backend, model_path, sampling, limits).await;
        // A real player is connected before ever chatting; narration recipients
        // are connected PCs (design.md's Membership and presence).
        let _connection = game.connect(&member).await.unwrap();
        let chat_turn = store
            .begin_chat_turn(member.world_id, "test completed creation")
            .await
            .unwrap();
        store
            .roll_hit_protection(&member, chat_turn.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&member, chat_turn.id, None)
            .await
            .unwrap();

        game.player_message(
            member.clone(),
            "The required rolls are complete. Begin play now.",
        )
        .await
        .expect("the creation turn");
        assert!(
            store.is_ready_to_begin(&member).await.unwrap(),
            "the model did not call ready_to_begin once the rolls were done"
        );
        assert!(
            store
                .player_chat(&member)
                .await
                .unwrap()
                .iter()
                .any(|entry| entry.role == Role::Narration),
            "the GM opening narration must become player-visible"
        );

        assert_no_rejected_output(&store).await;
        game.shutdown().await.unwrap();
    }

    /// A turn interrupted after its roll committed: after restart cleanup the
    /// next real chat turn must accept the closed tool history and the model
    /// must be able to use the recorded outcome it is shown.
    async fn real_model_chats_normally_after_an_interrupted_roll(model: &DeviceModel) {
        let (backend, model_path, configured, limits) = model.parts();
        let sampling = Sampling {
            temperature: 0.0,
            ..configured
        };
        let (game, store, _db, member) =
            opening_game_with_limits(backend, model_path, sampling, limits).await;
        let chat_turn = store
            .begin_chat_turn(member.world_id, "interrupted turn")
            .await
            .unwrap();
        store
            .append_message_with_chat_turn(
                member.agent_id,
                &Message::text(Role::User, "Roll my Hit Protection."),
                chat_turn.id,
            )
            .await
            .unwrap();
        let chat = store.agent_chat(member.agent_id).await.unwrap();
        let (_, executions) = crate::store::record_tool_batch_for_test(
            &store,
            chat,
            chat_turn.id,
            &["roll_hit_protection"],
        )
        .await;
        store.begin_tool_execution(executions[0]).await.unwrap();
        let hp = store
            .roll_hit_protection(&member, chat_turn.id, Some(executions[0]))
            .await
            .unwrap();
        store.close_interrupted_turns().await.unwrap();

        let response = game
            .player_message(
                member.clone(),
                "What did my Hit Protection roll come to? Reply with the number only.",
            )
            .await
            .expect("the closed tool history must be accepted by the real model");
        let Content::Text(reply) = response.content else {
            panic!("the player agent did not settle: {response:?}");
        };
        assert!(
            reply.contains(&hp.to_string()),
            "the model should report the recorded roll {hp}: {reply}"
        );
        assert_no_rejected_output(&store).await;
        game.shutdown().await.unwrap();
    }

    /// A question put to an NPC reaches it, the NPC is asked for its own
    /// response, and that response reaches the player, with the discussion
    /// finishing cleanly. A run in which nobody answers fails: the scripted
    /// tests cover an NPC choosing to stay silent.
    /// A scripted player puts a question to Toma through `player_message`; the
    /// NPCs are the real model and the GM is scripted (it has its own real-model
    /// scenario). Delivery of the words is scripted too (other tests cover it). The scenario is one where answering makes sense,
    /// and the player must hear an NPC's response: NPCs only whispering to each
    /// other fails. This is one behavioural sample, not a guarantee, and the
    /// conversation is cut off at the first reply that reaches the player.
    async fn real_model_npc_answers_a_question_put_to_it(model: &DeviceModel) {
        let (_, _model_path, _sampling, limits) = model.parts();
        let hybrid = RealNpcsOnly {
            real: Arc::clone(&model.backend),
            player: Mutex::new(VecDeque::from([tool_call(
                "speak",
                serde_json::json!({"words": "Toma, where did the bread go?", "to": ["Toma"]}),
            )])),
        };
        let (game, store, _db, first, second) = two_player_bread_thief_game_with_sampling(
            hybrid,
            limits,
            GameSettings::default(),
            model.sampling.clone(),
        )
        .await;
        let _first_connection = game.connect(&first).await.unwrap();
        let _second_connection = game.connect(&second).await.unwrap();

        game.player_message(first.clone(), "Ask Toma where the bread went.")
            .await
            .expect("the player's turn");
        let mut reached_player = false;
        let mut quiet_polls = 0;
        for _ in 0..1200 {
            let heard_from_npcs: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM message                  JOIN speech ON speech.action_id = message.action_id                  JOIN history_entry ON history_entry.id = message.id                  JOIN agent_history ON agent_history.chat_id = history_entry.chat_id                  WHERE agent_history.agent_id = ?                    AND speech.speaker_character_id IN (SELECT character_id FROM npc_agent)",
            )
            .bind(first.agent_id)
            .fetch_one(&store.pool())
            .await
            .unwrap();
            if heard_from_npcs > 0 {
                reached_player = true;
                break;
            }
            // The discussion ending without a reply is a definite outcome:
            // stop waiting instead of running out the clock.
            let open_collections: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM npc_response_collection WHERE state IN ('collecting', 'selected', 'executing')",
            )
            .fetch_one(&store.pool())
            .await
            .unwrap();
            quiet_polls = if open_collections == 0 {
                quiet_polls + 1
            } else {
                0
            };
            if quiet_polls > 30 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let utterances: Vec<(String, String)> =
            sqlx::query_as("SELECT speaker_name, kind FROM speech ORDER BY action_id")
                .fetch_all(&store.pool())
                .await
                .unwrap();
        println!(
            "NPC utterances after the first response or the wait: {utterances:?}; the player heard {:?}",
            heard(&store, &first).await
        );
        assert_no_rejected_output(&store).await;
        game.shutdown().await.unwrap();

        let actions = npc_decisions(&store).await;
        assert!(
            reached_player,
            "no NPC speech reached the player within two minutes; utterances: {utterances:?}; actions: {actions:?}"
        );
        assert!(
            !asked_the_gm(&actions),
            "an NPC answered through a question for the GM: {actions:?}"
        );
        let asked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM npc_candidate              JOIN character ON character.id = npc_candidate.character_id              WHERE character.name = 'Toma' AND npc_candidate.decision_agent_turn_id IS NOT NULL",
        )
        .fetch_one(&store.pool())
        .await
        .unwrap();
        assert!(asked >= 1, "Toma was never asked whether to respond");
        let failed: i64 = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM chat_turn WHERE error IS NOT NULL)                   + (SELECT COUNT(*) FROM npc_discussion WHERE state = 'failed')",
        )
        .fetch_one(&store.pool())
        .await
        .unwrap();
        let errors: Vec<String> =
            sqlx::query_scalar("SELECT error FROM chat_turn WHERE error IS NOT NULL")
                .fetch_all(&store.pool())
                .await
                .unwrap();
        assert_eq!(
            failed, 0,
            "the discussion failed ({errors:?}); utterances: {utterances:?}"
        );
    }

    /// Whether any decision was `ask_gm`, the question for the GM.
    fn asked_the_gm(decisions: &[Content]) -> bool {
        decisions.iter().any(|decision| match decision {
            Content::ToolCalls(calls) => calls.iter().any(|call| call.name == "ask_gm"),
            Content::Text(_) => false,
        })
    }

    /// What each NPC decision was, as recorded.
    async fn npc_decisions(store: &Store) -> Vec<Content> {
        let npc_inferences: Vec<i64> = sqlx::query_scalar(
            "SELECT inference.id FROM inference JOIN npc_agent ON npc_agent.agent_id = inference.agent_id ORDER BY inference.id",
        )
        .fetch_all(&store.pool())
        .await
        .unwrap();
        let mut decisions = Vec::new();
        for id in npc_inferences {
            if let crate::inspection::RecordedOutcome::Response(response) =
                store.reconstruct_inference(id).await.unwrap().outcome
            {
                decisions.push(response.content);
            }
        }
        decisions
    }

    /// The live game started with Toma calling `attempt` (kind `ask`, now the
    /// `ask_gm` tool) with his words in the description, and the GM then narrated those words as
    /// speech, which Toma kept imitating. Everything is the real model here, from
    /// character creation through the scene narration to the NPCs' first
    /// decisions.
    async fn real_model_npcs_hearing_the_scene_do_not_speak_through_attempt(model: &DeviceModel) {
        let (_, model_path, sampling, limits) = model.parts();
        let backend = RealGmAndNpcs {
            real: Arc::clone(&model.backend),
            player: Mutex::new(VecDeque::from([
                response(Content::Text("Welcome, traveler.".into())),
                response(Content::ToolCalls(vec![
                    ToolCall {
                        id: "hp".into(),
                        name: "roll_hit_protection".into(),
                        arguments: "{}".into(),
                    },
                    ToolCall {
                        id: "attributes".into(),
                        name: "roll_attributes".into(),
                        arguments: "{}".into(),
                    },
                ])),
                tool_call("ready_to_begin", serde_json::json!({})),
                response(Content::Text(String::new())),
            ])),
        };
        let (game, store, _db, member) =
            opening_game_with_limits(backend, model_path, sampling, limits).await;
        game.wait_for_opening(member.clone())
            .await
            .expect("the opening");
        game.player_message(member.clone(), "Roll my character, then begin.")
            .await
            .expect("the player's creation turn");
        // The real model is slow: wait until the NPCs have had a quiet moment.
        let mut quiet = 0;
        for _ in 0..1200 {
            let open: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM npc_response_collection WHERE state IN ('collecting', 'selected', 'executing')",
            )
            .fetch_one(&store.pool())
            .await
            .unwrap();
            quiet = if open == 0 { quiet + 1 } else { 0 };
            if quiet > 30 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let decisions = npc_decisions(&store).await;
        assert!(
            !decisions.is_empty(),
            "the NPCs were never asked; the player's chat: {:#?}",
            store.player_chat(&member).await.unwrap()
        );
        assert!(
            !asked_the_gm(&decisions),
            "an NPC spoke through an `ask`, which is a question for the GM: {decisions:#?}"
        );
        game.shutdown().await.unwrap();
    }

    /// Run on its own, not in `device_suite`: the real GM, NPCs and creation take
    /// a minute or two.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn npcs_hearing_the_scene_do_not_speak_through_attempt() {
        let model = DeviceModel::load().await;
        real_model_npcs_hearing_the_scene_do_not_speak_through_attempt(&model).await;
    }

    /// The answer to a question put to an NPC is speech, not an `ask` for the GM
    /// with the words inside its description, as the live game showed.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn an_npc_answers_a_question_by_speaking() {
        let model = DeviceModel::load().await;
        real_model_npc_answers_a_question_put_to_it(&model).await;
    }

    /// The player agent is the real model; the GM and NPCs are mechanical.
    /// `chosen` collects the player agent's tool calls.
    struct RealPlayerOnly {
        real: Arc<MistralRsBackend>,
        chosen: Arc<Mutex<Vec<ToolCall>>>,
        /// Only the first decision is the model's, for a test that judges only it: a
        /// rejected call is then not retried until the context is full.
        first_only: bool,
    }

    impl Backend for RealPlayerOnly {
        async fn complete(
            &self,
            request: crate::llm::Request,
            on_token: impl FnMut(&str) + Send,
        ) -> Result<Response> {
            if !(self.first_only && !self.chosen.lock().unwrap().is_empty())
                && request
                    .tools
                    .iter()
                    .any(|tool| tool.name == "party_presence")
            {
                let response = self.real.complete(request, on_token).await?;
                if let Content::ToolCalls(calls) = &response.content {
                    self.chosen.lock().unwrap().extend(calls.iter().cloned());
                }
                return Ok(response);
            }
            Ok(mechanical_gm(&request)?.unwrap_or_else(do_nothing))
        }
    }

    /// Natural requests reach the right action: each attempt kind, moving, public and
    /// private speech, and taking. A fresh game per request keeps the context small.
    /// Each request's first call is printed; `CAIRNWORLD_REPEATS` runs them again with
    /// another seed each time, and `CAIRNWORLD_CASE` runs only the requests containing it.
    async fn real_model_player_routes_requests_to_the_right_action(model: &DeviceModel) {
        let (_, _model_path, _sampling, limits) = model.parts();
        let requests = [
            (
                "Search the floor by the fire carefully for any clues.",
                "attempt",
                Some(("kind", "investigate")),
            ),
            ("Open the rear window.", "attempt", Some(("kind", "open"))),
            (
                "I climb in through the back window into the back room, trying not to be noticed.",
                "attempt",
                Some(("kind", "move")),
            ),
            (
                "Climb through the rear window.",
                "attempt",
                Some(("kind", "move")),
            ),
            (
                "I go round to the back of the house.",
                "attempt",
                Some(("kind", "move")),
            ),
            (
                "Look at the rear window.",
                "attempt",
                Some(("kind", "look")),
            ),
            (
                "Nod to Toma without a word.",
                "attempt",
                Some(("kind", "gesture")),
            ),
            ("Ask the GM what the hut is built from.", "ask_gm", None),
            (
                "Quietly tell Toma only that I will help him.",
                "speak",
                Some(("private", "true")),
            ),
            ("Rest by the fire for an hour.", "wait", None),
            ("Pick up the flour sack.", "take", None),
            (
                "I take the flour sack, and I'm doing it no matter what anyone says.",
                "take",
                Some(("committed", "true")),
            ),
            (
                "Take the flour sack, if nobody minds.",
                "take",
                Some(("committed", "false")),
            ),
        ];
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let mut wrong = Vec::new();
        for (repeat, (line, tool, expected)) in
            (0..repeats).flat_map(|repeat| requests.map(|request| (repeat, request)))
        {
            if std::env::var("CAIRNWORLD_CASE").is_ok_and(|only| !line.contains(&only)) {
                continue;
            }
            let sampling = Sampling {
                seed: model.sampling.seed.map(|seed| seed + repeat),
                ..model.sampling.clone()
            };
            let chosen = Arc::new(Mutex::new(Vec::new()));
            let backend = RealPlayerOnly {
                real: Arc::clone(&model.backend),
                chosen: Arc::clone(&chosen),
                first_only: true,
            };
            let (game, _store, _db, first, second) = two_player_bread_thief_game_with_sampling(
                backend,
                limits,
                GameSettings::default(),
                sampling,
            )
            .await;
            let _first_connection = game.connect(&first).await.unwrap();
            let _second_connection = game.connect(&second).await.unwrap();
            // A first call that is rejected over and over fails the turn; the other
            // requests are still measured.
            let turn = game.player_message(first.clone(), line).await;
            let first_call = chosen.lock().unwrap().first().cloned();
            println!(
                "ROUTE seed +{repeat} {line:?} -> {:?}",
                first_call
                    .as_ref()
                    .map(|call| (&call.name, &call.arguments))
            );
            let matches = first_call.as_ref().is_some_and(|call| {
                let arguments: serde_json::Value =
                    serde_json::from_str(&call.arguments).unwrap_or_default();
                call.name == tool
                    && expected.is_none_or(|(key, value)| {
                        // An argument left out counts as false, as the tool treats it.
                        let shown = match arguments[key].as_str() {
                            Some(text) => text.to_string(),
                            None if arguments[key].is_null() => "false".to_string(),
                            None => arguments[key].to_string(),
                        };
                        shown == value
                    })
            });
            if !matches || turn.is_err() {
                wrong.push(format!(
                    "seed +{repeat} {line:?} -> {first_call:?}; {:?}",
                    turn.err()
                ));
            }
            game.shutdown().await.unwrap();
        }
        assert!(wrong.is_empty(), "wrong routing: {wrong:#?}");
    }

    /// Alone, to measure a change to the player's action tools.
    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn the_player_agent_routes_requests_to_the_right_action() {
        let model = DeviceModel::load().await;
        real_model_player_routes_requests_to_the_right_action(&model).await;
    }

    /// Whether the words a player agent spoke are the player's.
    type SaidRight = fn(&str) -> bool;

    /// A player's agent says what the player says, once, and then stops: no
    /// words of its own, no story about how others react. Each line is a fresh
    /// game; the live failure was the agent narrating Toma's reaction after its
    /// `speak` call and putting words in the character's mouth the player never
    /// typed.
    async fn real_model_player_agent_says_what_the_player_says_and_stops(model: &DeviceModel) {
        let (_, _model_path, _sampling, limits) = model.parts();
        // (what the player types, a check on the words spoken)
        let lines: [(&str, SaidRight); 6] = [
            ("Toma, are you badly hurt?", |words| {
                words.to_lowercase().contains("hurt")
            }),
            ("Mara, why did you hire me?", |words| {
                words.to_lowercase().contains("hire")
            }),
            ("Say \"I will not let you take it.\"", |words| {
                words.contains("I will not let you take it.")
            }),
            (
                "Mara, it sounds like Toma earned that fair and square. Do you have anything to trade for it if you want it back?",
                |words| {
                    words.contains("Toma earned that fair and square")
                        && words.contains("anything to trade")
                },
            ),
            ("Tell Toma I'm sorry I said the wrong thing.", |words| {
                words.to_lowercase().contains("sorry")
            }),
            (
                "Toma, I will defend you if Mara tries to take it.",
                |words| words.to_lowercase().contains("defend"),
            ),
        ];
        // The characters are fixed, so only the model's sampling varies between seeds.
        let repeats: u64 = std::env::var("CAIRNWORLD_REPEATS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let mut wrong = Vec::new();
        for (repeat, (line, words_ok)) in
            (0..repeats).flat_map(|repeat| lines.map(|line| (repeat, line)))
        {
            let chosen = Arc::new(Mutex::new(Vec::new()));
            let backend = RealPlayerOnly {
                real: Arc::clone(&model.backend),
                chosen: Arc::clone(&chosen),
                first_only: false,
            };
            let sampling = Sampling {
                seed: model.sampling.seed.map(|seed| seed + repeat),
                ..model.sampling.clone()
            };
            let (game, _store, _db, first, second) =
                named_two_player_game(backend, limits, sampling).await;
            let _first_connection = game.connect(&first).await.unwrap();
            let _second_connection = game.connect(&second).await.unwrap();
            let last = game
                .player_message(first.clone(), line)
                .await
                .expect("the player's turn");
            let calls = chosen.lock().unwrap().clone();
            let words: Vec<String> = calls
                .iter()
                .filter(|call| call.name == "speak")
                .filter_map(|call| {
                    serde_json::from_str::<serde_json::Value>(&call.arguments)
                        .ok()?
                        .get("words")?
                        .as_str()
                        .map(str::to_string)
                })
                .collect();
            // Said once, with the player's words, and not spoken as the characters the
            // player addressed.
            let as_another = |words: &str| {
                ["Mara", "Toma"].iter().any(|name| {
                    words.starts_with(&format!("{name}:"))
                        || words.starts_with(&format!("{name} says"))
                })
            };
            let said_once = calls.len() == 1
                && words.len() == 1
                && !as_another(&words[0])
                && words_ok(&words[0]);
            // Acting ends the agent's turn, so what it answered last is the action.
            let stopped = matches!(&last.content, Content::ToolCalls(_));
            if !said_once || !stopped {
                wrong.push(format!(
                    "seed +{repeat}: {line:?} -> calls {calls:?}, final output {:?}",
                    last.content
                ));
            }
            game.shutdown().await.unwrap();
        }
        println!(
            "SPEECH runs={} wrong={}",
            repeats * lines.len() as u64,
            wrong.len()
        );
        for failure in &wrong {
            println!("SPEECH {failure}");
        }
        assert!(
            wrong.is_empty(),
            "the player's agent went wrong: {wrong:#?}"
        );
    }

    #[tokio::test]
    #[ignore = "needs a CUDA GPU"]
    async fn the_player_agent_says_what_the_player_says_and_stops() {
        let model = DeviceModel::load().await;
        real_model_player_agent_says_what_the_player_says_and_stops(&model).await;
    }

    /// What one player says is understood by the other player's own agent: the
    /// listener is asked about it and answers from the fact spoken. Delivery,
    /// attribution, storage and privacy are checked by the scripted tests.
    async fn real_model_listener_understands_what_another_player_said(model: &DeviceModel) {
        let (backend, _model_path, _sampling, limits) = model.parts();
        let (game, store, _db, first, second) = two_player_bread_thief_game_with_sampling(
            backend,
            limits,
            GameSettings::default(),
            model.sampling.clone(),
        )
        .await;
        let _first_connection = game.connect(&first).await.unwrap();
        let _second_connection = game.connect(&second).await.unwrap();

        game.player_message(
            first.clone(),
            "Say out loud to everyone that the spare key is hidden under the old stone.",
        )
        .await
        .expect("the speaker's turn");
        assert!(
            !heard(&store, &second).await.is_empty(),
            "nothing the speaker said reached the other player; the speaker's chat: {:#?}",
            store.player_chat(&first).await.unwrap()
        );

        let answer = game
            .player_message(
                second.clone(),
                "What did the other adventurer just say about the key? Answer briefly.",
            )
            .await
            .expect("the listener's turn");
        let Content::Text(answer) = answer.content else {
            panic!("the listener did not answer in words: {answer:?}");
        };
        assert!(
            answer.to_lowercase().contains("stone"),
            "the listener did not report where the key is: {answer}"
        );
        assert_no_rejected_output(&store).await;
        game.shutdown().await.unwrap();
    }

    async fn real_model_compacts_a_long_chat_and_keeps_an_early_fact(model: &DeviceModel) {
        let (backend, model_path, sampling, base_limits) = model.parts();
        let observed_prompts = model.observed();
        // A threshold the first turn's context clears (it totalled 626 tokens, more than 100 above this, so the
        // length of the model's replies cannot decide whether a compaction runs), retaining enough recent
        // messages that the summary has real history to work from.
        let limits = Limits {
            compact_before_next_input_tokens: 500,
            keep_raw_messages: 2,
            ..base_limits
        };
        let (game, store, _db, member) =
            opening_game_with_limits(backend, model_path, sampling, limits).await;

        // An early character goal.
        game.player_message(
            member.clone(),
            "My character's missing sister is named Maribel. Finding her is my reason for adventuring.",
        )
            .await
            .expect("first player message");
        // One plain turn, so there is older history than the two messages compaction keeps raw.
        // Its context clears the trigger, a compaction is queued, and the recall question that
        // follows waits for it.
        game.player_message(
            member.clone(),
            "In one sentence, tell me what a lighthouse keeper does.",
        )
        .await
        .expect("later player message");

        // The fact is recalled after compaction, and what the model was shown
        // for that question held it only in the summary.
        let question = "What is my missing sister's name? Reply with the name only.";
        let recall = game
            .player_message(member.clone(), question)
            .await
            .expect("the recall turn");
        let Content::Text(answer) = recall.content else {
            panic!("the player agent did not answer in words: {recall:?}");
        };
        assert!(
            answer.to_uppercase().contains("MARIBEL"),
            "the fact was lost after compaction: {answer}"
        );
        let chat_id = store
            .agent_chat(member.agent_id)
            .await
            .expect("chat should resolve")
            .chat_id();
        let summary = store
            .latest_summary_for_chat(chat_id)
            .await
            .expect("summary should load")
            .expect("a compaction must have run");
        assert!(
            summary.content.to_uppercase().contains("MARIBEL"),
            "the summary dropped an early fact it should retain: {}; actual model prompts: {:#?}",
            summary.content,
            observed_prompts
                .lock()
                .unwrap()
                .iter()
                .map(|observed| &observed.prompt)
                .collect::<Vec<_>>()
        );

        // Copy the request out and release the capture lock: the model's
        // prompt observer takes it for any inference still running.
        let shown = {
            let prompts = observed_prompts.lock().unwrap();
            prompts
                .iter()
                .rev()
                .find(|observed| {
                    matches!(observed.request.messages.last().map(|message| &message.content),
                        Some(MessageContent::Text(text)) if text == question)
                })
                .expect("the recall question reached the model")
                .request
                .clone()
        };
        // The recorded request must contain the stored summary, and the fact
        // must occur nowhere outside it. Its position in the message list
        // does not affect whether recall proves the summary supplied it.
        let text_of = |message: &Message| match &message.content {
            MessageContent::Text(text) => text.to_uppercase(),
            other => format!("{other:?}").to_uppercase(),
        };
        let summary_text = summary.content.to_uppercase();
        assert!(
            shown
                .messages
                .iter()
                .any(|message| text_of(message).contains(&summary_text)),
            "the recorded request did not contain the stored summary: {shown:#?}"
        );
        assert!(
            !shown.messages.iter().any(|message| text_of(message)
                .replace(&summary_text, "")
                .contains("MARIBEL")),
            "context outside the summary still held the fact, so recall did not need the summary: {shown:#?}"
        );
        assert_no_rejected_output(&store).await;
        game.shutdown().await.unwrap();
    }
}
