//! A character's long activity coming to its end or being replaced (design.md: Unified game time
//! and activities). The world worker runs each as chat turns of its own: the activity is
//! consumed first, so a failure leaves a visible failed turn instead of resolving it twice, and
//! then the interaction group's GM narrates the result.

use std::sync::Arc;

use anyhow::Result;

use super::{
    Game,
    chat_turn::ChatTurn,
    narration::{NarrationScope, PresentedActions},
};
use crate::{
    llm::Backend,
    prompts,
    store::{Activity, game_clock},
};

/// Which moment of an activity the GM is asked to narrate.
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
            self.narrate_activity(&turn, character_id, request).await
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
            self.narrate_activity(&turn, character_id, request).await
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
            self.narrate_activity(&turn, character_id, request).await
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

    /// One GM turn narrating a character's activity to its interaction group.
    async fn narrate_activity(
        self: &Arc<Self>,
        turn: &ChatTurn,
        character_id: i64,
        request: String,
    ) -> Result<()> {
        let world_id = turn.world.id;
        let interaction_group_id = self
            .store
            .character_interaction_group_id(character_id)
            .await?;
        let narration = self
            .narration_turn(
                interaction_group_id,
                NarrationScope {
                    world_id,
                    interaction_group_id,
                    actor: Some(character_id),
                    presented: PresentedActions::default(),
                },
                request,
                turn.chat_turn.id,
                &turn.budget,
                &turn.call,
            )
            .await?;
        self.deliver_narration(world_id, &narration).await
    }
}
