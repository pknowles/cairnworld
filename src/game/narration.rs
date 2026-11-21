//! The GM ends every turn with exactly one narrate tool, which says who
//! perceives what. The four tools differ only in their audience arguments, so
//! the choice of audience is a tool-call shape the model is trained on rather
//! than a convention in free text. Each text is recorded once and delivered to
//! its validated recipients.

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use schemars::{JsonSchema, schema_for};
use serde::Deserialize;

use super::Game;
use crate::{
    agent::{self, Budget, CallContext},
    llm::{Backend, Message, Role, ToolDefinition},
    prompts,
    store::{ActionOutcome, Approval, Narration, NarrationText, PendingAction},
    tools::{Tool, ToolFuture, ToolOutcome},
};

/// Where the GM's narration goes, and what must be settled before it.
pub(super) struct NarrationScope {
    pub world_id: i64,
    /// The interaction group being narrated, whose GM is narrating: it reaches only the
    /// characters in it when the narrate call is made.
    pub interaction_group_id: i64,
    /// The character whose action or arrival is being narrated, when there is
    /// one. Only then is `narrate_actor_and_others` available.
    pub actor: Option<i64>,
    /// The actions the GM was presented this turn: the one it is judging and any
    /// reactions it asked for. Each must be approved or rejected before
    /// narrating. The list grows during the turn.
    pub presented: PresentedActions,
}

/// Actions presented to the GM in one turn, shared by the tools that resolve
/// and narrate them.
pub(super) type PresentedActions = Arc<Mutex<Vec<PendingAction>>>;

/// Records a rejection's reason as the narration of an ask.
pub(super) type RejectionNotice = Arc<dyn Fn(&str) + Send + Sync>;

