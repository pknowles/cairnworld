//! The location GM's judgement of a presented action. The GM's turn on the
//! acting character's interaction group approves or rejects the actions it was presented,
//! may ask other characters whether they intervene, may regroup characters, and
//! ends by narrating what happened.

use std::{
    future::Future,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, de::DeserializeOwned};

use super::{
    Game, NarrationScope, NarrationTools, PresentedActions, asked_question, moved_description, npc,
    rules,
};
use crate::{
    agent::{self, Budget, CallContext},
    inspection::DevEvent,
    llm::{Backend, Message, Role, ToolDefinition},
    prompts::{self, Prompts},
    store::{
        ActionOutcome, AgentChat, Approval, Decision, Hearing, InvalidHearing, MAX_PREFIX_CHARS,
        Narration, NoAttribute, PendingAction, ResolvedAction, SHORT_TURN_SECONDS, SaveRequest,
        Store,
    },
    tools::{self, MembershipChange, Tool, ToolOutcome, reject, rejection},
    world::ChatChange,
};

/// What an approval did to the character's place: nothing, put it there now (a move of a short
/// turn), or leave it for the move's end (a longer move, whose group changes wait with it).
#[derive(Clone, Copy)]
enum Moved {
    No,
    Now,
    Later,
}

/// An event the GM is told about that is not an action to decide: characters arriving, an
/// activity's result, an opening. `actor` is the character it is about, if any, and `moved` the
/// move that has just ended, which is what lets the GM regroup characters.
pub(super) struct GmEvent {
    pub world_id: i64,
    pub interaction_group_id: i64,
    pub chat_turn_id: i64,
    pub actor: Option<i64>,
    pub moved: Option<PendingAction>,
}

