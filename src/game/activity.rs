//! A character's long activity coming to its end or being replaced (design.md: Unified game time
//! and activities). The world worker runs each as chat turns of its own: the activity is
//! consumed first, so a failure leaves a visible failed turn instead of resolving it twice, and
//! then the interaction group's GM narrates the result.

use std::sync::Arc;

use anyhow::Result;
use schemars::{JsonSchema, schema_for};
use serde::Deserialize;

use super::{
    Game,
    chat_turn::ChatTurn,
    narration::{NarrationScope, PresentedActions},
};
use crate::{
    llm::Backend,
    prompts,
    store::{Activity, Replacement, game_clock},
    tools::{Tool, ToolOutcome, reject},
};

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

/// Which moment of an activity the GM is asked to narrate.
#[derive(Clone, Copy)]
enum Moment {
    /// Its end came.
    Ended,
    /// It was cut short by the activity that replaced it.
    Interrupted,
    /// It began, replacing another.
    Begun,
}

impl<B> Game<B>
where
    B: Backend + Send + Sync + 'static,
{
    /// The activity's end has come.
    pub(super) async fn resolve_activity(
        self: &Arc<Self>,
        world_id: i64,
        character_id: i64,
    ) -> Result<()> {
        let turn = self.begin_chat_turn(world_id, "activity ends").await?;
        let result: Result<()> = async {
            let ended = self.store.finish_activity(character_id).await?;
            let request = self
                .activity_request(character_id, &ended, Moment::Ended)
                .await?;
            self.narrate_activity(&turn, character_id, (request, Moment::Ended))
                .await
        }
        .await;
        turn.finish(result).await
    }

    /// The GM replaced the character's activity while it was running. Two turns follow, each of
    /// which narrates one thing: the result of the interrupted activity, then the replacement
    /// beginning. The replacement is current from the first, so it takes effect even if the
    /// first fails.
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
            let (interrupted, replacement) = self.store.begin_queued_activity(character_id).await?;
            let request = self
                .activity_request(character_id, &interrupted, Moment::Interrupted)
                .await?;
            started = Some(replacement);
            self.narrate_activity(&turn, character_id, (request, Moment::Interrupted))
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
            self.narrate_activity(&turn, character_id, (request, Moment::Begun))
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
        let facts = [
            ("character", character.as_str()),
            ("activity", activity.description.as_str()),
            ("from", from.as_str()),
            ("until", until.as_str()),
        ];
        let request = match moment {
            Moment::Ended => &prompts.gm.activity_request,
            Moment::Interrupted => &prompts.gm.activity_interrupted_request,
            Moment::Begun => &prompts.gm.activity_start_request,
        };
        prompts::fill(request, &facts)
    }

    /// One GM turn narrating a character's activity to its interaction group. The result of an
    /// activity can change the game, so that turn offers the GM its tools as well.
    async fn narrate_activity(
        self: &Arc<Self>,
        turn: &ChatTurn,
        character_id: i64,
        (request, moment): (String, Moment),
    ) -> Result<()> {
        let world_id = turn.world.id;
        let interaction_group_id = self
            .store
            .character_interaction_group_id(character_id)
            .await?;
        let tools = match moment {
            Moment::Ended | Moment::Interrupted => {
                let members = self
                    .store
                    .interaction_group_character_ids(interaction_group_id)
                    .await?;
                vec![replace_activity_tool(self, members)?]
            }
            Moment::Begun => Vec::new(),
        };
        let narration = self
            .narration_turn(
                interaction_group_id,
                NarrationScope {
                    world_id,
                    interaction_group_id,
                    actor: Some(character_id),
                    presented: PresentedActions::default(),
                },
                (request, &tools),
                turn.chat_turn.id,
                &turn.budget,
                &turn.call,
            )
            .await?;
        self.deliver_narration(world_id, &narration).await
    }
}
