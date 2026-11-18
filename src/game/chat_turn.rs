//! The lifecycle shared by every foreground chat turn of a world (a player's message, entering the
//! world, a reply deadline, a presence transition): its stored record, the inference budget and call
//! context everything it triggers shares, and what ends it (design.md: "Finish chat turn on
//! foreground agent turn return").

use std::sync::Arc;

use anyhow::Result;

use super::{Budget, CallContext, Game};
use crate::{
    llm::Backend,
    store::{ChatTurnRecord, Store},
    world::{ChatChange, World},
};

/// A chat turn (everything one external event triggers, across all agents) that has begun and
/// must be finished on every exit, including a failure in setup before any agent runs.
pub(super) struct ChatTurn {
    store: Store,
    pub(super) world: Arc<World>,
    pub(super) chat_turn: ChatTurnRecord,
    pub(super) budget: Budget,
    pub(super) call: CallContext,
}

impl<B> Game<B>
where
    B: Backend + Send + Sync + 'static,
{
    pub(super) async fn begin_chat_turn(&self, world_id: i64, trigger: &str) -> Result<ChatTurn> {
        let world = self.world(world_id)?;
        let chat_turn = self.store.begin_chat_turn(world_id, trigger).await?;
        Ok(ChatTurn {
            store: self.store.clone(),
            world,
            call: CallContext::root(Some(chat_turn.id)),
            budget: Budget::new(self.limits),
            chat_turn,
        })
    }
}

impl ChatTurn {
    /// Record how the turn ended, make the NPC responses it opened eligible (or
    /// fail them) and tell every connected tab: new entries, or - so a tab whose
    /// cursor is already past the turn's trigger still learns of it - the
    /// failure, which also carries the entries. A failure to finish the
    /// chat turn itself is a secondary bookkeeping problem, logged rather than
    /// allowed to replace `result`'s own error as the reason the turn failed.
    pub(super) async fn finish<T>(self, result: Result<T>) -> Result<T> {
        let error = result.as_ref().err().map(|error| format!("{error:#}"));
        if let Err(finish_error) = self
            .store
            .finish_chat_turn_with_npc_responses(
                self.chat_turn.id,
                error.as_deref(),
                self.budget.spent(),
            )
            .await
        {
            tracing::error!(
                chat_turn_id = self.chat_turn.id,
                trigger = %self.chat_turn.trigger,
                error = %format!("{finish_error:#}"),
                "failed to finish a chat turn"
            );
        }
        let _no_live_viewers = self.world.broadcasts.send(if error.is_none() {
            ChatChange::Entries
        } else {
            ChatChange::Failed {
                chat_turn_id: self.chat_turn.id,
            }
        });
        result
    }
}
