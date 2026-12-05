//! Characters leaving an interaction group for a new interaction group or for an existing one (design.md's "Split" and
//! "Join"). The GM's proposals are scoped to its world and checked as its tool batches run, and
//! applied together in one transaction when its turn ends. An interaction group persists while it has
//! characters; what changes is its chat, which is replaced whenever its members change.

use anyhow::{Context, Result, ensure};
use sqlx::{Sqlite, SqliteConnection, Transaction, types::Json};

use super::{AgentChat, MessageOrigin, PresenceNarration, PresenceNarrationRow, Store};
use crate::{
    llm::Message,
    tools::{self, Rejection, reject, rejection_text},
};

/// Immutable interaction group ownership, resolved inside the invoking GM's world.
#[derive(Clone)]
pub(super) struct WorldInteractionGroup {
    pub(super) id: i64,
    pub(super) chat: AgentChat,
}

/// One recorded tool batch scoped before any join preparation can run.
pub struct MembershipChanges {
    pub(super) inference_id: i64,
    pub(super) chat: AgentChat,
    pub(super) changes: Vec<(
        String,
        i64,
        Result<tools::MembershipChange<WorldInteractionGroup>>,
    )>,
}

/// The grouping proposals a turn has accepted. They apply together when the turn ends, after the
/// GM's narration, so that narration reaches the interaction group that perceived the move.
#[derive(Default)]
pub struct AcceptedInteractionGroupChanges {
    changes: Vec<tools::MembershipChange<WorldInteractionGroup>>,
}

impl AcceptedInteractionGroupChanges {
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// A character moves once a turn: naming one an accepted proposal already moves is a mistake.
    fn ensure_not_moving(
        &self,
        change: &tools::MembershipChange<WorldInteractionGroup>,
    ) -> Result<()> {
        for id in &change.split.character_ids {
            if self
                .changes
                .iter()
                .any(|earlier| earlier.split.character_ids.contains(id))
            {
                return reject(format!("character {id} is already moving this turn"));
            }
        }
        Ok(())
    }

    /// The chats of the interaction groups that are joined by an accepted proposal, which are compacted first.
    pub fn joined_chats(&self) -> impl Iterator<Item = AgentChat> + '_ {
        self.changes.iter().flat_map(|change| match change {
            tools::MembershipChange {
                interaction_group_id,
                target_interaction_group_id: Some(target),
                ..
            } => vec![interaction_group_id.chat, target.chat],
            _ => Vec::new(),
        })
    }
}

impl Store {
    /// Scope a complete proposal before exposing any source to compaction.
    pub async fn resolve_membership_changes(
        &self,
        inference_id: i64,
        changes: Vec<(String, i64, tools::MembershipChange)>,
    ) -> Result<MembershipChanges> {
        let mut connection = self
            .pool
            .acquire()
            .await
            .context("acquiring interaction-interaction group-resolution connection")?;
        let (world_id, agent_id, chat_id): (i64, i64, i64) = sqlx::query!(
            "SELECT agent.world_id, agent.id, history_entry.chat_id FROM inference \
             JOIN agent ON agent.id = inference.agent_id \
             JOIN history_entry ON history_entry.id = inference.history_entry_id \
             JOIN chat ON chat.id = history_entry.chat_id \
             WHERE inference.id = ? AND chat.interaction_group_id IS NOT NULL",
            inference_id,
        )
        .map(|row| (row.world_id, row.id, row.chat_id))
        .fetch_optional(&mut *connection)
        .await
        .context("resolving membership agent turn authority")?
        .with_context(|| format!("inference {inference_id} does not belong to a Game Master"))?;
        let mut resolved = Vec::with_capacity(changes.len());
        for (call_id, execution_id, change) in changes {
            let ids: Vec<i64> = std::iter::once(change.interaction_group_id)
                .chain(change.target_interaction_group_id)
                .collect();
            let interaction_groups =
                Self::resolve_interaction_groups(&mut connection, world_id, &ids).await;
            let scoped = match interaction_groups {
                Ok(interaction_groups) => Ok(scope_change(change, interaction_groups)),
                // The proposal named an interaction group the GM cannot use; the GM is told.
                Err(error) if error.is::<Rejection>() => Err(error),
                Err(error) => return Err(error),
            };
            resolved.push((call_id, execution_id, scoped));
        }
        Ok(MembershipChanges {
            inference_id,
            chat: AgentChat {
                world_id,
                agent_id,
                chat_id,
            },
            changes: resolved,
        })
    }

