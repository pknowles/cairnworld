//! A world's worker: the one task per world that runs, one finite step at a
//! time, everything that happens in it. Foreground input and presence handling
//! come first, then due deadlines, then NPC responses and world generation.
//! Once the server is stopping only input already queued is handled; automatic
//! work stays pending in the database for the next startup.

use std::{
    collections::HashSet,
    sync::{Arc, Weak},
    time::Duration,
};

use anyhow::{Context, Result};
use tokio::sync::{mpsc, watch};

use super::Game;
use crate::{
    llm::Backend,
    store::{DueWork, Generation, NpcResponseStep, ReplyDeadline, Store},
    world::{self, World, WorldEvent},
};

/// The finite step of automatic work a world takes when nothing else is due.
/// NPC responses are finite steps that wait their turn: foreground input and
/// presence handling take priority, and none start in an interaction group where a player
/// has a hand raised. A world still being initialized takes its next finite
/// step the same way, after any NPC response.
enum Automatic {
    Npc(NpcResponseStep),
    /// The end of a character's long activity, or a check on its way, has come: this character's.
    ActivityDue(i64),
    /// One of this character's effects has ended.
    EffectDue(i64),
    /// An idle NPC takes a turn of its own.
    NpcTurn(i64),
    /// The GM replaced a running activity of this character: it is resolved and the
    /// replacement begins.
    ActivityReplaced(i64),
    Generation(Generation),
}

/// What woke the worker.
enum Wake {
    /// The server is stopping.
    Stopping,
    /// A held hand was released, so the NPC work it held back may start.
    Released,
    /// The input queue is closed and empty.
    Closed,
    Work(Work),
}

/// Something for the worker to handle.
enum Work {
    PresenceChanged,
    Event(WorldEvent),
    Automatic(Automatic),
}

/// What a world's worker could start next, read once per pass of its loop.
#[derive(Default)]
struct NextWork {
    /// The interaction group, generation and seconds until a presence narration is due.
    presence_deadline: Option<(i64, i64, i64)>,
    reply_deadline: Option<ReplyDeadline>,
    automatic: Option<Automatic>,
}

impl NextWork {
    async fn read(store: &Store, world: &World) -> Result<Self> {
        let world_id = world.id;
        let npc_step = store
            .next_npc_step(world_id, &world.held_interaction_groups())
            .await
            .context("looking for NPC work")?;
        let activity_replaced = store
            .next_queued_replacement(world_id, &world.held_interaction_groups())
            .await
            .context("looking for a replaced activity")?;
        let due = store
            .next_due_work(world_id, &world.held_interaction_groups())
            .await
            .context("looking for work that has come due")?;
        let generation = store
            .next_generation(world_id)
            .await
            .context("looking for world generation work")?;
        Ok(Self {
            presence_deadline: store
                .next_presence_deadline(world_id)
                .await
                .context("reading the presence schedule")?,
            reply_deadline: store
                .next_reply_deadline(world_id)
                .await
                .context("reading the reply schedule")?,
            automatic: npc_step
                .map(Automatic::Npc)
                .or(activity_replaced.map(Automatic::ActivityReplaced))
                .or(due.map(|due| match due {
                    DueWork::Activity(character_id) => Automatic::ActivityDue(character_id),
                    DueWork::Effect(character_id) => Automatic::EffectDue(character_id),
                    DueWork::NpcTurn(character_id) => Automatic::NpcTurn(character_id),
                }))
                .or(generation.map(Automatic::Generation)),
        })
    }
}

/// Resolves when the first of the deadlines passes (a presence narration before
/// a reply when both are due); never when there are none.
async fn deadline_due(
    presence: Option<(i64, i64, i64)>,
    reply: Option<ReplyDeadline>,
) -> WorldEvent {
    tokio::select! {
        biased;
        event = presence_due(presence) => event,
        event = reply_due(reply) => event,
    }
}

