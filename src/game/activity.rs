//! A character's long activity coming to its end or being replaced (design.md: Unified game time
//! and activities). The world worker runs each as chat turns of its own: the activity is
//! consumed first, so a failure leaves a visible failed turn instead of resolving it twice, and
//! then the interaction group's GM narrates the result.

use std::sync::Arc;

use anyhow::Result;
use schemars::{JsonSchema, schema_for};
use serde::Deserialize;

use super::{Game, arbitration::GmEvent, chat_turn::ChatTurn};
use crate::{
    llm::Backend,
    prompts,
    store::{Activity, PendingAction, Replacement, game_clock},
    tools::{Tool, ToolOutcome, reject},
};

/// The GM's tools for a character's time: its activity, where it is, and its effects.
pub(super) fn tools<B>(game: &Arc<Game<B>>, members: Vec<i64>) -> Result<Vec<Tool>>
where
    B: Backend + Send + Sync + 'static,
{
    Ok(vec![
        replace_activity_tool(game, members.clone())?,
        update_activity_check_time_tool(game, members.clone())?,
        update_position_tool(game, members.clone())?,
        add_effect_tool(game, members.clone())?,
        remove_effect_tool(game, members)?,
    ])
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReplaceActivity {
    // The character in this group who is busy from now.
    character_id: i64,
    // What the character is busy with, such as "unconscious" or "paralysed".
    description: String,
    // How long, in seconds: more than 10.
    seconds: i64,
}

/// The GM's tool for making a character of `members` busy, replacing what it was doing.
pub(super) fn replace_activity_tool<B>(game: &Arc<Game<B>>, members: Vec<i64>) -> Result<Tool>
where
    B: Backend + Send + Sync + 'static,
{
    let schema = serde_json::to_value(schema_for!(ReplaceActivity))?;
    let definition = prompts::current()?
        .gm
        .tools
        .tool("replace_activity", schema)?;
    let game = Arc::clone(game);
    Ok(Tool::typed(
        definition,
        move |replacement: ReplaceActivity, _| {
            let game = Arc::clone(&game);
            let members = members.clone();
            async move {
                let id = replacement.character_id;
                if !members.contains(&id) {
                    return reject(format!("character {id} is not in this group"));
                }
                if replacement.description.trim().is_empty() {
                    return reject("say what the character is busy with");
                }
                if replacement.seconds <= 10 {
                    return reject("an activity lasts more than 10 seconds");
                }
                let name = game.store.character_name(id).await?;
                let started = game
                    .store
                    .replace_activity(id, &replacement.description, replacement.seconds)
                    .await?;
                Ok(ToolOutcome::Completed(match started {
                    Replacement::Started { ends } => format!(
                        "{name} is busy until {} ({})",
                        game_clock(ends),
                        replacement.description
                    ),
                    Replacement::Queued => prompts::fill(
                        &prompts::current()?.gm.activity_queued,
                        &[("character", &name), ("activity", &replacement.description)],
                    )?,
                }))
            }
        },
    ))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdatePosition {
    // The character in this group who is somewhere else now.
    character_id: i64,
    // Where in the location the character now is.
    position: String,
}

/// The GM's tool for saying where a character of `members` now is, such as how far a move got
/// when something on the way stopped it.
pub(super) fn update_position_tool<B>(game: &Arc<Game<B>>, members: Vec<i64>) -> Result<Tool>
where
    B: Backend + Send + Sync + 'static,
{
    let schema = serde_json::to_value(schema_for!(UpdatePosition))?;
    let definition = prompts::current()?
        .gm
        .tools
        .tool("update_position", schema)?;
    let game = Arc::clone(game);
    Ok(Tool::typed(definition, move |update: UpdatePosition, _| {
        let game = Arc::clone(&game);
        let members = members.clone();
        async move {
            let id = update.character_id;
            if !members.contains(&id) {
                return reject(format!("character {id} is not in this group"));
            }
            if update.position.trim().is_empty() {
                return reject("say where the character now is");
            }
            let name = game.store.character_name(id).await?;
            game.store
                .set_character_position(id, &update.position)
                .await?;
            Ok(ToolOutcome::Completed(format!(
                "{name} is now {}",
                update.position
            )))
        }
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateActivityCheckTime {
    // The character in this group whose move is checked.
    character_id: i64,
    // When to check, in minutes after the move began.
    minutes: i64,
    // What to look at then.
    check_for: String,
}

/// The GM's tool for choosing when a character of `members` has its move next checked.
pub(super) fn update_activity_check_time_tool<B>(
    game: &Arc<Game<B>>,
    members: Vec<i64>,
) -> Result<Tool>
where
    B: Backend + Send + Sync + 'static,
{
    let schema = serde_json::to_value(schema_for!(UpdateActivityCheckTime))?;
    let definition = prompts::current()?
        .gm
        .tools
        .tool("update_activity_check_time", schema)?;
    let game = Arc::clone(game);
    Ok(Tool::typed(
        definition,
        move |update: UpdateActivityCheckTime, _| {
            let game = Arc::clone(&game);
            let members = members.clone();
            async move {
                let id = update.character_id;
                if !members.contains(&id) {
                    return reject(format!("character {id} is not in this group"));
                }
                match game
                    .store
                    .set_activity_check(id, (update.minutes.saturating_mul(60), &update.check_for))
                    .await?
                {
                    Ok(at) => Ok(ToolOutcome::Completed(format!(
                        "{} is checked at {}",
                        game.store.character_name(id).await?,
                        game_clock(at)
                    ))),
                    Err(reason) => reject(reason),
                }
            }
        },
    ))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddEffect {
    // The character in this group who has the effect.
    character_id: i64,
    // The condition, such as "a swollen ankle" or "dazed".
    description: String,
    // How long it lasts, in seconds: more than 10. Leave out for a lasting effect that stays until
    // removed.
    seconds: Option<i64>,
}

/// The GM's tool for giving a character of `members` a condition.
pub(super) fn add_effect_tool<B>(game: &Arc<Game<B>>, members: Vec<i64>) -> Result<Tool>
where
    B: Backend + Send + Sync + 'static,
{
    let schema = serde_json::to_value(schema_for!(AddEffect))?;
    let definition = prompts::current()?.gm.tools.tool("add_effect", schema)?;
    let game = Arc::clone(game);
    Ok(Tool::typed(definition, move |effect: AddEffect, source| {
        let game = Arc::clone(&game);
        let members = members.clone();
        async move {
            let id = effect.character_id;
            if !members.contains(&id) {
                return reject(format!("character {id} is not in this group"));
            }
            if effect.description.trim().is_empty() {
                return reject("say what the effect is");
            }
            if effect.seconds.is_some_and(|seconds| seconds <= 10) {
                return reject(
                    "an effect lasts more than 10 seconds; leave seconds out for one that lasts until removed",
                );
            }
            let name = game.store.character_name(id).await?;
            let added = game
                .store
                .add_effect(id, &effect.description, effect.seconds, source)
                .await?;
            Ok(ToolOutcome::Completed(match added.ends_at {
                Some(ends) => format!(
                    "{name} has effect {} until {} ({})",
                    added.id,
                    game_clock(ends),
                    added.description
                ),
                None => format!(
                    "{name} has effect {} until removed ({})",
                    added.id, added.description
                ),
            }))
        }
    }))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RemoveEffect {
    // The character in this group who has the effect.
    character_id: i64,
    // The effect's id, as shown on the character.
    effect_id: i64,
}

/// The GM's tool for ending a condition of a character of `members` early.
pub(super) fn remove_effect_tool<B>(game: &Arc<Game<B>>, members: Vec<i64>) -> Result<Tool>
where
    B: Backend + Send + Sync + 'static,
{
    let schema = serde_json::to_value(schema_for!(RemoveEffect))?;
    let definition = prompts::current()?.gm.tools.tool("remove_effect", schema)?;
    let game = Arc::clone(game);
    Ok(Tool::typed(definition, move |removal: RemoveEffect, _| {
        let game = Arc::clone(&game);
        let members = members.clone();
        async move {
            let id = removal.character_id;
            if !members.contains(&id) {
                return reject(format!("character {id} is not in this group"));
            }
            let name = game.store.character_name(id).await?;
            match game.store.remove_effect(id, removal.effect_id).await? {
                Some(removed) => Ok(ToolOutcome::Completed(format!(
                    "{name} no longer has effect {} ({})",
                    removed.id, removed.description
                ))),
                None => reject(format!("{name} has no effect {}", removal.effect_id)),
            }
        }
    }))
}

/// Which moment of an activity the GM is asked to narrate.
#[derive(Clone, Copy)]
enum Moment {
    /// Its end came.
    Ended,
    /// It was cut short, at this time on the character's clock.
    Interrupted(i64),
    /// It began, replacing another.
    Begun,
}

impl<B> Game<B>
where
    B: Backend + Send + Sync + 'static,
{
    /// The activity's end, or a check the GM asked for on the way, has come.
    pub(super) async fn resolve_due_activity(
        self: &Arc<Self>,
        world_id: i64,
        character_id: i64,
    ) -> Result<()> {
        if self.store.has_activity_check(character_id).await? {
            self.check_activity(world_id, character_id).await
        } else {
            self.resolve_activity(world_id, character_id).await
        }
    }

    /// A check on a move along the way has come: the GM looks at it, and may regroup characters,
    /// replace the activity, set the next check or narrate what happens.
    async fn check_activity(self: &Arc<Self>, world_id: i64, character_id: i64) -> Result<()> {
        let turn = self.begin_chat_turn(world_id, "activity check").await?;
        let result: Result<()> = async {
            let (activity, at, note) = self.store.take_activity_check(character_id).await?;
            let request = prompts::fill(
                &prompts::current()?.gm.activity_check_request,
                &[
                    (
                        "character",
                        self.store.character_name(character_id).await?.as_str(),
                    ),
                    ("activity", activity.description.as_str()),
                    ("from", game_clock(activity.started).as_str()),
                    ("until", game_clock(activity.ends).as_str()),
                    ("now", game_clock(at).as_str()),
                    ("note", note.as_str()),
                ],
            )?;
            self.narrate_activity(&turn, (character_id, &activity), (request, true))
                .await
        }
        .await;
        turn.finish(result).await
    }

    /// The activity's end has come.
    pub(super) async fn resolve_activity(
        self: &Arc<Self>,
        world_id: i64,
        character_id: i64,
    ) -> Result<()> {
        let turn = self.begin_chat_turn(world_id, "activity ends").await?;
        let result: Result<()> = async {
            let (ended, moved) = self.store.finish_activity(character_id).await?;
            let request = self
                .activity_request(character_id, &ended, Moment::Ended)
                .await?;
            self.narrate_activity(&turn, (character_id, &ended), (request, moved))
                .await
        }
        .await;
        turn.finish(result).await
    }

    /// One of the character's effects has ended: the GM is asked to resolve it with its tools and
    /// to narrate what follows, and the effect is removed once that turn has succeeded.
    pub(super) async fn resolve_ended_effect(
        self: &Arc<Self>,
        world_id: i64,
        character_id: i64,
    ) -> Result<()> {
        let turn = self.begin_chat_turn(world_id, "effect ends").await?;
        let result: Result<()> = async {
            let ended = self.store.begin_effect_resolution(character_id).await?;
            let effect_id = ended.id;
            let until = ended.ends_at.map(game_clock).unwrap_or_default();
            let request = prompts::fill(
                &prompts::current()?.gm.effect_request,
                &[
                    (
                        "character",
                        self.store.character_name(character_id).await?.as_str(),
                    ),
                    ("effect", ended.description.as_str()),
                    ("from", game_clock(ended.started).as_str()),
                    ("until", until.as_str()),
                ],
            )?;
            let activity = Activity {
                description: ended.description,
                started: ended.started,
                ends: ended.ends_at.unwrap_or(ended.started),
            };
            self.narrate_activity(&turn, (character_id, &activity), (request, false))
                .await?;
            // The GM may have removed it itself while resolving.
            self.store.remove_effect(character_id, effect_id).await?;
            Ok(())
        }
        .await;
        turn.finish(result).await
    }

    /// The character's activity was cut short while it was running, by the GM's replacement or by
    /// something the character did. The first turn narrates the result of the interrupted activity;
    /// when something replaced it, a second narrates that beginning. The replacement is current
    /// from the first, so it takes effect even if the first fails.
    ///
    /// What was done is only narrated: nothing records it. A half-dug hole, a half-built wall, a
    /// search that got through one shelf of three, is lost to later turns unless the GM can write
    /// it into the location's notes, which waits for the GM's note editing
    /// (plans/gm-editing.md, "progress of an interrupted activity"). Until then the GM's
    /// narration in its history is the only record.
    pub(super) async fn resolve_replaced_activity(
        self: &Arc<Self>,
        world_id: i64,
        character_id: i64,
    ) -> Result<()> {
        let turn = self
            .begin_chat_turn(world_id, "activity interrupted")
            .await?;
        let mut started = None;
        let result: Result<()> = async {
            let cut = self.store.begin_queued_activity(character_id).await?;
            let request = self
                .activity_request(character_id, &cut.interrupted, Moment::Interrupted(cut.at))
                .await?;
            started = cut.replacement;
            self.narrate_activity(&turn, (character_id, &cut.interrupted), (request, false))
                .await
        }
        .await;
        let interrupted = turn.finish(result).await;
        let Some(replacement) = started else {
            return interrupted;
        };
        let turn = self.begin_chat_turn(world_id, "activity begins").await?;
        let result: Result<()> = async {
            let request = self
                .activity_request(character_id, &replacement, Moment::Begun)
                .await?;
            self.narrate_activity(&turn, (character_id, &replacement), (request, false))
                .await
        }
        .await;
        interrupted.and(turn.finish(result).await)
    }

    /// The GM's request for narrating `activity` at `moment`.
    async fn activity_request(
        &self,
        character_id: i64,
        activity: &Activity,
        moment: Moment,
    ) -> Result<String> {
        let prompts = prompts::current()?;
        let character = self.store.character_name(character_id).await?;
        let (from, until) = (game_clock(activity.started), game_clock(activity.ends));
        let mut facts = vec![
            ("character", character.as_str()),
            ("activity", activity.description.as_str()),
            ("from", from.as_str()),
            ("until", until.as_str()),
        ];
        let at;
        let request = match moment {
            Moment::Ended => &prompts.gm.activity_request,
            Moment::Interrupted(time) => {
                at = game_clock(time);
                facts.push(("at", at.as_str()));
                &prompts.gm.activity_interrupted_request
            }
            Moment::Begun => &prompts.gm.activity_start_request,
        };
        prompts::fill(request, &facts)
    }

    /// One GM turn narrating a character's activity to its interaction group. The result of an
    /// activity can change the game, so the GM has all its tools; `moved` says the activity
    /// was a move that has just ended, whose result may regroup the characters.
    async fn narrate_activity(
        self: &Arc<Self>,
        turn: &ChatTurn,
        (character_id, activity): (i64, &Activity),
        (request, moved): (String, bool),
    ) -> Result<()> {
        let world_id = turn.world.id;
        let interaction_group_id = self
            .store
            .character_interaction_group_id(character_id)
            .await?;
        // The move that has just ended, as the action the GM would have approved.
        let moved = moved.then(|| PendingAction {
            world_id,
            id: 0,
            chat_turn_id: turn.chat_turn.id,
            requesting_tool_execution_id: 0,
            character_id,
            gm_agent_id: 0,
            gm_chat_id: 0,
            tool: "move".to_string(),
            args: serde_json::json!({ "description": activity.description }).to_string(),
        });
        let event = GmEvent {
            world_id,
            interaction_group_id,
            chat_turn_id: turn.chat_turn.id,
            actor: Some(character_id),
            moved,
        };
        let narration = self
            .event_turn(event, &request, (turn.budget.clone(), &turn.call))
            .await?;
        self.deliver_narration(world_id, &narration).await
    }
}