    /// The interaction groups with these ids as the GM's world has them; one that is
    /// retired or belongs to another world is a mistake in the proposal.
    async fn resolve_interaction_groups(
        connection: &mut SqliteConnection,
        world_id: i64,
        ids: &[i64],
    ) -> Result<Vec<WorldInteractionGroup>> {
        let mut interaction_groups = Vec::with_capacity(ids.len());
        for &id in ids {
            let chat: Option<(i64, i64)> = sqlx::query!(
                "SELECT interaction_group.chat_id, chat.agent_id FROM interaction_group \
                 JOIN chat ON chat.id = interaction_group.chat_id \
                 WHERE interaction_group.id = ? AND interaction_group.world_id = ? AND retired_at IS NULL",
                id,
                world_id,
            )
            .map(|row| (row.chat_id, row.agent_id))
            .fetch_optional(&mut *connection)
            .await
            .with_context(|| format!("resolving interaction group {id} in world {world_id}"))?;
            let Some((chat_id, agent_id)) = chat else {
                return reject(format!(
                    "interaction group {id} is unavailable in this world"
                ));
            };
            interaction_groups.push(WorldInteractionGroup {
                id,
                chat: AgentChat {
                    world_id,
                    agent_id,
                    chat_id,
                },
            });
        }
        Ok(interaction_groups)
    }

    /// Check the grouping proposals of one tool batch against the interaction groups as they are now, and
    /// record each call's result. A mistake in one is a rejected result and the GM may correct
    /// it. The accepted ones wait in `accepted` until the turn ends (design.md's "Tool
    /// boundary"): the GM narrates to the interaction group as it is, and the regrouping then applies.
    pub async fn record_membership_proposals(
        &self,
        accepted: &mut AcceptedInteractionGroupChanges,
        proposals: MembershipChanges,
    ) -> Result<()> {
        let MembershipChanges {
            inference_id,
            chat,
            changes,
        } = proposals;
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting interaction group proposal transaction")?;
        for (tool_call_id, tool_execution_id, change) in changes {
            let checked = match change {
                Ok(change) => {
                    let checked = accepted
                        .ensure_not_moving(&change)
                        .and(Self::check_change(&mut transaction, &change).await);
                    if checked.is_ok() {
                        accepted.changes.push(change);
                    }
                    checked
                }
                Err(rejection) => Err(rejection),
            };
            let (status, content) = match checked {
                Ok(()) => (
                    "completed",
                    "Recorded. It applies after your narration.".to_string(),
                ),
                Err(error) if error.is::<Rejection>() => ("rejected", rejection_text(&error)),
                Err(error) => return Err(error),
            };
            Self::finish_membership_call(
                &mut transaction,
                (chat.chat_id(), inference_id),
                (&tool_call_id, tool_execution_id),
                status,
                content,
            )
            .await?;
        }
        transaction
            .commit()
            .await
            .context("committing interaction group proposal results")
    }

