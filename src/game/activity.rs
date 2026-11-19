//! A character's long activity coming to its end (design.md: Unified game time and activities).
//! The world worker runs it as a chat turn of its own: the activity is consumed first, so a
//! failure leaves a visible failed turn instead of resolving it twice, and then the
//! interaction group's GM narrates what came of it.

use std::sync::Arc;

use anyhow::Result;

use super::{
    Game,
    narration::{NarrationScope, PresentedActions},
};
use crate::{llm::Backend, prompts, store::game_clock};

impl<B> Game<B>
where
    B: Backend + Send + Sync + 'static,
{
    pub(super) async fn resolve_activity(
        self: &Arc<Self>,
        world_id: i64,
        character_id: i64,
    ) -> Result<()> {
        let turn = self.begin_chat_turn(world_id, "activity ends").await?;
        let result: Result<()> = async {
            let ended = self.store.finish_activity(character_id).await?;
            let interaction_group_id = self
                .store
                .character_interaction_group_id(character_id)
                .await?;
            let character = self.store.character_name(character_id).await?;
            let request = prompts::fill(
                &prompts::current()?.gm.activity_request,
                &[
                    ("character", &character),
                    ("activity", &ended.description),
                    ("from", &game_clock(ended.started)),
                    ("until", &game_clock(ended.ends)),
                ],
            )?;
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
        .await;
        turn.finish(result).await
    }
}