/// Resolves when the presence deadline passes; never when there is none.
async fn presence_due(deadline: Option<(i64, i64, i64)>) -> WorldEvent {
    let Some((interaction_group_id, generation, seconds)) = deadline else {
        return std::future::pending().await;
    };
    sleep_seconds(seconds).await;
    WorldEvent::PresenceDeadline {
        interaction_group_id,
        generation,
    }
}

/// Resolves when the reply deadline passes; never when there is none.
async fn reply_due(deadline: Option<ReplyDeadline>) -> WorldEvent {
    let Some(due) = deadline else {
        return std::future::pending().await;
    };
    sleep_seconds(due.after_seconds).await;
    WorldEvent::ReplyDeadline {
        action_id: due.action_id,
        character_id: due.character_id,
    }
}

async fn sleep_seconds(seconds: i64) {
    if seconds > 0 {
        tokio::time::sleep(Duration::from_secs(seconds as u64)).await;
    }
}

/// The worker has nowhere to propagate a failing step to, so it is logged with
/// what was being done and the world carries on.
fn log_failure<T>(world_id: i64, result: &Result<T>, what: impl FnOnce() -> String) {
    if let Err(error) = result {
        tracing::error!(world_id, error = %format!("{error:#}"), "{}", what());
    }
}

/// Wait until there is something for the worker to do. While draining only the
/// queued input counts: no new work is read and no timer, presence change or
/// automatic step wakes the worker.
async fn next_wake(
    store: &Store,
    state: &World,
    events: &mut mpsc::Receiver<WorldEvent>,
    stopping: &mut watch::Receiver<bool>,
    draining: bool,
) -> Result<Wake> {
    let NextWork {
        presence_deadline,
        reply_deadline,
        automatic,
    } = if draining {
        NextWork::default()
    } else {
        NextWork::read(store, state).await?
    };
    Ok(tokio::select! {
        biased;
        _ = world::stopped(stopping), if !draining => Wake::Stopping,
        _ = state.changed.notified(), if !draining => Wake::Work(Work::PresenceChanged),
        _ = state.released.notified(), if !draining => Wake::Released,
        event = deadline_due(presence_deadline, reply_deadline), if !draining => {
            Wake::Work(Work::Event(event))
        }
        event = events.recv() => event.map_or(Wake::Closed, |event| Wake::Work(Work::Event(event))),
        Some(step) = std::future::ready(automatic) => Wake::Work(Work::Automatic(step)),
    })
}