    /// Apply the proposals a finished turn accepted, together, in call order. The chats of the
    /// interaction groups they change are closed at the end of what the turn wrote, and an interaction group left with no
    /// characters ends.
    pub async fn apply_accepted_membership(
        &self,
        accepted: AcceptedInteractionGroupChanges,
        world_id: i64,
        presence_seconds: u64,
    ) -> Result<()> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting membership change transaction")?;
        let mut continuations = Continuations::default();
        for change in accepted.changes {
            Self::apply_change(
                &mut transaction,
                change,
                presence_seconds,
                &mut continuations,
            )
            .await?;
        }
        Self::finish_membership_changes(&mut transaction, world_id, continuations).await?;
        transaction
            .commit()
            .await
            .context("committing membership changes")
    }

    /// Whether a proposal could apply to the interaction groups as they are now; nothing is written, and a
    /// mistake in it is a `Rejection`.
    async fn check_change(
        transaction: &mut Transaction<'_, Sqlite>,
        change: &tools::MembershipChange<WorldInteractionGroup>,
    ) -> Result<()> {
        SplitPlan::check(
            transaction,
            change.interaction_group_id.clone(),
            change.target_interaction_group_id.clone(),
            change.split.clone(),
        )
        .await
        .map(|_| ())
    }

    /// Apply one proposal; a mistake in it is a `Rejection` and nothing is written.
    async fn apply_change(
        transaction: &mut Transaction<'_, Sqlite>,
        change: tools::MembershipChange<WorldInteractionGroup>,
        presence_seconds: u64,
        continuations: &mut Continuations,
    ) -> Result<()> {
        Self::apply_split(
            transaction,
            change.interaction_group_id,
            change.target_interaction_group_id,
            change.split,
            presence_seconds,
            continuations,
        )
        .await
    }

    /// Record a proposal's outcome as its call's result on the recorded chat.
    async fn finish_membership_call(
        transaction: &mut Transaction<'_, Sqlite>,
        (chat_id, inference_id): (i64, i64),
        (tool_call_id, tool_execution_id): (&str, i64),
        status: &str,
        content: String,
    ) -> Result<()> {
        let (_message_id, content_id) = Self::insert_message(
            transaction,
            chat_id,
            &Message::tool_result(tool_call_id.to_string(), content),
            Some(inference_id),
            Some(tool_execution_id),
            None,
            MessageOrigin::Conversation,
        )
        .await?;
        let updated = sqlx::query!(
            "UPDATE tool_execution SET status = ?, result_content_id = ?, finished_at = CURRENT_TIMESTAMP \
             WHERE id = ? AND finished_at IS NULL",
            status,
            content_id,
            tool_execution_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("completing membership change tool_execution {tool_execution_id}"))?;
        ensure!(
            updated.rows_affected() == 1,
            "tool_execution {tool_execution_id} is missing or already finished"
        );
        Ok(())
    }

    /// A new agent with a chat that continues the given `(chat, position)` sources. Returns the
    /// chat, which belongs to an interaction group once `attach_chat` is called for it.
    pub(super) async fn new_interaction_group_chat(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        sources: &[(i64, i64)],
    ) -> Result<i64> {
        let agent_id = sqlx::query_scalar!(
            "INSERT INTO agent (world_id) VALUES (?) RETURNING id",
            world_id
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| {
            format!("creating an agent for an interaction group chat in world {world_id}")
        })?;
        let chat_id = Self::create_agent_history(transaction, agent_id).await?;
        for (ordinal, (source_chat_id, through_position)) in sources.iter().enumerate() {
            let ordinal = i64::try_from(ordinal).expect("parent ordinal fits in i64");
            sqlx::query!(
                "INSERT INTO chat_source (chat_id, ordinal, source_chat_id, through_position) \
                 VALUES (?, ?, ?, ?)",
                chat_id,
                ordinal,
                source_chat_id,
                through_position,
            )
            .execute(&mut **transaction)
            .await
            .context("linking a chat to its parent")?;
        }
        Ok(chat_id)
    }

    /// The chat belongs to the interaction group, whose GM is its agent while the interaction group points at it.
    /// It is then a GM chat, so it takes its fixed place in the world's chat graph.
    pub(super) async fn attach_chat(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
        interaction_group_id: i64,
    ) -> Result<()> {
        sqlx::query!(
            "UPDATE chat SET interaction_group_id = ? WHERE id = ?",
            interaction_group_id,
            chat_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| {
            format!("giving chat {chat_id} to interaction group {interaction_group_id}")
        })?;
        Self::position_chat(transaction, chat_id).await
    }

    /// Create an interaction group whose chat continues the given parents, sharing the given world and
    /// location. Returns the new interaction group's id and chat.
    pub(super) async fn spawn_interaction_group_chat(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        location_id: i64,
        name: &str,
        sources: &[(i64, i64)],
    ) -> Result<(i64, i64)> {
        let chat_id = Self::new_interaction_group_chat(transaction, world_id, sources).await?;
        let interaction_group_id = sqlx::query_scalar!(
            "INSERT INTO interaction_group (world_id, name, location_id, chat_id) \
             VALUES (?, ?, ?, ?) RETURNING id",
            world_id,
            name,
            location_id,
            chat_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .context("creating new interaction group")?;
        Self::attach_chat(transaction, chat_id, interaction_group_id).await?;
        Ok((interaction_group_id, chat_id))
    }

    async fn current_chat(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
    ) -> Result<i64> {
        sqlx::query_scalar!(
            "SELECT chat_id FROM interaction_group WHERE id = ?",
            interaction_group_id
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("loading interaction group {interaction_group_id}'s chat"))
    }

    /// The interaction group's characters are about to change, so its GM agent and chat are closed and a new
    /// GM agent's chat continues it, together with any `joining` chats (a `(chat, position)`
    /// each). The closed chat records its interaction group and who was in it. Call this before anyone moves.
    /// A character is placed in the interaction group: its chat is closed with who was in it, unless nothing
    /// has been written to it, in which case there is nothing for the newcomer to be wrongly
    /// said to have perceived.
    pub(super) async fn replace_written_chat(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
    ) -> Result<()> {
        let chat = Self::current_chat(transaction, interaction_group_id).await?;
        if Self::settled_position(transaction, chat).await? < 0 {
            return Ok(());
        }
        Self::replace_chat(transaction, interaction_group_id, &[]).await
    }

    /// Close the interaction group's chat and make the one that continues it, together with the `joining`
    /// chats.
    async fn replace_chat(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
        joining: &[(i64, i64)],
    ) -> Result<()> {
        Self::close_chat(transaction, interaction_group_id).await?;
        Self::open_chat(transaction, interaction_group_id, joining).await
    }

    /// Record who is in the interaction group's chat and that it was the interaction group's, unless an earlier
    /// call of the same reply already did: a chat's participants are those it had when it was closed.
    async fn close_chat(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
    ) -> Result<()> {
        let closed: bool = sqlx::query_scalar!(
            "SELECT chat.interaction_group_name IS NOT NULL AS \"closed!: bool\" FROM interaction_group \
             JOIN chat ON chat.id = interaction_group.chat_id WHERE interaction_group.id = ?",
            interaction_group_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("loading interaction group {interaction_group_id}'s chat"))?;
        if closed {
            return Ok(());
        }
        Self::record_chat_label(transaction, interaction_group_id).await
    }

    /// Make the chat that continues the interaction group's closed chat, together with the `joining` chats.
    async fn open_chat(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
        joining: &[(i64, i64)],
    ) -> Result<()> {
        let (world_id, closed): (i64, i64) = sqlx::query!(
            "SELECT world_id, chat_id FROM interaction_group WHERE id = ?",
            interaction_group_id,
        )
        .map(|row| (row.world_id, row.chat_id))
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("loading interaction group {interaction_group_id}'s chat"))?;
        let through = Self::settled_position(transaction, closed).await?;
        let sources: Vec<(i64, i64)> = std::iter::once((closed, through))
            .chain(joining.iter().copied())
            .collect();
        let new_chat = Self::new_interaction_group_chat(transaction, world_id, &sources).await?;
        sqlx::query!(
            "UPDATE interaction_group SET chat_id = ? WHERE id = ?",
            new_chat,
            interaction_group_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("giving interaction group {interaction_group_id} its new chat"))?;
        Self::attach_chat(transaction, new_chat, interaction_group_id).await
    }

    /// Once a reply's calls are all applied: an interaction group left with no characters ends, and each
    /// other one whose characters changed gets the chat that continues its closed chat.
    pub(super) async fn finish_membership_changes(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        continuations: Continuations,
    ) -> Result<()> {
        Self::retire_empty_interaction_groups(transaction, world_id).await?;
        for (interaction_group_id, joining) in continuations.0 {
            let retired: bool = sqlx::query_scalar!(
                "SELECT retired_at IS NOT NULL AS \"retired!: bool\" FROM interaction_group WHERE id = ?",
                interaction_group_id,
            )
            .fetch_one(&mut **transaction)
            .await
            .with_context(|| format!("loading interaction group {interaction_group_id}"))?;
            if !retired {
                Self::open_chat(transaction, interaction_group_id, &joining).await?;
            }
        }
        Ok(())
    }

    /// Record the interaction group's name and current characters on its current chat.
    async fn record_chat_label(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
    ) -> Result<()> {
        sqlx::query!(
            "UPDATE chat SET interaction_group_name = interaction_group.name              FROM interaction_group WHERE interaction_group.id = ?1 AND chat.id = interaction_group.chat_id",
            interaction_group_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("recording interaction group {interaction_group_id}'s chat name"))?;
        sqlx::query!(
            "INSERT INTO chat_participant (chat_id, character_id)              SELECT interaction_group.chat_id, character_interaction_group.character_id FROM interaction_group              JOIN character_interaction_group ON character_interaction_group.interaction_group_id = interaction_group.id              WHERE interaction_group.id = ?",
            interaction_group_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("recording interaction group {interaction_group_id}'s chat participants"))?;
        Ok(())
    }

    /// Proposals recorded and applied at once, as a GM turn's end does, for tests that have no turn.
    #[cfg(test)]
    pub(crate) async fn apply_membership_for_test(
        &self,
        changes: MembershipChanges,
        world_id: i64,
    ) -> Result<()> {
        let mut accepted = AcceptedInteractionGroupChanges::default();
        self.record_membership_proposals(&mut accepted, changes)
            .await?;
        self.apply_accepted_membership(accepted, world_id, 60).await
    }

    /// A split applied in its own committed transaction, as the GM's tool batch does, for
    /// tests that need a world with more than one interaction group.
    #[cfg(test)]
    pub(crate) async fn split_interaction_group_for_test(
        &self,
        interaction_group: i64,
        target: Option<i64>,
        character_ids: Vec<i64>,
        names: (&str, &str),
    ) -> Result<(), String> {
        let world_id = self
            .interaction_group_chat(interaction_group)
            .await
            .unwrap()
            .world_id();
        let source = WorldInteractionGroup {
            id: interaction_group,
            chat: self
                .interaction_group_chat(interaction_group)
                .await
                .unwrap(),
        };
        let target = match target {
            Some(id) => Some(WorldInteractionGroup {
                id,
                chat: self.interaction_group_chat(id).await.unwrap(),
            }),
            None => None,
        };
        let mut transaction = self.pool.begin().await.unwrap();
        let mut continuations = Continuations::default();
        let result = Self::apply_split(
            &mut transaction,
            source,
            target,
            tools::SplitInteractionGroup {
                character_ids,
                current_name: names.0.into(),
                target_name: names.1.into(),
                continue_with_character_id: None,
            },
            60,
            &mut continuations,
        )
        .await;
        let result = match result {
            Ok(()) => Ok(()),
            Err(error) if error.is::<Rejection>() => Err(rejection_text(&error)),
            Err(error) => panic!("applying a split failed: {error:#}"),
        };
        Self::finish_membership_changes(&mut transaction, world_id, continuations)
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        result
    }

    /// `split_group`: the named characters leave the GM's interaction group for a new interaction group, or for the
    /// target interaction group, which keeps its identity and gains them. An interaction group left with no characters is
    /// retired once the reply is applied; any interaction group whose characters changed gets a new chat (design.md's "Split").
    /// Returns the tool result text; a mistake in the proposal is a `Rejection`, found before
    /// anything is written.
    pub(super) async fn apply_split(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group: WorldInteractionGroup,
        target: Option<WorldInteractionGroup>,
        split: tools::SplitInteractionGroup,
        presence_seconds: u64,
        continuations: &mut Continuations,
    ) -> Result<()> {
        SplitPlan::check(transaction, interaction_group, target, split)
            .await?
            .apply(transaction, presence_seconds, continuations)
            .await
    }

    /// The location of an interaction group that has not been retired.
    async fn active_interaction_group_location(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
        action: &str,
    ) -> Result<i64> {
        let (location_id, retired_at): (i64, Option<String>) = sqlx::query!(
            "SELECT location_id, retired_at FROM interaction_group WHERE id = ?",
            interaction_group_id,
        )
        .map(|row| (row.location_id, row.retired_at))
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| {
            format!("loading interaction group {interaction_group_id} for {action}")
        })?;
        if retired_at.is_some() {
            return reject(format!("group {interaction_group_id} is already retired"));
        }
        Ok(location_id)
    }

    /// The last position of a chat's history that has settled.
    async fn settled_position(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
    ) -> Result<i64> {
        sqlx::query_scalar!("SELECT next_position - 1 FROM chat WHERE id = ?", chat_id,)
            .fetch_one(&mut **transaction)
            .await
            .with_context(|| format!("loading chat {chat_id}'s settled position"))
    }

    async fn move_characters(
        transaction: &mut Transaction<'_, Sqlite>,
        character_ids: &[i64],
        interaction_group_id: i64,
    ) -> Result<()> {
        for character_id in character_ids {
            Self::move_character_to_interaction_group(
                transaction,
                *character_id,
                interaction_group_id,
            )
            .await?;
        }
        Ok(())
    }

    async fn move_character_to_interaction_group(
        transaction: &mut Transaction<'_, Sqlite>,
        character_id: i64,
        interaction_group_id: i64,
    ) -> Result<()> {
        sqlx::query!(
            "UPDATE character_interaction_group SET interaction_group_id = ? WHERE character_id = ?",
            interaction_group_id,
            character_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("moving character {character_id} into interaction group {interaction_group_id}"))?;
        Ok(())
    }

    /// Interaction groups are deleted only when their last character has left: those with nobody once a
    /// reply's changes are all applied.
    pub(super) async fn retire_empty_interaction_groups(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
    ) -> Result<()> {
        let empty: Vec<i64> = sqlx::query_scalar!(
            "SELECT id FROM interaction_group WHERE world_id = ? AND retired_at IS NULL              AND NOT EXISTS (SELECT 1 FROM character_interaction_group WHERE interaction_group_id = interaction_group.id)",
            world_id,
        )
        .fetch_all(&mut **transaction)
        .await
        .context("finding interaction groups with no characters")?;
        for interaction_group_id in empty {
            Self::retire_interaction_group(transaction, interaction_group_id).await?;
        }
        Ok(())
    }

    /// A retired interaction group keeps its history but gives up its name, which another
    /// active interaction group in the world may then use.
    async fn retire_interaction_group(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
    ) -> Result<()> {
        Self::close_chat(transaction, interaction_group_id).await?;
        sqlx::query!(
            "UPDATE interaction_group SET retired_at = CURRENT_TIMESTAMP, name = name || ' (retired ' || id || ')' \
             WHERE id = ?",
            interaction_group_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("retiring interaction group {interaction_group_id}"))?;
        Ok(())
    }

    /// `name`, or the first of "name 2", "name 3", ... that no interaction group with characters has, other
    /// than the interaction groups in `other_than` (an interaction group renamed may keep its own name). A name the model
    /// chose never fails a call because another interaction group was already called that.
    async fn unique_interaction_group_name(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        name: &str,
        other_than: &[i64],
    ) -> Result<String> {
        let other_than = serde_json::to_string(other_than)?;
        let mut candidate = name.trim().to_string();
        let mut number = 1;
        loop {
            let taken: i64 = sqlx::query_scalar!(
                "SELECT COUNT(*) FROM interaction_group WHERE world_id = ? AND name = ? AND retired_at IS NULL \
                 AND id NOT IN (SELECT value FROM json_each(?)) \
                 AND EXISTS (SELECT 1 FROM character_interaction_group WHERE interaction_group_id = interaction_group.id)",
                world_id,
                candidate,
                other_than,
            )
            .fetch_one(&mut **transaction)
            .await
            .context("checking an interaction group name")?;
            if taken == 0 {
                return Ok(candidate);
            }
            number += 1;
            candidate = format!("{} {number}", name.trim());
        }
    }

    async fn rename_interaction_group(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        interaction_group_id: i64,
        name: &str,
    ) -> Result<()> {
        let name = Self::unique_interaction_group_name(
            transaction,
            world_id,
            name,
            &[interaction_group_id],
        )
        .await?;
        sqlx::query!(
            "UPDATE interaction_group SET name = ? WHERE id = ?",
            name,
            interaction_group_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("renaming interaction group {interaction_group_id}"))?;
        Ok(())
    }

    /// Narrated membership follows characters; the earliest shared window
    /// follows the resulting interaction groups. An interaction group that was a source and persists keeps its
    /// row, with its pending deadline replaced. This runs inside the topology transaction.
    async fn transfer_presence(
        transaction: &mut Transaction<'_, Sqlite>,
        sources: &[i64],
        targets: &[i64],
        presence_seconds: u64,
    ) -> Result<()> {
        let sources_json = serde_json::to_string(sources)?;
        let states = sqlx::query_as!(PresenceNarrationRow,
            "SELECT interaction_group_id, last_announced_character_ids, due_at, generation, waiting_for_return AS \"waiting_for_return: bool\" \
             FROM presence_narration WHERE interaction_group_id IN (SELECT value FROM json_each(?))",
            sources_json,
        ).fetch_all(&mut **transaction).await.context("loading source presence state")?
            .into_iter().map(TryInto::try_into).collect::<Result<Vec<PresenceNarration>>>()?;
        let mut announced: Vec<i64> = states
            .iter()
            .flat_map(|state| state.last_announced_character_ids.iter().copied())
            .collect();
        announced.sort_unstable();
        announced.dedup();
        let deadline = states
            .iter()
            .filter_map(|state| state.due_at.as_ref())
            .min();
        for interaction_group_id in targets {
            let members: Vec<i64> = sqlx::query_scalar!(
                "SELECT character_id FROM character_interaction_group WHERE interaction_group_id = ? ORDER BY character_id",
                interaction_group_id,
            )
            .fetch_all(&mut **transaction)
            .await
            .context("loading resulting interaction group membership")?;
            let online = Self::ready_online_characters(transaction, *interaction_group_id).await?;
            let announced: Vec<i64> = announced
                .iter()
                .copied()
                .filter(|id| members.contains(id))
                .collect();
            let announced_json = Json(&announced);
            let waiting_for_return = online.is_empty();
            let needs_window = !waiting_for_return && online != announced;
            let presence_seconds = i64::try_from(presence_seconds)?;
            sqlx::query!(
                "INSERT INTO presence_narration (interaction_group_id, last_announced_character_ids, due_at, waiting_for_return) \
                 VALUES (?1, ?2, CASE WHEN ?3 IS NOT NULL THEN ?3 WHEN ?4 THEN datetime(CURRENT_TIMESTAMP, ?5 || ' seconds') END, ?6) \
                 ON CONFLICT (interaction_group_id) DO UPDATE SET last_announced_character_ids = excluded.last_announced_character_ids, \
                 due_at = excluded.due_at, waiting_for_return = excluded.waiting_for_return, \
                 generation = generation + 1",
                interaction_group_id,
                announced_json,
                deadline,
                needs_window,
                presence_seconds,
                waiting_for_return,
            )
                .execute(&mut **transaction).await.context("transferring interaction group presence")?;
        }
        let retiring: Vec<i64> = sources
            .iter()
            .copied()
            .filter(|id| !targets.contains(id))
            .collect();
        let retiring_json = serde_json::to_string(&retiring)?;
        sqlx::query!(
            "UPDATE presence_narration SET due_at = NULL, generation = generation + 1 \
             WHERE interaction_group_id IN (SELECT value FROM json_each(?))",
            retiring_json,
        )
        .execute(&mut **transaction)
        .await
        .context("invalidating retired presence deadlines")?;
        Ok(())
    }
}

