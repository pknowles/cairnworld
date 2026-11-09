//! The lifecycle shared by every foreground turn of a world (a player's
//! message, entering the world, a reply deadline, a presence transition): its
//! sequence, the inference budget and call context everything it triggers
//! shares, and what ends it (design.md: "Finish sequence on foreground
//! invocation return").

use std::sync::Arc;

use anyhow::Result;

use super::{Budget, CallContext, Game};
use crate::{
    llm::Backend,
    store::{Sequence, Store},
    world::{ChatChange, World},
};

/// A turn that has begun its sequence and must be finished on every exit,
/// including a failure in setup before any agent runs.
pub(super) struct RootTurn {
    store: Store,
    pub(super) world: Arc<World>,
    pub(super) sequence: Sequence,
    pub(super) budget: Budget,
    pub(super) call: CallContext,
}

impl<B> Game<B>
where
    B: Backend + Send + Sync + 'static,
{
    pub(super) async fn begin_root_turn(&self, world_id: i64, trigger: &str) -> Result<RootTurn> {
        let world = self.world(world_id)?;
        let sequence = self.store.begin_sequence(world_id, trigger).await?;
        Ok(RootTurn {
            store: self.store.clone(),
            world,
            call: CallContext::root(Some(sequence.id)),
            budget: Budget::new(self.limits),
            sequence,
        })
    }
}

impl RootTurn {
    /// Record how the turn ended, make the NPC responses it opened eligible (or
    /// fail them) and tell every connected tab: new entries, or - so a tab whose
    /// cursor is already past the turn's trigger still learns of it - the
    /// failure, which also carries the entries. A failure to finish the
    /// sequence itself is a secondary bookkeeping problem, logged rather than
    /// allowed to replace `result`'s own error as the reason the turn failed.
    pub(super) async fn finish<T>(self, result: Result<T>) -> Result<T> {
        let error = result.as_ref().err().map(|error| format!("{error:#}"));
        if let Err(finish_error) = self
            .store
            .finish_root_turn(self.sequence.id, error.as_deref(), self.budget.spent())
            .await
        {
            tracing::error!(
                sequence_id = self.sequence.id,
                trigger = %self.sequence.trigger,
                error = %format!("{finish_error:#}"),
                "failed to finish a root turn's sequence"
            );
        }
        let _no_live_viewers = self.world.broadcasts.send(if error.is_none() {
            ChatChange::Entries
        } else {
            ChatChange::Failed {
                sequence_id: self.sequence.id,
            }
        });
        result
    }
}