/// The narrate tools of one GM turn, and the narration its call captured.
pub(super) struct NarrationTools {
    pub tools: Vec<Tool>,
    /// What the narrate call said.
    captured: Arc<Mutex<Option<Draft>>>,
    /// Whether the game shares one detailed account among the player characters.
    shares: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Answer {
    action_id: i64,
    answer: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NarrateInteractionGroup {
    text: String,
    #[serde(default)]
    exclude_character_ids: Vec<i64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NarrateActorAndOthers {
    actor_text: String,
    others_text: String,
    #[serde(default)]
    exclude_character_ids: Vec<i64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NarrateCharacters {
    character_ids: Vec<i64>,
    text: String,
}

/// A narrate call's texts and every character it names, before validation
/// against the interaction group.
struct Draft {
    named: Vec<i64>,
    texts: Vec<NarrationText>,
    /// Addressed to chosen characters, so never shared beyond them.
    private: bool,
    /// The characters in the interaction group when the GM narrated; they perceive it wherever they are by
    /// the time it is delivered.
    audience: Vec<i64>,
}

fn nonempty(text: &str) -> Result<()> {
    ensure!(!text.trim().is_empty(), "narration text is empty");
    Ok(())
}

fn interaction_group_draft(arguments: &str) -> Result<Draft> {
    let call: NarrateInteractionGroup =
        serde_json::from_str(arguments).context("parsing narrate_group arguments")?;
    nonempty(&call.text)?;
    Ok(Draft {
        named: call.exclude_character_ids.clone(),
        texts: vec![NarrationText {
            text: call.text,
            only: None,
            except: call.exclude_character_ids,
        }],
        private: false,
        audience: Vec::new(),
    })
}

fn actor_and_others_draft(arguments: &str, actor: i64) -> Result<Draft> {
    let call: NarrateActorAndOthers =
        serde_json::from_str(arguments).context("parsing narrate_actor_and_others arguments")?;
    nonempty(&call.actor_text)?;
    nonempty(&call.others_text)?;
    let mut except = call.exclude_character_ids.clone();
    except.push(actor);
    Ok(Draft {
        named: call.exclude_character_ids.clone(),
        texts: vec![
            NarrationText {
                text: call.actor_text,
                only: Some(vec![actor]),
                except: call.exclude_character_ids,
            },
            NarrationText {
                text: call.others_text,
                only: None,
                except,
            },
        ],
        private: false,
        audience: Vec::new(),
    })
}

fn nothing_draft(arguments: &str) -> Result<Draft> {
    let arguments: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(arguments).context("parsing narrate_nothing arguments")?;
    ensure!(arguments.is_empty(), "narrate_nothing takes no arguments");
    Ok(Draft {
        named: Vec::new(),
        texts: Vec::new(),
        private: false,
        audience: Vec::new(),
    })
}

/// Turns one narrate tool's arguments into its texts.
type Parse = Arc<dyn Fn(&str) -> Result<Draft> + Send + Sync>;

fn characters_draft(arguments: &str) -> Result<Draft> {
    let call: NarrateCharacters =
        serde_json::from_str(arguments).context("parsing narrate_characters arguments")?;
    nonempty(&call.text)?;
    ensure!(
        !call.character_ids.is_empty(),
        "narrate_characters needs at least one character"
    );
    Ok(Draft {
        named: call.character_ids.clone(),
        texts: vec![NarrationText {
            text: call.text,
            only: Some(call.character_ids),
            except: Vec::new(),
        }],
        private: true,
        audience: Vec::new(),
    })
}

impl NarrationTools {
    pub fn new<B>(game: &Arc<Game<B>>, scope: NarrationScope) -> Result<Self>
    where
        B: Backend + Send + Sync + 'static,
    {
        let prompts = prompts::current()?;
        let tools = &prompts.gm.tools;
        let captured = Arc::new(Mutex::new(None));
        let scope = Arc::new(scope);
        let tool = |definition: ToolDefinition, parse: Parse| {
            narration_tool(game, definition, &scope, &captured, parse)
        };
        let mut narrate = vec![
            tool(
                tools.tool(
                    "narrate_group",
                    schema(schema_for!(NarrateInteractionGroup)),
                )?,
                Arc::new(interaction_group_draft),
            ),
            tool(
                tools.tool("narrate_characters", schema(schema_for!(NarrateCharacters)))?,
                Arc::new(characters_draft),
            ),
            tool(
                tools.tool("narrate_nothing", prompts::no_arguments())?,
                Arc::new(nothing_draft),
            ),
        ];
        if let Some(actor) = scope.actor {
            narrate.insert(
                1,
                tool(
                    tools.tool(
                        "narrate_actor_and_others",
                        schema(schema_for!(NarrateActorAndOthers)),
                    )?,
                    Arc::new(move |arguments| actor_and_others_draft(arguments, actor)),
                ),
            );
        }
        Ok(Self {
            tools: narrate,
            captured,
            shares: game.rules.characters_share_narration,
        })
    }

    /// The tools for judging an `ask_gm`, a question to the GM: its one answer
    /// approves the question and reaches only the asker.
    pub fn asking<B>(game: &Arc<Game<B>>, scope: NarrationScope) -> Result<Self>
    where
        B: Backend + Send + Sync + 'static,
    {
        let definition = prompts::current()?
            .gm
            .tools
            .tool("answer", schema(schema_for!(Answer)))?;
        let asker = scope.actor.context("an ask has an asking character")?;
        let captured = Arc::new(Mutex::new(None));
        let game_for_tool = Arc::clone(game);
        let captured_for_tool = Arc::clone(&captured);
        let scope = Arc::new(scope);
        let answer = Tool::ending(definition, move |context| {
            let arguments = context.arguments.to_string();
            let tool_execution_id = context.tool_execution_id;
            let game = Arc::clone(&game_for_tool);
            let captured = Arc::clone(&captured_for_tool);
            let scope = Arc::clone(&scope);
            Box::pin(async move {
                let call: Answer =
                    match serde_json::from_str(&arguments).context("parsing answer arguments") {
                        Ok(call) => call,
                        Err(error) => return Ok(ToolOutcome::rejected(error)),
                    };
                if let Err(error) = nonempty(&call.answer) {
                    return Ok(ToolOutcome::rejected(error));
                }
                let pending = scope
                    .presented
                    .lock()
                    .expect("presented actions lock poisoned")
                    .first()
                    .cloned()
                    .context("an ask is presented")?;
                if call.action_id != pending.id {
                    return Ok(ToolOutcome::Rejected(format!(
                        "Tool arguments were rejected: the question is action {}, not {}",
                        pending.id, call.action_id
                    )));
                }
                let resolved = game
                    .store
                    .resolve_pending_action(
                        pending.gm_agent_id,
                        pending.world_id,
                        pending.id,
                        tool_execution_id,
                        "approved",
                        &Approval::default(),
                    )
                    .await
                    .with_context(|| format!("answering action {}", pending.id))?;
                if let ActionOutcome::Rejected(_) = resolved.outcome {
                    return Ok(ToolOutcome::Rejected(format!(
                        "Tool arguments were rejected: action {} was already rejected, it cannot now be answered",
                        pending.id
                    )));
                }
                game.world(pending.world_id)?
                    .publish(crate::inspection::DevEvent::Changed {
                        chat_turn_id: Some(pending.chat_turn_id),
                        inference_id: None,
                    });
                *captured.lock().expect("narration lock poisoned") = Some(Draft {
                    named: Vec::new(),
                    texts: vec![NarrationText {
                        text: call.answer,
                        only: Some(vec![asker]),
                        except: Vec::new(),
                    }],
                    private: true,
                    audience: vec![asker],
                });
                Ok(ToolOutcome::Completed("Answered.".to_string()))
            }) as ToolFuture
        });
        Ok(Self {
            tools: vec![answer],
            captured,
            shares: false,
        })
    }

    /// Tells the asker why their ask was rejected: a rejected ask is narrated by
    /// nobody, and the reason is for the asker alone.
    pub fn rejection_notice(&self, asker: i64) -> RejectionNotice {
        let captured = Arc::clone(&self.captured);
        Arc::new(move |reason| {
            *captured.lock().expect("narration lock poisoned") = Some(Draft {
                named: Vec::new(),
                texts: vec![NarrationText {
                    text: reason.to_string(),
                    only: Some(vec![asker]),
                    except: Vec::new(),
                }],
                private: true,
                audience: vec![asker],
            });
        })
    }

    /// What the GM tells itself when it answers in plain text.
    pub fn reminder(&self) -> Result<String> {
        let names: Vec<String> = self
            .tools
            .iter()
            .map(|tool| tool.definition().name)
            .collect();
        prompts::fill(
            &prompts::current()?.gm.narrate_reminder,
            &[("tools", &names.join(", "))],
        )
    }

    /// The narration the GM's call captured, to deliver in `group_id` from
    /// `chat_turn_id`. A turn that ended through a narrate tool always has one.
    pub fn finish(
        &self,
        (interaction_group_id, chat_turn_id): (i64, i64),
        inference_id: i64,
        actor: Option<i64>,
    ) -> Result<Narration> {
        let Draft {
            texts,
            private,
            audience,
            ..
        } = self
            .captured
            .lock()
            .expect("narration lock poisoned")
            .take()
            .context("the GM's turn ended without a narrate call")?;
        Ok(Narration {
            interaction_group_id,
            inference_id,
            chat_turn_id,
            actor,
            audience,
            opens_scene: false,
            players_share: self.shares && !private,
            texts,
        })
    }
}

fn schema(schema: schemars::Schema) -> serde_json::Value {
    serde_json::to_value(schema).expect("narration schema should serialize")
}

fn narration_tool<B>(
    game: &Arc<Game<B>>,
    definition: ToolDefinition,
    scope: &Arc<NarrationScope>,
    captured: &Arc<Mutex<Option<Draft>>>,
    parse: Parse,
) -> Tool
where
    B: Backend + Send + Sync + 'static,
{
    let game = Arc::clone(game);
    let scope = Arc::clone(scope);
    let captured = Arc::clone(captured);
    Tool::terminal(definition, move |context| {
        let arguments = context.arguments.to_string();
        let game = Arc::clone(&game);
        let scope = Arc::clone(&scope);
        let captured = Arc::clone(&captured);
        let parse = Arc::clone(&parse);
        Box::pin(async move {
            let mut draft = match parse(&arguments) {
                Ok(draft) => draft,
                Err(error) => return Ok(ToolOutcome::rejected(error)),
            };
            let present = game
                .store
                .interaction_group_character_ids(scope.interaction_group_id)
                .await?;
            let addressed = draft
                .texts
                .iter()
                .flat_map(|text| text.only.iter().flatten());
            if let Some(stranger) = draft
                .named
                .iter()
                .chain(addressed)
                .find(|id| !present.contains(id))
            {
                return Ok(ToolOutcome::Rejected(format!(
                    "Tool arguments were rejected: character {stranger} is not in this group"
                )));
            }
            let presented: Vec<i64> = scope
                .presented
                .lock()
                .expect("presented actions lock poisoned")
                .iter()
                .map(|action| action.id)
                .collect();
            for action_id in presented {
                if game
                    .store
                    .has_pending_action(scope.world_id, action_id)
                    .await?
                {
                    return Ok(ToolOutcome::Rejected(format!(
                        "Tool arguments were rejected: action {action_id} is not yet approved or rejected; resolve it before narrating"
                    )));
                }
            }
            let nothing = draft.texts.is_empty();
            draft.audience = present;
            *captured.lock().expect("narration lock poisoned") = Some(draft);
            Ok(ToolOutcome::Completed(
                if nothing {
                    "Nothing narrated."
                } else {
                    "Narration recorded."
                }
                .to_string(),
            ))
        }) as ToolFuture
    })
}

impl<B> Game<B>
where
    B: Backend + Send + Sync + 'static,
{
    /// One GM turn on an interaction group, ended by a narrate tool: the GM is shown the
    /// interaction group's scene, told `request`, and the narration its narrate call chose
    /// comes back for the caller to deliver.
    pub(super) async fn narration_turn(
        self: &Arc<Self>,
        interaction_group_id: i64,
        scope: NarrationScope,
        (request, extra_tools): (String, &[Tool]),
        chat_turn_id: i64,
        budget: &Budget,
        call: &CallContext,
    ) -> Result<Narration> {
        let world = self.world(scope.world_id)?;
        let chat = self
            .store
            .interaction_group_chat(interaction_group_id)
            .await?;
        let scene = self
            .store
            .gm_scene(scope.world_id, chat.chat_id())
            .await
            .context("loading the interaction interaction group GM's scene")?;
        let scene_packet = Self::gm_packet(&scene)?;
        let role = Message::text(Role::System, &prompts::current()?.gm.role);
        let actor = scope.actor;
        let narrate = NarrationTools::new(self, scope)?;
        let reminder = narrate.reminder()?;
        let tools: Vec<Tool> = extra_tools.iter().chain(&narrate.tools).cloned().collect();
        self.store
            .append_instruction(chat, &Message::text(Role::User, request), chat_turn_id)
            .await
            .context("storing the GM's narration request")?;
        let settled = self
            .complete_turn(
                budget,
                call,
                agent::AgentTurn {
                    events: world.events.clone(),
                    chat,
                    static_messages: &[role],
                    dynamic_context: agent::DynamicContext::Fixed(&[scene_packet.as_str()]),
                    tools: &tools,
                    terminal_reminder: Some(&reminder),
                    sampling: self.sampling.clone(),
                    model: &self.model,
                    perceiver: None,
                },
            )
            .await
            .context("asking the interaction interaction group GM to narrate")?;
        narrate.finish(
            (interaction_group_id, chat_turn_id),
            settled.inference_id,
            actor,
        )
    }

    pub(super) async fn deliver_narration(
        &self,
        world_id: i64,
        narration: &Narration,
    ) -> Result<()> {
        let world = self.world(world_id)?;
        self.store
            .append_interaction_group_narration(world_id, narration)
            .await
            .context("storing GM narration before the player agent follows up")?;
        // A player may disconnect while the GM resolves. The narration remains
        // stored for reload; active viewers receive this exact same text.
        let _no_live_viewers = world.broadcasts.send(crate::world::ChatChange::Entries);
        Ok(())
    }
}