/// Where the interaction groups a proposal creates live.
#[derive(Clone, Copy)]
struct InteractionGroupSite {
    world_id: i64,
    location_id: i64,
}

impl InteractionGroupSite {
    /// A new interaction group named `name` (made unique among the world's active interaction groups)
    /// whose chat continues the given `(chat, position)` sources.
    async fn spawn_named(
        &self,
        transaction: &mut Transaction<'_, Sqlite>,
        name: &str,
        sources: &[(i64, i64)],
    ) -> Result<i64> {
        let name =
            Store::unique_interaction_group_name(transaction, self.world_id, name, &[]).await?;
        let (interaction_group_id, _) = Store::spawn_interaction_group_chat(
            transaction,
            self.world_id,
            self.location_id,
            &name,
            sources,
        )
        .await?;
        Ok(interaction_group_id)
    }
}

/// The interaction groups whose chats a reply's calls closed, each with the chats that join the chat that
/// continues it: made once every call is applied, since a group emptied by one call may be refilled by a later one
/// or end, and an interaction group that ends has no use for a new chat.
#[derive(Default)]
pub(super) struct Continuations(std::collections::BTreeMap<i64, Vec<(i64, i64)>>);

impl Continuations {
    fn continue_chat(&mut self, interaction_group_id: i64, joining: &[(i64, i64)]) {
        self.0
            .entry(interaction_group_id)
            .or_default()
            .extend_from_slice(joining);
    }