impl<B> Game<B>
where
    B: Backend + Send + Sync + 'static,
{
    pub(super) async fn process_world(
        game: Weak<Self>,
        state: Arc<World>,
        mut stopping: watch::Receiver<bool>,
    ) -> i64 {
        let world_id = state.id;
        let mut events = state.queued.lock().await;
        let Some(active) = game.upgrade() else {
            return world_id;
        };
        let store = active.store.clone();
        drop(active);
        let mut draining = false;
        loop {
            let wake = match next_wake(&store, &state, &mut events, &mut stopping, draining).await {
                Ok(wake) => wake,
                Err(error) => {
                    tracing::error!(world_id, error = %format!("{error:#}"), "reading the world's next work");
                    break;
                }
            };
            let work = match wake {
                Wake::Stopping => {
                    events.close();
                    draining = true;
                    continue;
                }
                Wake::Released => continue,
                Wake::Closed => break,
                Wake::Work(work) => work,
            };
            let Some(game) = game.upgrade() else { break };
            if let Err(error) = game.handle_work(&state, work).await {
                // Only a failure that could not be recorded comes back; the
                // same step would run again, so stop the worker.
                tracing::error!(world_id, error = %format!("{error:#}"), "recording a world generation failure");
                break;
            }
        }
        // World retains the receiver storage. Explicitly close and drain it
        // when its worker stops so queued/future callers fail instead of hanging.
        events.close();
        while events.try_recv().is_ok() {}
        world_id
    }

    async fn handle_work(self: &Arc<Self>, state: &Arc<World>, work: Work) -> Result<()> {
        match work {
            Work::PresenceChanged => self.handle_changed_presence(state).await,
            Work::Event(event) => self.handle_event(state.id, event).await,
            Work::Automatic(Automatic::Npc(step)) => self.run_npc_step_logged(state, step).await,
            Work::Automatic(Automatic::NpcTurn(character_id)) => {
                let result = self.store.begin_npc_turn(state.id, character_id).await;
                log_failure(state.id, &result, || {
                    format!("beginning the turn of NPC {character_id}")
                });
            }
            Work::Automatic(Automatic::ActivityDue(character_id)) => {
                let result = self.resolve_due_activity(state.id, character_id).await;
                log_failure(state.id, &result, || {
                    format!("resolving character {character_id}'s activity that came due")
                });
            }
            Work::Automatic(Automatic::EffectDue(character_id)) => {
                let result = self.resolve_ended_effect(state.id, character_id).await;
                log_failure(state.id, &result, || {
                    format!("resolving character {character_id}'s effect that ended")
                });
            }
            Work::Automatic(Automatic::ActivityReplaced(character_id)) => {
                let result = self.resolve_replaced_activity(state.id, character_id).await;
                log_failure(state.id, &result, || {
                    format!("resolving the replaced activity of character {character_id}")
                });
            }
            Work::Automatic(Automatic::Generation(generation)) => {
                return self.run_generation_step(state, generation).await;
            }
        }
        Ok(())
    }

    /// Handle the interaction groups of the characters whose presence changed.
    async fn handle_changed_presence(self: &Arc<Self>, state: &World) {
        let world_id = state.id;
        let changed = std::mem::take(&mut state.presence.lock().await.changed);
        let mut interaction_groups = HashSet::new();
        for character_id in changed {
            let interaction_group = self
                .store
                .character_interaction_group_id(character_id)
                .await;
            log_failure(world_id, &interaction_group, || {
                format!(
                    "resolving the interaction group of character {character_id} whose presence changed"
                )
            });
            interaction_groups.extend(interaction_group);
        }
        for interaction_group_id in interaction_groups {
            let result = self.handle_presence_changed(interaction_group_id).await;
            log_failure(world_id, &result, || {
                format!("handling the presence change of interaction group {interaction_group_id}")
            });
        }
    }

    async fn handle_event(self: &Arc<Self>, world_id: i64, event: WorldEvent) {
        match event {
            WorldEvent::PlayerMessage {
                member,
                text,
                reply,
            } => {
                let character_id = member.character_id;
                let result = self.resolve_player_message(member, &text).await;
                log_failure(world_id, &result, || {
                    format!("processing a player message from character {character_id}")
                });
                let _requester_disconnected = reply.send(result);
            }
            WorldEvent::Enter { member, reply } => {
                let character_id = member.character_id;
                let result = self.resolve_enter(member).await;
                log_failure(world_id, &result, || {
                    format!("processing the entry of character {character_id}")
                });
                let _requester_disconnected = reply.send(result);
            }
            WorldEvent::PresenceDeadline {
                interaction_group_id,
                generation,
            } => {
                let result = self
                    .handle_presence_deadline(interaction_group_id, generation)
                    .await;
                log_failure(world_id, &result, || {
                    format!(
                        "handling presence deadline {generation} of interaction group {interaction_group_id}"
                    )
                });
            }
            WorldEvent::ReplyDeadline {
                action_id,
                character_id,
            } => {
                let result = self
                    .handle_reply_deadline(world_id, action_id, character_id)
                    .await;
                log_failure(world_id, &result, || {
                    format!(
                        "handling the reply deadline of action {action_id} for character {character_id}"
                    )
                });
            }
            #[cfg(test)]
            WorldEvent::FinalResponse(reply) => {
                let _test_finished = reply.send(());
            }
            #[cfg(test)]
            WorldEvent::Panic => panic!("injected world worker panic"),
        }
    }
}