/// What starts the GM's turn.
#[derive(Clone, Copy)]
pub(super) enum ArbitrationRequest<'a> {
    /// The action itself, as its actor submitted it.
    Action { note: Option<&'a str> },
    /// The answers of the players it asked whether they intervene, completing a
    /// turn that waited for them.
    Answers { answers: &'a str },
    /// An event, with no action presented to decide: `text` is what the GM is told.
    Event {
        text: &'a str,
        actor: Option<i64>,
        interaction_group_id: i64,
    },
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct InterventionCheck {
    // The visible action id they may intervene in.
    action_id: i64,
    // The NPCs to ask.
    character_ids: Vec<i64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ApproveAction {
    // The visible action id to approve.
    action_id: i64,
    // The save the character must pass to complete the action, when there is one.
    #[serde(default)]
    required_save: Option<SaveRequest>,
    // How long it takes, in seconds: 60 is a minute, 3600 an hour, 86400 a day. At least 10.
    seconds: i64,
    // When to be asked about it before it ends, in seconds after it begins.
    check_after: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ApproveMove {
    // The visible action id to approve.
    action_id: i64,
    // The save the character must pass to complete the action, when there is one.
    #[serde(default)]
    required_save: Option<SaveRequest>,
    // Where in the location the character now is.
    position: String,
    // How long it takes, in seconds: 60 is a minute, 3600 an hour, 86400 a day. At least 10.
    seconds: i64,
    // When to be asked about it before it ends, in seconds after it begins.
    check_after: Option<i64>,
}

impl Approval {
    /// What the approval does to the character's place.
    fn moved(&self) -> Moved {
        match self {
            Self::Move { .. } if self.seconds() > SHORT_TURN_SECONDS => Moved::Later,
            Self::Move { .. } => Moved::Now,
            Self::Speech(_) | Self::Action { .. } => Moved::No,
        }
    }

    /// Whether this kind of approval is for the presented action.
    fn fit(&self, action: &PendingAction) -> Result<()> {
        let id = action.id;
        match (self, action.tool.as_str()) {
            (Self::Move { position, .. }, _) if position.trim().is_empty() => {
                reject("say where the character now is")
            }
            (Self::Speech(_), tool) if tool != "speak" => reject(format!(
                "approve_speech is for speech, and action {id} is not speech"
            )),
            (Self::Move { .. }, tool) if tool != "move" => reject(format!(
                "approve_move is for a move, and action {id} is not a move"
            )),
            (Self::Action { .. } | Self::Speech(_), "move") => reject(format!(
                "action {id} is a move: approve it with approve_move, saying where the character now is"
            )),
            _ => Ok(()),
        }
    }

    /// Validate the decision and report whether its duration was raised to a short turn.
    fn validate(&mut self, action: &PendingAction) -> Result<bool> {
        self.fit(action)?;
        if let Some(request) = self.required_save() {
            rules::check(request)?;
        }
        let raised = match self {
            Self::Action { seconds, .. } | Self::Move { seconds, .. }
                if *seconds < SHORT_TURN_SECONDS =>
            {
                *seconds = SHORT_TURN_SECONDS;
                true
            }
            _ => false,
        };
        let seconds = self.seconds();
        if let Some(check_after) = self.check_after()
            && !(seconds > SHORT_TURN_SECONDS && (1..seconds).contains(&check_after))
        {
            return reject(format!(
                "only what takes more than {SHORT_TURN_SECONDS} seconds is checked, after it begins and before it ends, and this takes {seconds}: change check_after, or leave it out"
            ));
        }
        Ok(raised)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ApproveSpeech {
    // The visible action id to approve.
    action_id: i64,
    // Characters who also hear it, by name.
    #[serde(default)]
    include: Vec<String>,
    // Characters who must not hear it, by name.
    #[serde(default)]
    exclude: Vec<String>,
    // A short phrase every hearer is shown before the words, such
    // as how or why only some of them can hear.
    #[serde(default)]
    #[schemars(length(max = MAX_PREFIX_CHARS))]
    prefix: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RejectAction {
    // The visible action id to reject.
    action_id: i64,
    // Why the action cannot happen as requested.
    reason: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SplitInteractionGroup {
    // The characters leaving this interaction group.
    character_ids: Vec<i64>,
    // A short phrase for the interaction group left behind: who and where, such as "Mara and Iris outside the hut".
    #[serde(rename = "current_group_name")]
    current_interaction_group_name: String,
    // A short phrase for the new interaction group: who and where.
    #[serde(rename = "new_group_name")]
    new_interaction_group_name: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct MoveToInteractionGroup {
    // The characters moving.
    character_ids: Vec<i64>,
    // The other interaction group at this location they join.
    #[serde(rename = "group_id")]
    interaction_group_id: i64,
    // A short phrase for the interaction group left behind: who and where.
    #[serde(rename = "current_group_name")]
    current_interaction_group_name: String,
    // A short phrase for the interaction group they join, with them in it: who and where.
    #[serde(rename = "joined_group_name")]
    joined_interaction_group_name: String,
}

impl<B> Game<B>
where
    B: Backend + Send + Sync + 'static,
{
    /// `note` adds circumstances the GM should weigh, such as replies composed
    /// at the same moment. `None` when the GM asked players whether they intervene
    /// and is waiting for them: it decides once they have answered
    /// (`decide_after_replies`).
    pub(super) async fn arbitrate(
        self: &Arc<Self>,
        pending: PendingAction,
        budget: Budget,
        call: CallContext,
        note: Option<&str>,
    ) -> Result<Option<Narration>> {
        self.arbitrate_request(pending, budget, call, ArbitrationRequest::Action { note })
            .await
    }

    pub(super) async fn arbitrate_request(
        self: &Arc<Self>,
        pending: PendingAction,
        budget: Budget,
        call: CallContext,
        request: ArbitrationRequest<'_>,
    ) -> Result<Option<Narration>> {
        let turn_call = call.child(pending.requesting_tool_execution_id);
        Arbitration::begin(self, pending, budget, request)
            .await?
            .run(request, (&call, &turn_call))
            .await
    }

    /// The GM's turn on an event: the same turn, with the same tools, as judging an action, but
    /// nothing is presented to decide. Returns what the GM narrated.
    pub(super) async fn event_turn(
        self: &Arc<Self>,
        event: GmEvent,
        request: &str,
        (budget, call): (Budget, &CallContext),
    ) -> Result<Narration> {
        let chat = self
            .store
            .interaction_group_chat(event.interaction_group_id)
            .await?;
        // What the turn is about, in the shape of the action it would otherwise judge: id 0
        // matches no action, and the call is the turn's own.
        let about = PendingAction {
            world_id: event.world_id,
            id: 0,
            chat_turn_id: event.chat_turn_id,
            requesting_tool_execution_id: 0,
            character_id: event.actor.unwrap_or_default(),
            gm_agent_id: chat.agent_id(),
            gm_chat_id: chat.chat_id(),
            tool: String::new(),
            args: String::new(),
        };
        let request = ArbitrationRequest::Event {
            text: request,
            actor: event.actor,
            interaction_group_id: event.interaction_group_id,
        };
        let turn = Arbitration::begin(self, about, budget, request).await?;
        if let Some(moved) = event.moved {
            turn.moves
                .lock()
                .expect("approved moves lock poisoned")
                .push(moved);
        }
        turn.run(request, (call, call))
            .await?
            .context("a turn with nothing presented waited for players")
    }
}

/// One GM turn judging a presented action, holding what its tools share.
struct Arbitration<B> {
    game: Arc<Game<B>>,
    pending: PendingAction,
    /// The actions the GM was presented this turn: the one it is judging and any
    /// reactions it asked for.
    presented: PresentedActions,
    budget: Budget,
    chat: AgentChat,
    /// The question, when the action is an `ask_gm` of the GM: it is answered to
    /// the asker or rejected, nothing else.
    question: Option<String>,
    narrate: NarrationTools,
    /// Records a rejection's reason as the answer to an ask.
    rejection_notice: Option<super::narration::RejectionNotice>,
    /// The acting character's name, empty when the turn is about no one.
    actor: String,
    /// The character the turn is about, whose action it judges or whose event it narrates.
    acting: Option<i64>,
    /// The acting character's interaction group when the turn began, whose GM this is. Its
    /// narration reaches the characters who remain in it.
    interaction_group_id: i64,
    /// Who was in that interaction group when the turn began.
    members: Vec<i64>,
    /// The moves the GM approved this turn: the only way to change an interaction group.
    moves: Mutex<Vec<PendingAction>>,
}

/// A character who proposed an action in answer to an intervention check.
struct Reaction {
    character_id: i64,
    name: String,
    execution_id: i64,
    tool: String,
    arguments: String,
    eagerness: u8,
}

/// Who an intervention check will ask, and whom it leaves out.
struct Asked {
    npcs: Vec<i64>,
    players: Vec<i64>,
    /// A sentence naming the characters not asked, or nothing.
    skipped: String,
}

impl<B> Arbitration<B>
where
    B: Backend + Send + Sync + 'static,
{
    async fn begin(
        game: &Arc<Game<B>>,
        pending: PendingAction,
        budget: Budget,
        request: ArbitrationRequest<'_>,
    ) -> Result<Arc<Self>> {
        let store = &game.store;
        let (acting, interaction_group_id) = Self::acting_in(store, &pending, request).await?;
        let chat = store.interaction_group_chat(interaction_group_id).await?;
        ensure!(
            chat.chat_id() == pending.gm_chat_id && chat.agent_id() == pending.gm_agent_id,
            "pending action {} names GM chat {} for agent {}, but its interaction group now uses chat {} for agent {}",
            pending.id,
            pending.gm_chat_id,
            pending.gm_agent_id,
            chat.chat_id(),
            chat.agent_id(),
        );
        let presented: PresentedActions = Arc::new(Mutex::new(
            Self::first_presented(store, &pending, request).await?,
        ));
        let question = match request {
            ArbitrationRequest::Action { .. } => asked_question(&pending),
            ArbitrationRequest::Answers { .. } | ArbitrationRequest::Event { .. } => None,
        };
        let scope = NarrationScope {
            world_id: pending.world_id,
            interaction_group_id,
            actor: acting,
            presented: Arc::clone(&presented),
        };
        let narrate = if question.is_some() {
            NarrationTools::asking(game, scope)?
        } else {
            NarrationTools::new(game, scope)?
        };
        let rejection_notice = question
            .is_some()
            .then(|| narrate.rejection_notice(pending.character_id));
        let actor = match acting {
            Some(character_id) => store.character_name(character_id).await?,
            None => String::new(),
        };
        Ok(Arc::new(Self {
            game: Arc::clone(game),
            pending,
            presented,
            budget,
            chat,
            question,
            narrate,
            rejection_notice,
            actor,
            acting,
            interaction_group_id,
            members: store
                .interaction_group_character_ids(interaction_group_id)
                .await?,
            moves: Mutex::new(Vec::new()),
        }))
    }

    /// The character the turn is about, if any, and the interaction group whose GM it is.
    async fn acting_in(
        store: &Store,
        pending: &PendingAction,
        request: ArbitrationRequest<'_>,
    ) -> Result<(Option<i64>, i64)> {
        Ok(match request {
            ArbitrationRequest::Event {
                actor,
                interaction_group_id,
                ..
            } => (actor, interaction_group_id),
            ArbitrationRequest::Action { .. } | ArbitrationRequest::Answers { .. } => (
                Some(pending.character_id),
                store
                    .character_interaction_group_id(pending.character_id)
                    .await
                    .context(
                        "resolving acting character's interaction interaction group for arbitration",
                    )?,
            ),
        })
    }

    /// The actions the GM is presented when the turn begins.
    async fn first_presented(
        store: &Store,
        pending: &PendingAction,
        request: ArbitrationRequest<'_>,
    ) -> Result<Vec<PendingAction>> {
        let mut first = vec![pending.clone()];
        match request {
            ArbitrationRequest::Action { .. } => {}
            ArbitrationRequest::Answers { .. } => {
                first.extend(store.reactions_to(pending.world_id, pending.id).await?);
            }
            ArbitrationRequest::Event { .. } => first.clear(),
        }
        Ok(first)
    }

    fn asking(&self) -> bool {
        self.question.is_some()
    }

    /// Run the GM's turn. `None` when the GM asked players whether they
    /// intervene and is waiting for them.
    async fn run(
        self: &Arc<Self>,
        request: ArbitrationRequest<'_>,
        (call, turn_call): (&CallContext, &CallContext),
    ) -> Result<Option<Narration>> {
        let (pending, store) = (&self.pending, &self.game.store);
        let (tools, reminder) = self.tools()?;
        let scene = store
            .gm_scene(pending.world_id, pending.gm_chat_id)
            .await
            .context("loading interaction interaction group GM scene for prompt")?;
        let scene_packet = Game::<B>::gm_packet(&scene)?;
        let prompts = prompts::current()?;
        let role = Message::text(
            Role::System,
            if self.asking() {
                &prompts.gm.ask_role
            } else {
                &prompts.gm.role
            },
        );
        store
            .append_instruction(
                self.chat,
                &self.request_message(&prompts, request)?,
                pending.chat_turn_id,
            )
            .await
            .with_context(|| format!("storing arbitration event for action {}", pending.id))?;
        let settled = self
            .game
            .complete_turn(
                &self.budget,
                turn_call,
                agent::AgentTurn {
                    events: self.game.world(pending.world_id)?.events.clone(),
                    chat: self.chat,
                    static_messages: &[role],
                    dynamic_context: agent::DynamicContext::Fixed(&[scene_packet.as_str()]),
                    tools: &tools,
                    terminal_reminder: reminder.as_deref(),
                    sampling: self.game.sampling.clone(),
                    model: &self.game.model,
                    // An answer tells the asker only what they perceived.
                    perceiver: self.asking().then_some(pending.character_id),
                },
            )
            .await
            .with_context(|| format!("arbitrating action {}", pending.id))?;
        // The check asked players: the GM decides when they have answered.
        if store.has_open_replies(pending.world_id, pending.id).await? {
            return Ok(None);
        }
        let narration = self.narration(settled.inference_id).await?;
        self.narrate_arrivals(call).await?;
        Ok(Some(narration))
    }

    /// Characters who left this interaction group are in interaction groups with GMs of their own, each of which narrates
    /// the arrival to its own interaction group, as this GM narrates the departure to the characters who
    /// remain.
    async fn narrate_arrivals(&self, call: &CallContext) -> Result<()> {
        let store = &self.game.store;
        let Some(mover) = self
            .moves
            .lock()
            .expect("approved moves lock poisoned")
            .first()
            .cloned()
        else {
            return Ok(());
        };
        let prompts = prompts::current()?;
        let mut arrivals: Vec<(i64, Vec<i64>)> = Vec::new();
        for &character_id in &self.members {
            let interaction_group_id = store.character_interaction_group_id(character_id).await?;
            if interaction_group_id == self.interaction_group_id {
                continue;
            }
            match arrivals
                .iter_mut()
                .find(|(interaction_group, _)| *interaction_group == interaction_group_id)
            {
                Some((_, arrived)) => arrived.push(character_id),
                None => arrivals.push((interaction_group_id, vec![character_id])),
            }
        }
        for (interaction_group_id, arrived) in arrivals {
            let names = store.character_names(&arrived).await?.join(", ");
            let request = prompts::fill(
                &prompts.gm.arrival_request,
                &[
                    ("actor", &store.character_name(mover.character_id).await?),
                    ("description", &moved_description(&mover)?),
                    ("arrived", &names),
                ],
            )?;
            // The arrival's own turn has no moves, so it narrates no arrivals in turn.
            let narration = Box::pin(
                self.game.event_turn(
                    GmEvent {
                        world_id: mover.world_id,
                        interaction_group_id,
                        chat_turn_id: mover.chat_turn_id,
                        actor: arrived
                            .contains(&mover.character_id)
                            .then_some(mover.character_id),
                        moved: None,
                    },
                    &request,
                    (self.budget.clone(), call),
                ),
            )
            .await?;
            self.game
                .deliver_narration(mover.world_id, &narration)
                .await?;
        }
        Ok(())
    }

    fn request_message(
        &self,
        prompts: &Prompts,
        request: ArbitrationRequest<'_>,
    ) -> Result<Message> {
        let action_id = self.pending.id.to_string();
        let text = match (&self.question, request) {
            (_, ArbitrationRequest::Event { text, .. }) => text.to_string(),
            (_, ArbitrationRequest::Answers { answers }) => prompts::fill(
                &prompts.gm.answers_request,
                &[("action_id", &action_id), ("answers", answers)],
            )?,
            (Some(question), _) => prompts::fill(
                &prompts.gm.ask_request,
                &[
                    ("actor", &self.actor),
                    ("action_id", &action_id),
                    ("question", &serde_json::to_string(question)?),
                ],
            )?,
            (None, ArbitrationRequest::Action { note }) => prompts::fill(
                &prompts.gm.action_request,
                &[
                    ("actor", &self.actor),
                    ("action_id", &action_id),
                    ("tool", &self.pending.tool),
                    ("arguments", &self.pending.args),
                    (
                        "note",
                        &note.map(|note| format!(" {note}")).unwrap_or_default(),
                    ),
                ],
            )?,
        };
        Ok(Message::text(Role::User, text))
    }

    /// What the GM's narrate call said, delivered to those who perceived it.
    async fn narration(&self, inference_id: i64) -> Result<Narration> {
        let (pending, store) = (&self.pending, &self.game.store);
        // The GM narrated to the interaction group as it was when the move happened; any regrouping applied
        // when the turn ended.
        let mut narration = self.narrate.finish(
            (self.interaction_group_id, pending.chat_turn_id),
            inference_id,
            self.acting,
        )?;
        // The GM saw what was said; only those who heard it are told how the
        // GM describes it. Speech that was not delivered was heard by no one,
        // so only its speaker is told what became of it.
        match store
            .speech_audience(pending.requesting_tool_execution_id)
            .await?
        {
            None if pending.tool == "speak" => {
                narration.restrict_to(vec![pending.character_id]);
            }
            Some(audience) => narration.restrict_to(audience),
            None => {}
        }
        Ok(narration)
    }

    /// The GM's tools for this turn and, when it must end with a narrate call,
    /// the reminder to do so.
    fn tools(self: &Arc<Self>) -> Result<(Vec<Tool>, Option<String>)> {
        let prompts = prompts::current()?;
        let reject = self.tool(
            &prompts,
            "reject_action",
            |this, rejection: RejectAction, id| async move { this.reject(rejection, id).await },
        )?;
        if self.asking() {
            // Rejecting an ask is all the GM has to do with it.
            return Ok((
                vec![self.narrate.tools[0].clone(), reject.into_ending()],
                None,
            ));
        }
        // Approving speech is a tool of its own, so approving anything else offers no
        // speech options to fill in (experiments/0008-attempt-misuse.md).
        let tools =
            [
                self.tool(
                    &prompts,
                    "approve_action",
                    |this, approval: ApproveAction, id| async move {
                        let approving = Approval::Action {
                            seconds: approval.seconds,
                            check_after: approval.check_after,
                            required_save: approval.required_save,
                        };
                        this.approve(approval.action_id, approving, id).await
                    },
                )?,
                self.tool(
                    &prompts,
                    "approve_speech",
                    |this, approval: ApproveSpeech, id| async move {
                        let hearing = Hearing {
                            include: approval.include,
                            exclude: approval.exclude,
                            prefix: approval.prefix,
                        };
                        this.approve(approval.action_id, Approval::Speech(hearing), id)
                            .await
                    },
                )?,
                self.tool(
                    &prompts,
                    "approve_move",
                    |this, approval: ApproveMove, id| async move {
                        let approving = Approval::Move {
                            position: approval.position,
                            seconds: approval.seconds,
                            check_after: approval.check_after,
                            required_save: approval.required_save,
                        };
                        this.approve(approval.action_id, approving, id).await
                    },
                )?,
                reject,
                self.tool(
                    &prompts,
                    "split_group",
                    |this, split: SplitInteractionGroup, _| async move { this.split(split).await },
                )?,
                self.tool(
                    &prompts,
                    "move_to_group",
                    |this, moving: MoveToInteractionGroup, _| async move {
                        this.move_to_interaction_group(moving).await
                    },
                )?,
            ]
            .into_iter()
            .chain(super::activity::tools(&self.game, self.members.clone())?)
            .chain(super::rules::tools(&self.game, self.members.clone())?)
            .chain([self.tool(
                &prompts,
                "intervention_check",
                |this, check: InterventionCheck, id| async move {
                    this.intervention_check(check, id).await
                },
            )?])
            .chain(self.narrate.tools.iter().cloned())
            .collect();
        Ok((tools, Some(self.narrate.reminder()?)))
    }

    /// One of the GM's tools, running `run` on this turn with its parsed
    /// arguments and the call's tool_execution id.
    fn tool<A, Fut>(
        self: &Arc<Self>,
        prompts: &Prompts,
        name: &str,
        run: impl Fn(Arc<Self>, A, i64) -> Fut + Send + Sync + 'static,
    ) -> Result<Tool>
    where
        A: DeserializeOwned + JsonSchema,
        Fut: Future<Output = Result<ToolOutcome>> + Send + 'static,
    {
        let schema = serde_json::to_value(schema_for!(A)).expect("a tool's schema serializes");
        let definition: ToolDefinition = prompts.gm.tools.tool(name, schema)?;
        let this = Arc::clone(self);
        Ok(Tool::typed(definition, move |arguments, execution_id| {
            run(Arc::clone(&this), arguments, execution_id)
        }))
    }

    /// The action with this id among those presented to the GM this turn.
    fn presented_action(&self, id: i64, verb: &str) -> Result<PendingAction> {
        let presented = self
            .presented
            .lock()
            .expect("presented actions lock poisoned");
        match presented.iter().find(|action| action.id == id) {
            Some(action) => Ok(action.clone()),
            None => {
                let ids: Vec<String> = presented
                    .iter()
                    .map(|action| action.id.to_string())
                    .collect();
                reject(format!(
                    "GM {verb} action {id} but was presented action {}",
                    ids.join(", ")
                ))
            }
        }
    }

    /// What the GM reads last in a decision's result: the presented actions
    /// still waiting for its decision, or that it can narrate once none are.
    async fn next_step(&self, moved: Moved) -> Result<String> {
        let ids: Vec<i64> = self
            .presented
            .lock()
            .expect("presented actions lock poisoned")
            .iter()
            .map(|action| action.id)
            .collect();
        let mut undecided = Vec::new();
        for id in ids {
            if self
                .game
                .store
                .has_pending_action(self.pending.world_id, id)
                .await?
            {
                undecided.push(id.to_string());
            }
        }
        let prompts = prompts::current()?;
        if undecided.is_empty() {
            Ok(match moved {
                Moved::Now => prompts.gm.move_next.clone(),
                Moved::Later => prompts.gm.move_begun_next.clone(),
                Moved::No => prompts.gm.narrate_next.clone(),
            })
        } else {
            prompts::fill(
                &prompts.gm.decide_next,
                &[("actions", &format!("action {}", undecided.join(", ")))],
            )
        }
    }

    /// Approving and rejecting both resolve the same pending action.
    /// resolve_pending_action's transaction is the sole authority (design.md:
    /// "They cannot be approved twice") - no caller-side flag mirrors that
    /// durable state. Each tool compares the decision it requested against the
    /// decision resolve_pending_action actually returns (freshly applied or
    /// already resolved by an earlier call in this same turn): a match reports
    /// that recorded outcome, a mismatch is an ordinary tool rejection
    /// describing the existing resolution, not an error - a later rejection
    /// reason can never replace an earlier approval's result, or vice versa.
    async fn approve(
        &self,
        action_id: i64,
        mut approval: Approval,
        tool_execution_id: i64,
    ) -> Result<ToolOutcome> {
        let pending = self.presented_action(action_id, "approved")?;
        let raised = approval.validate(&pending)?;
        let resolved = self
            .game
            .store
            .resolve_pending_action(
                pending.gm_agent_id,
                pending.world_id,
                action_id,
                tool_execution_id,
                "approved",
                &approval,
            )
            .await
            // Nothing was resolved for an invalid hearing or a save the character cannot
            // make, so the GM may try again.
            .map_err(|error| match error.downcast::<InvalidHearing>() {
                Ok(invalid) => rejection(invalid.to_string()),
                Err(error) => match error.downcast::<NoAttribute>() {
                    Ok(missing) => rejection(missing.to_string()),
                    Err(error) => error.context(format!("approving action {action_id}")),
                },
            })?;
        let world = self.game.world(pending.world_id)?;
        if !resolved.heard_by.is_empty() {
            let _no_live_viewers = world.broadcasts.send(ChatChange::Entries);
        }
        world.publish(DevEvent::Changed {
            chat_turn_id: Some(pending.chat_turn_id),
            inference_id: None,
        });
        // A move tried and not managed leaves the character where it was.
        let moved = if resolved.save_failed {
            Moved::No
        } else {
            approval.moved()
        };
        if matches!(moved, Moved::Now) && matches!(resolved.outcome, ActionOutcome::Applied(_)) {
            self.moves
                .lock()
                .expect("approved moves lock poisoned")
                .push(pending);
        }
        // The result is a report for the GM's later judgements; the acting
        // player's own call receives its own result.
        let next = self.next_step(moved).await?;
        let next = if raised {
            format!("{} {next}", prompts::current()?.gm.time_raised)
        } else {
            next
        };
        approval_result(action_id, resolved, next)
    }

    async fn reject(&self, rejection: RejectAction, tool_execution_id: i64) -> Result<ToolOutcome> {
        let pending = self.presented_action(rejection.action_id, "rejected")?;
        let action_id = pending.id;
        if rejection.reason.trim().is_empty() {
            return reject("GM rejection reason is empty");
        }
        let resolved = self
            .game
            .store
            .resolve_pending_action(
                pending.gm_agent_id,
                pending.world_id,
                action_id,
                tool_execution_id,
                &format!("rejected: {}", rejection.reason),
                &Approval::default(),
            )
            .await
            .with_context(|| format!("rejecting action {action_id}"))?;
        self.game
            .world(pending.world_id)?
            .publish(DevEvent::Changed {
                chat_turn_id: Some(pending.chat_turn_id),
                inference_id: None,
            });
        match resolved.outcome {
            ActionOutcome::Rejected(_) => {
                if let Some(notice) = &self.rejection_notice {
                    notice(&rejection.reason);
                }
                let next = if self.asking() {
                    String::new()
                } else {
                    format!(" {}", self.next_step(Moved::No).await?)
                };
                Ok(ToolOutcome::Completed(format!(
                    "Action {action_id} rejected: {}{next}",
                    rejection.reason
                )))
            }
            ActionOutcome::Applied(_) | ActionOutcome::Failed(_) => reject(format!(
                "action {action_id} was already approved, it cannot now be rejected"
            )),
        }
    }

    /// Interaction group changes follow an approved move and nothing else.
    fn ensure_moved(&self) -> Result<()> {
        if !self
            .moves
            .lock()
            .expect("approved moves lock poisoned")
            .is_empty()
        {
            return Ok(());
        }
        reject("a group changes only when a move is over")
    }

    async fn split(&self, split: SplitInteractionGroup) -> Result<ToolOutcome> {
        self.ensure_moved()?;
        let interaction_group_id = self
            .game
            .store
            .character_interaction_group_id(self.pending.character_id)
            .await?;
        Ok(ToolOutcome::PendingMembershipChange(MembershipChange {
            interaction_group_id,
            target_interaction_group_id: None,
            split: tools::SplitInteractionGroup {
                character_ids: split.character_ids,
                current_name: split.current_interaction_group_name,
                target_name: split.new_interaction_group_name,
                continue_with_character_id: None,
            },
        }))
    }

    async fn move_to_interaction_group(
        &self,
        moving: MoveToInteractionGroup,
    ) -> Result<ToolOutcome> {
        self.ensure_moved()?;
        let interaction_group_id = self
            .game
            .store
            .character_interaction_group_id(self.pending.character_id)
            .await?;
        Ok(ToolOutcome::PendingMembershipChange(MembershipChange {
            interaction_group_id,
            target_interaction_group_id: Some(moving.interaction_group_id),
            split: tools::SplitInteractionGroup {
                character_ids: moving.character_ids,
                current_name: moving.current_interaction_group_name,
                target_name: moving.joined_interaction_group_name,
                continue_with_character_id: None,
            },
        }))
    }

    /// Ask the named characters whether they intervene in the action: players
    /// are asked and awaited, NPCs decide now, and the strongest proposal is
    /// presented to the GM as a reaction to approve or reject.
    async fn intervention_check(
        &self,
        check: InterventionCheck,
        tool_execution_id: i64,
    ) -> Result<ToolOutcome> {
        let pending = &self.pending;
        let prompts = prompts::current()?;
        let asked = self.who_to_ask(&check).await?;
        // Every player is asked, and their deadlines start, before any
        // inference runs, so they think while the NPCs decide.
        let question = prompts::fill(
            &prompts.gm.intervention_request,
            &[
                ("actor", &self.actor),
                ("tool", &pending.tool),
                ("arguments", &pending.args),
            ],
        )?;
        let waiting_for = self.ask_players(&asked.players, &question).await?;
        let proposals = self
            .ask_npcs(asked.npcs, &question, tool_execution_id)
            .await?;
        let reports = self.present_reactions(proposals).await?;
        let skipped = asked.skipped;
        if !waiting_for.is_empty() {
            // The GM's turn ends here; it decides once they have answered.
            let waiting = prompts::fill(
                &prompts.gm.waiting_for,
                &[("names", &waiting_for.join(", "))],
            )?;
            return Ok(ToolOutcome::Waiting(
                format!("{} {waiting}{skipped}", reports.join(" "))
                    .trim_start()
                    .to_string(),
            ));
        }
        Ok(ToolOutcome::Completed(if reports.is_empty() {
            format!("Nobody intervenes in action {}.{skipped}", pending.id)
        } else {
            format!(
                "{} Approve or reject each, then decide action {}; a reaction does not stop it by itself.{skipped}",
                reports.join(" "),
                pending.id
            )
        }))
    }

    /// The characters of the check, sorted by how they are asked: NPCs decide
    /// now, players are asked and awaited, and the acting character is not asked.
    async fn who_to_ask(&self, check: &InterventionCheck) -> Result<Asked> {
        let (pending, store) = (&self.pending, &self.game.store);
        if check.action_id != pending.id {
            return reject(format!(
                "characters can only be asked about the presented action {}, not {}",
                pending.id, check.action_id
            ));
        }
        let interaction_group_id = store
            .character_interaction_group_id(pending.character_id)
            .await?;
        let all_npcs = store
            .interaction_group_npc_ids(interaction_group_id)
            .await?;
        let present = store
            .interaction_group_character_ids(interaction_group_id)
            .await?;
        if check.character_ids.is_empty() {
            return reject("name at least one character to ask");
        }
        let (mut npcs, mut players, mut not_asked) = (Vec::new(), Vec::new(), Vec::new());
        for &character_id in &check.character_ids {
            if !present.contains(&character_id) {
                return reject(format!("character {character_id} is not in this group"));
            }
            if npcs.contains(&character_id) || players.contains(&character_id) {
                continue;
            }
            if character_id == pending.character_id {
                not_asked.push((character_id, "taking the action"));
            } else if all_npcs.contains(&character_id) {
                npcs.push(character_id);
            } else {
                players.push(character_id);
            }
        }
        let mut skipped = Vec::new();
        for (character_id, why) in not_asked {
            let name = store.character_name(character_id).await?;
            skipped.push(format!("{name} ({why})"));
        }
        let skipped = if skipped.is_empty() {
            String::new()
        } else {
            format!(" Not asked: {}.", skipped.join(", "))
        };
        Ok(Asked {
            npcs,
            players,
            skipped,
        })
    }

    /// Ask each player; their names, whom the GM now waits for.
    async fn ask_players(&self, players: &[i64], question: &str) -> Result<Vec<String>> {
        let (pending, store) = (&self.pending, &self.game.store);
        let mut waiting_for = Vec::new();
        for &character_id in players {
            store
                .ask_player(
                    pending.world_id,
                    pending.id,
                    character_id,
                    question,
                    self.game.rules.player_response_timeout,
                )
                .await?;
            waiting_for.push(store.character_name(character_id).await?);
        }
        if !players.is_empty() {
            let _no_live_viewers = self
                .game
                .world(pending.world_id)?
                .broadcasts
                .send(ChatChange::Entries);
        }
        Ok(waiting_for)
    }

    /// Ask each NPC for its decision from its own history, recording each
    /// answer as a reaction; those that propose an action are returned.
    async fn ask_npcs(
        &self,
        npcs: Vec<i64>,
        question: &str,
        tool_execution_id: i64,
    ) -> Result<Vec<Reaction>> {
        let (game, pending) = (&self.game, &self.pending);
        let world = game.world(pending.world_id)?;
        let mut proposals = Vec::new();
        for character_id in npcs {
            self.budget
                .spend(0)
                .context("asking a character about an intervention")?;
            let chat = game.store.npc_chat(character_id).await?;
            let name = game.store.character_name(character_id).await?;
            game.store
                .append_instruction(
                    chat,
                    &Message::text(Role::User, question),
                    pending.chat_turn_id,
                )
                .await?;
            let agent_turn_id = game
                .store
                .start_agent_turn(
                    Some(pending.chat_turn_id),
                    chat,
                    Some(tool_execution_id),
                    None,
                )
                .await?;
            let mut inference_id = None;
            let (inference, call, decision) = match game
                .ask_npc(
                    &world,
                    chat,
                    (pending.chat_turn_id, agent_turn_id),
                    character_id,
                    &mut inference_id,
                )
                .await
            {
                Ok(answer) => answer,
                Err(error) => {
                    game.store
                        .fail_reaction(agent_turn_id, inference_id, &format!("{error:#}"))
                        .await?;
                    return Err(error.context(format!("asking {name} whether to intervene")));
                }
            };
            let execution_id = game
                .store
                .record_reaction(
                    chat,
                    agent_turn_id,
                    inference,
                    &call,
                    npc::decision_result(&decision),
                )
                .await?;
            if let Decision::Propose(proposal) = decision {
                proposals.push(Reaction {
                    character_id,
                    name,
                    execution_id,
                    tool: proposal.tool,
                    arguments: proposal.arguments,
                    eagerness: proposal.eagerness,
                });
            }
        }
        Ok(proposals)
    }

    /// Present the strongest proposals to the GM as actions to decide; as for
    /// any replies composed together, ties all stand. What the GM is told of each.
    async fn present_reactions(&self, proposals: Vec<Reaction>) -> Result<Vec<String>> {
        let pending = &self.pending;
        let top = proposals.iter().map(|reaction| reaction.eagerness).max();
        let mut reports = Vec::new();
        for reaction in proposals
            .into_iter()
            .filter(|reaction| Some(reaction.eagerness) == top)
        {
            let action = self
                .game
                .store
                .create_reaction_action(
                    pending.world_id,
                    reaction.character_id,
                    pending.chat_turn_id,
                    reaction.execution_id,
                    (&reaction.tool, &reaction.arguments),
                    Some(pending.id),
                )
                .await?;
            reports.push(format!(
                "{} proposes action {}: a `{}` request with arguments {}.",
                reaction.name, action.id, reaction.tool, reaction.arguments
            ));
            self.presented
                .lock()
                .expect("presented actions lock poisoned")
                .push(action);
        }
        Ok(reports)
    }
}

/// What the GM is told of an approval, followed by what it does next.
fn approval_result(action_id: i64, resolved: ResolvedAction, next: String) -> Result<ToolOutcome> {
    match resolved.outcome {
        // The GM saw the words in the request; it needs who heard them.
        ActionOutcome::Applied(_) if !resolved.heard_by.is_empty() => {
            Ok(ToolOutcome::Completed(format!(
                "Action {action_id} approved. Delivered as spoken to {}. {} {next}",
                resolved.heard_by.join(", "),
                prompts::current()?.gm.speech_conveyed
            )))
        }
        ActionOutcome::Applied(result) => {
            // What the action did, if it says: "approved: flour sack transferred".
            let done = result
                .strip_prefix("approved")
                .unwrap_or(&result)
                .trim_start_matches(':')
                .trim();
            let done = if done.is_empty() {
                String::new()
            } else {
                format!(" {done}.")
            };
            Ok(ToolOutcome::Completed(format!(
                "Action {action_id} approved.{done} {} {next}",
                prompts::current()?.gm.outcome_untold
            )))
        }
        ActionOutcome::Failed(reason) => Ok(ToolOutcome::Completed(format!(
            "Action {action_id} approved, but it could not be applied: {reason} {next}"
        ))),
        ActionOutcome::Rejected(_) => reject(format!(
            "action {action_id} was already rejected, it cannot now be approved"
        )),
    }
}