    fn joining(&self, interaction_group_id: i64) -> Vec<(i64, i64)> {
        self.0
            .get(&interaction_group_id)
            .cloned()
            .unwrap_or_default()
    }
}

/// A split that passed every check, ready to write.
struct SplitPlan {
    site: InteractionGroupSite,
    interaction_group: WorldInteractionGroup,
    /// The interaction group the characters join, when they do not form a new one.
    target: Option<WorldInteractionGroup>,
    leaving: Vec<i64>,
    remaining: Vec<i64>,
    /// The name of the interaction group left behind, if anyone stays.
    stay_name: String,
    /// The name of the interaction group the characters are in afterwards.
    leave_name: String,
}

impl SplitPlan {
    async fn check(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group: WorldInteractionGroup,
        target: Option<WorldInteractionGroup>,
        split: tools::SplitInteractionGroup,
    ) -> Result<Self> {
        let interaction_group_id = interaction_group.id;
        let location_id =
            Store::active_interaction_group_location(transaction, interaction_group_id, "split")
                .await?;
        let current: Vec<i64> = sqlx::query_scalar!(
            "SELECT character_id FROM character_interaction_group WHERE interaction_group_id = ? ORDER BY character_id",
            interaction_group_id,
        )
        .fetch_all(&mut **transaction)
        .await
        .with_context(|| format!("loading interaction group {interaction_group_id}'s current membership"))?;
        let (leaving, remaining) = split_members(
            interaction_group_id,
            &current,
            &split.character_ids,
            split.continue_with_character_id,
        )?;
        if let Some(target) = &target {
            Self::check_target(transaction, interaction_group_id, location_id, target.id).await?;
        }
        check_split_names(&split, !remaining.is_empty())?;
        Ok(Self {
            site: InteractionGroupSite {
                world_id: interaction_group.chat.world_id(),
                location_id,
            },
            interaction_group,
            target,
            leaving,
            remaining,
            stay_name: split.current_name,
            leave_name: split.target_name,
        })
    }

    async fn check_target(
        transaction: &mut Transaction<'_, Sqlite>,
        interaction_group_id: i64,
        location_id: i64,
        target_id: i64,
    ) -> Result<()> {
        let target_location: i64 = sqlx::query_scalar!(
            "SELECT location_id FROM interaction_group WHERE id = ?",
            target_id
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("loading target interaction group {target_id}"))?;
        if target_id == interaction_group_id || target_location != location_id {
            return reject(format!(
                "target_group_id must be another group at this location, not {target_id}"
            ));
        }
        Ok(())
    }

    async fn apply(
        self,
        transaction: &mut Transaction<'_, Sqlite>,
        presence_seconds: u64,
        continuations: &mut Continuations,
    ) -> Result<()> {
        let destination = self
            .update_interaction_groups_and_chats(transaction, continuations)
            .await?;
        Store::move_characters(transaction, &self.leaving, destination).await?;
        self.settle_interaction_groups(transaction, destination, presence_seconds)
            .await
    }

    /// Close the chat of each interaction group whose characters change, while it still records who was
    /// in it, and make the interaction group they end up in. Each closed chat is continued once the whole reply is
    /// applied (`Continuations`), and only if its interaction group still has characters: an interaction group left
    /// with nobody stays until then, since a later call may move characters into it. Returns the interaction group
    /// the characters end up in.
    async fn update_interaction_groups_and_chats(
        &self,
        transaction: &mut Transaction<'_, Sqlite>,
        continuations: &mut Continuations,
    ) -> Result<i64> {
        let source = self.interaction_group.id;
        // What the characters carry with them: the source's chat as it settled, and what an earlier call of the same
        // reply already brought into the source.
        let source_chat = Store::current_chat(transaction, source).await?;
        let leaving_from: Vec<(i64, i64)> = std::iter::once((
            source_chat,
            Store::settled_position(transaction, source_chat).await?,
        ))
        .chain(continuations.joining(source))
        .collect();
        Store::close_chat(transaction, source).await?;
        continuations.continue_chat(source, &[]);
        if !self.remaining.is_empty() {
            Store::rename_interaction_group(
                transaction,
                self.site.world_id,
                source,
                &self.stay_name,
            )
            .await?;
        }
        match &self.target {
            Some(target) => {
                Store::close_chat(transaction, target.id).await?;
                continuations.continue_chat(target.id, &leaving_from);
                Store::rename_interaction_group(
                    transaction,
                    self.site.world_id,
                    target.id,
                    &self.leave_name,
                )
                .await?;
                Ok(target.id)
            }
            None => {
                self.site
                    .spawn_named(transaction, &self.leave_name, &leaving_from)
                    .await
            }
        }
    }

    /// Narrated presence follows the characters, and work collected for an interaction group whose scene
    /// changed no longer applies.
    async fn settle_interaction_groups(
        &self,
        transaction: &mut Transaction<'_, Sqlite>,
        destination: i64,
        presence_seconds: u64,
    ) -> Result<()> {
        let sources: Vec<i64> = std::iter::once(self.interaction_group.id)
            .chain(self.target.as_ref().map(|target| target.id))
            .collect();
        let mut results = vec![destination];
        if !self.remaining.is_empty() {
            results.push(self.interaction_group.id);
        }
        Store::transfer_presence(transaction, &sources, &results, presence_seconds).await?;
        for interaction_group_id in &sources {
            Store::supersede_interaction_group_collections(transaction, *interaction_group_id)
                .await?;
        }
        for interaction_group_id in results.iter().filter(|id| sources.contains(id)) {
            Store::advance_scene_revision(transaction, *interaction_group_id).await?;
        }
        Ok(())
    }
}

/// Who leaves an interaction group and who stays, given who is in it and who was named.
fn split_members(
    interaction_group_id: i64,
    current: &[i64],
    named: &[i64],
    continue_with: Option<i64>,
) -> Result<(Vec<i64>, Vec<i64>)> {
    let mut leaving = named.to_vec();
    leaving.sort_unstable();
    let distinct = leaving.windows(2).all(|pair| pair[0] != pair[1]);
    if leaving.is_empty() || !distinct || leaving.iter().any(|id| !current.contains(id)) {
        return reject(format!(
            "character_ids must be a nonempty list of distinct characters in group {interaction_group_id}"
        ));
    }
    if let Some(continue_with) = continue_with
        && !current.contains(&continue_with)
    {
        return reject(format!(
            "continue_with_character_id {continue_with} is not a member of group {interaction_group_id}"
        ));
    }
    let remaining = current
        .iter()
        .copied()
        .filter(|id| !leaving.contains(id))
        .collect();
    Ok((leaving, remaining))
}

/// The interaction group the characters end up in needs a name, and so does the one left behind if anyone
/// stays.
fn check_split_names(split: &tools::SplitInteractionGroup, someone_stays: bool) -> Result<()> {
    if split.target_name.trim().is_empty()
        || (someone_stays && split.current_name.trim().is_empty())
    {
        return reject("group names must not be empty");
    }
    Ok(())
}

/// A proposal scoped to the interaction groups it names.
fn scope_change(
    change: tools::MembershipChange,
    interaction_groups: Vec<WorldInteractionGroup>,
) -> tools::MembershipChange<WorldInteractionGroup> {
    let mut interaction_groups = interaction_groups.into_iter();
    tools::MembershipChange {
        interaction_group_id: interaction_groups
            .next()
            .expect("a proposal resolves its own interaction group"),
        target_interaction_group_id: interaction_groups.next(),
        split: change.split,
    }
}
