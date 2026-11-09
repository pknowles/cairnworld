//! Splitting and merging groups (design.md's "Split" and "Merge"). The GM's
//! grouping proposals are scoped to its world before anything is compacted,
//! then applied together in one transaction after the tool batch.

use anyhow::{Context, Result, ensure};
use sqlx::{Sqlite, SqliteConnection, Transaction, types::Json};

use super::{AgentBranch, MessageOrigin, PresenceNarration, PresenceNarrationRow, Store};
use crate::{
    llm::Message,
    tools::{self, Rejection, reject, rejection_text},
};

/// Immutable group ownership, resolved inside the invoking GM's world.
pub(super) struct WorldGroup {
    pub(super) id: i64,
    pub(super) branch: AgentBranch,
}

/// One recorded tool batch scoped before any merge preparation can run.
pub struct TopologyChanges {
    pub(super) inference_id: i64,
    pub(super) branch: AgentBranch,
    pub(super) changes: Vec<(String, i64, Result<tools::TopologyChange<WorldGroup>>)>,
}

impl TopologyChanges {
    pub fn merge_branches(&self) -> impl Iterator<Item = AgentBranch> + '_ {
        self.changes
            .iter()
            .flat_map(|(_, _, change)| -> Vec<AgentBranch> {
                match change {
                    Ok(tools::TopologyChange::Merge { group_ids, .. }) => {
                        group_ids.iter().map(|group| group.branch).collect()
                    }
                    Ok(tools::TopologyChange::Split {
                        group_id,
                        target_group_id: Some(target),
                        ..
                    }) => vec![group_id.branch, target.branch],
                    _ => Vec::new(),
                }
            })
    }
}

impl Store {
    /// Scope a complete proposal before exposing any source to compaction.
    pub async fn resolve_topology_changes(
        &self,
        inference_id: i64,
        changes: Vec<(String, i64, tools::TopologyChange)>,
    ) -> Result<TopologyChanges> {
        let mut connection = self
            .pool
            .acquire()
            .await
            .context("acquiring group-resolution connection")?;
        let (world_id, agent_id, branch_id): (i64, i64, i64) = sqlx::query!(
            "SELECT world_gm.world_id, world_gm.agent_id, history_entry.branch_id FROM inference \
             JOIN world_gm ON world_gm.agent_id = inference.agent_id \
             JOIN history_entry ON history_entry.id = inference.history_entry_id \
             WHERE inference.id = ?",
            inference_id,
        )
        .map(|row| (row.world_id, row.agent_id, row.branch_id))
        .fetch_optional(&mut *connection)
        .await
        .context("resolving topology invocation authority")?
        .with_context(|| {
            format!("inference {inference_id} does not belong to a world Game Master")
        })?;
        let mut resolved = Vec::with_capacity(changes.len());
        for (call_id, execution_id, change) in changes {
            let ids: Vec<i64> = match &change {
                tools::TopologyChange::Split {
                    group_id,
                    target_group_id,
                    ..
                } => std::iter::once(*group_id).chain(*target_group_id).collect(),
                tools::TopologyChange::Merge { group_ids, .. } => group_ids.clone(),
            };
            let groups = Self::resolve_groups(&mut connection, world_id, agent_id, &ids).await;
            let scoped = match groups {
                Ok(groups) => Ok(scope_change(change, groups)),
                // The proposal named a group the GM cannot use; the GM is told.
                Err(error) if error.is::<Rejection>() => Err(error),
                Err(error) => return Err(error),
            };
            resolved.push((call_id, execution_id, scoped));
        }
        Ok(TopologyChanges {
            inference_id,
            branch: AgentBranch {
                world_id,
                agent_id,
                branch_id,
            },
            changes: resolved,
        })
    }

    /// The groups with these ids as the GM's world has them; one that is
    /// retired, or belongs to another world or GM, is a mistake in the proposal.
    async fn resolve_groups(
        connection: &mut SqliteConnection,
        world_id: i64,
        agent_id: i64,
        ids: &[i64],
    ) -> Result<Vec<WorldGroup>> {
        let mut groups = Vec::with_capacity(ids.len());
        for &id in ids {
            let branch_id: Option<i64> = sqlx::query_scalar!(
                "SELECT \"group\".branch_id FROM \"group\" \
                 JOIN history_branch ON history_branch.id = \"group\".branch_id \
                 WHERE \"group\".id = ? AND \"group\".world_id = ? \
                 AND history_branch.agent_id = ? AND retired_at IS NULL",
                id,
                world_id,
                agent_id,
            )
            .fetch_optional(&mut *connection)
            .await
            .with_context(|| format!("resolving group {id} in world {world_id}"))?;
            let Some(branch_id) = branch_id else {
                return reject(format!("group {id} is unavailable in this world"));
            };
            groups.push(WorldGroup {
                id,
                branch: AgentBranch {
                    world_id,
                    agent_id,
                    branch_id,
                },
            });
        }
        Ok(groups)
    }

    /// Validate and apply every grouping proposal collected from one tool
    /// batch, in call order, in a single transaction (design.md's "Tool
    /// boundary"): each split/merge is checked against state as it stands at
    /// this point (which may already reflect an earlier proposal in the same
    /// batch), a stale or invalid one is rejected rather than applied, and
    /// every proposal's tool-result message is appended in call order
    /// alongside the ordinary calls this same batch already committed.
    pub async fn apply_topology_changes(
        &self,
        changes: TopologyChanges,
        presence_seconds: u64,
    ) -> Result<()> {
        let TopologyChanges {
            inference_id,
            branch,
            changes,
        } = changes;
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting topology change transaction")?;
        // Tool results stay on the recorded branch, even after a split retires it.
        let branch_id = branch.branch_id();
        for (tool_call_id, tool_execution_id, change) in changes {
            let applied = match change {
                Ok(change) => Self::apply_change(&mut transaction, change, presence_seconds).await,
                Err(rejection) => Err(rejection),
            };
            let (status, content) = match applied {
                Ok(text) => ("completed", text),
                Err(error) if error.is::<Rejection>() => ("rejected", rejection_text(&error)),
                Err(error) => return Err(error),
            };
            Self::finish_topology_call(
                &mut transaction,
                (branch_id, inference_id),
                (&tool_call_id, tool_execution_id),
                status,
                content,
            )
            .await?;
        }
        transaction
            .commit()
            .await
            .context("committing topology changes")?;
        Ok(())
    }

    /// Apply one proposal; a mistake in it is a `Rejection` and nothing is written.
    async fn apply_change(
        transaction: &mut Transaction<'_, Sqlite>,
        change: tools::TopologyChange<WorldGroup>,
        presence_seconds: u64,
    ) -> Result<String> {
        match change {
            tools::TopologyChange::Split {
                group_id,
                target_group_id,
                split,
            } => {
                Self::apply_split(
                    transaction,
                    group_id,
                    target_group_id,
                    split,
                    presence_seconds,
                )
                .await
            }
            tools::TopologyChange::Merge { group_ids, name } => {
                MergePlan::check(transaction, group_ids, name)
                    .await?
                    .apply(transaction, presence_seconds)
                    .await
            }
        }
    }

    /// Record a proposal's outcome as its call's result on the recorded branch.
    async fn finish_topology_call(
        transaction: &mut Transaction<'_, Sqlite>,
        (branch_id, inference_id): (i64, i64),
        (tool_call_id, tool_execution_id): (&str, i64),
        status: &str,
        content: String,
    ) -> Result<()> {
        let (_message_id, content_id) = Self::insert_message(
            transaction,
            branch_id,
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
        .with_context(|| format!("completing topology change tool_execution {tool_execution_id}"))?;
        ensure!(
            updated.rows_affected() == 1,
            "tool_execution {tool_execution_id} is missing or already finished"
        );
        Ok(())
    }

    /// Create one resulting group from a bounded parent, sharing the given
    /// world/location and cut through the parent branch's currently settled
    /// position. Returns the new group's id and branch id.
    pub(super) async fn spawn_group_branch(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        world_gm_agent_id: i64,
        location_id: i64,
        name: &str,
        parents: &[(i64, i64)],
    ) -> Result<(i64, i64)> {
        let branch_id = sqlx::query_scalar!(
            "INSERT INTO history_branch (agent_id) VALUES (?) RETURNING id",
            world_gm_agent_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .context("creating history branch for new group")?;
        for (ordinal, (parent_branch_id, through_position)) in parents.iter().enumerate() {
            let ordinal = i64::try_from(ordinal).expect("parent ordinal fits in i64");
            sqlx::query!(
                "INSERT INTO history_parent (branch_id, agent_id, ordinal, parent_branch_id, through_position) \
                 VALUES (?, ?, ?, ?, ?)",
                branch_id,
                world_gm_agent_id,
                ordinal,
                parent_branch_id,
                through_position,
            )
            .execute(&mut **transaction)
            .await
            .context("linking new group's branch to its parent")?;
        }
        let group_id = sqlx::query_scalar!(
            "INSERT INTO \"group\" (world_id, name, location_id, branch_id) \
             VALUES (?, ?, ?, ?) RETURNING id",
            world_id,
            name,
            location_id,
            branch_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .context("creating new group")?;
        Ok((group_id, branch_id))
    }

    /// A split applied in its own committed transaction, as the GM's tool batch does, for
    /// tests that need a world with more than one group. Returns the tool's result text.
    #[cfg(test)]
    pub(crate) async fn split_group_for_test(
        &self,
        group: i64,
        target: Option<i64>,
        character_ids: Vec<i64>,
        names: (&str, &str),
    ) -> Result<String, String> {
        let source = WorldGroup {
            id: group,
            branch: self.group_branch(group).await.unwrap(),
        };
        let target = match target {
            Some(id) => Some(WorldGroup {
                id,
                branch: self.group_branch(id).await.unwrap(),
            }),
            None => None,
        };
        let mut transaction = self.pool.begin().await.unwrap();
        let result = Self::apply_split(
            &mut transaction,
            source,
            target,
            tools::SplitGroup {
                character_ids,
                current_name: names.0.into(),
                target_name: names.1.into(),
                continue_with_character_id: None,
            },
            60,
        )
        .await;
        let result = match result {
            Ok(text) => Ok(text),
            Err(error) if error.is::<Rejection>() => Err(rejection_text(&error)),
            Err(error) => panic!("applying a split failed: {error:#}"),
        };
        transaction.commit().await.unwrap();
        result
    }

    /// `split_group`: the named characters leave the GM's group for a new group,
    /// or for the target group (which is merged with them). Groups are fungible
    /// (design.md's "Split"), so the group they leave and the group they reach
    /// are each a new branch parented on the settled positions of the groups
    /// they come from, and those groups retire. Returns the tool result text; a
    /// mistake in the proposal is a `Rejection`, found before anything is written.
    pub(super) async fn apply_split(
        transaction: &mut Transaction<'_, Sqlite>,
        group: WorldGroup,
        target: Option<WorldGroup>,
        split: tools::SplitGroup,
        presence_seconds: u64,
    ) -> Result<String> {
        SplitPlan::check(transaction, group, target, split)
            .await?
            .apply(transaction, presence_seconds)
            .await
    }

    /// The location of a group that has not been retired.
    async fn active_group_location(
        transaction: &mut Transaction<'_, Sqlite>,
        group_id: i64,
        action: &str,
    ) -> Result<i64> {
        let (location_id, retired_at): (i64, Option<String>) = sqlx::query!(
            "SELECT location_id, retired_at FROM \"group\" WHERE id = ?",
            group_id,
        )
        .map(|row| (row.location_id, row.retired_at))
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("loading group {group_id} for {action}"))?;
        if retired_at.is_some() {
            return reject(format!("group {group_id} is already retired"));
        }
        Ok(location_id)
    }

    /// The last position of a branch's history that has settled.
    async fn settled_position(
        transaction: &mut Transaction<'_, Sqlite>,
        branch_id: i64,
    ) -> Result<i64> {
        sqlx::query_scalar!(
            "SELECT next_position - 1 FROM history_branch WHERE id = ?",
            branch_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("loading branch {branch_id}'s settled position"))
    }

    async fn move_characters(
        transaction: &mut Transaction<'_, Sqlite>,
        character_ids: &[i64],
        group_id: i64,
    ) -> Result<()> {
        for character_id in character_ids {
            Self::move_character_to_group(transaction, *character_id, group_id).await?;
        }
        Ok(())
    }

    async fn move_character_to_group(
        transaction: &mut Transaction<'_, Sqlite>,
        character_id: i64,
        group_id: i64,
    ) -> Result<()> {
        sqlx::query!(
            "UPDATE character_group SET group_id = ? WHERE character_id = ?",
            group_id,
            character_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("moving character {character_id} into group {group_id}"))?;
        Ok(())
    }

    /// A retired group keeps its history but gives up its name, which another
    /// active group in the world may then use.
    async fn retire_group(transaction: &mut Transaction<'_, Sqlite>, group_id: i64) -> Result<()> {
        sqlx::query!(
            "UPDATE \"group\" SET retired_at = CURRENT_TIMESTAMP, name = name || ' (retired ' || id || ')', \
             final_members = (SELECT group_concat(member, ', ') FROM ( \
                 SELECT character.name AS member FROM character_group \
                 JOIN character ON character.id = character_group.character_id \
                 WHERE character_group.group_id = ?1 ORDER BY character.id)) \
             WHERE id = ?1",
            group_id,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("retiring group {group_id}"))?;
        Ok(())
    }

    /// `name`, or the first of "name 2", "name 3", ... no active group in the world has. A name
    /// the model chose never fails a call because another group was already called that.
    async fn unique_group_name(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        name: &str,
    ) -> Result<String> {
        let mut candidate = name.trim().to_string();
        let mut number = 1;
        loop {
            let taken: i64 = sqlx::query_scalar!(
                "SELECT COUNT(*) FROM \"group\" WHERE world_id = ? AND name = ? AND retired_at IS NULL",
                world_id,
                candidate,
            )
            .fetch_one(&mut **transaction)
            .await
            .context("checking a group name")?;
            if taken == 0 {
                return Ok(candidate);
            }
            number += 1;
            candidate = format!("{} {number}", name.trim());
        }
    }

    /// Narrated membership follows characters; the earliest shared window
    /// follows the resulting groups. This runs inside the topology transaction.
    async fn transfer_presence(
        transaction: &mut Transaction<'_, Sqlite>,
        sources: &[i64],
        targets: &[i64],
        presence_seconds: u64,
    ) -> Result<()> {
        let sources = serde_json::to_string(sources)?;
        let states = sqlx::query_as!(PresenceNarrationRow,
            "SELECT group_id, last_announced_character_ids, due_at, generation, waiting_for_return AS \"waiting_for_return: bool\" \
             FROM presence_narration WHERE group_id IN (SELECT value FROM json_each(?))",
            sources,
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
        for group_id in targets {
            let members: Vec<i64> = sqlx::query_scalar!(
                "SELECT character_id FROM character_group WHERE group_id = ? ORDER BY character_id",
                group_id,
            )
            .fetch_all(&mut **transaction)
            .await
            .context("loading resulting group membership")?;
            let online = Self::ready_online_characters(transaction, *group_id).await?;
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
                "INSERT INTO presence_narration (group_id, last_announced_character_ids, due_at, waiting_for_return) \
                 VALUES (?, ?, CASE WHEN ? IS NOT NULL THEN ? WHEN ? THEN datetime(CURRENT_TIMESTAMP, ? || ' seconds') END, ?)",
                group_id,
                announced_json,
                deadline,
                deadline,
                needs_window,
                presence_seconds,
                waiting_for_return,
            )
                .execute(&mut **transaction).await.context("transferring group presence")?;
        }
        sqlx::query!(
            "UPDATE presence_narration SET due_at = NULL, generation = generation + 1 WHERE group_id IN (SELECT value FROM json_each(?))",
            sources,
        ).execute(&mut **transaction).await.context("invalidating retired presence deadlines")?;
        Ok(())
    }
}

/// Where the groups a proposal creates live.
#[derive(Clone, Copy)]
struct GroupSite {
    world_id: i64,
    agent_id: i64,
    location_id: i64,
}

impl GroupSite {
    /// A new group named `name` (made unique among the world's active groups)
    /// whose history continues the given `(branch, position)` parents.
    async fn spawn_named(
        &self,
        transaction: &mut Transaction<'_, Sqlite>,
        name: &str,
        parents: &[(i64, i64)],
    ) -> Result<i64> {
        let name = Store::unique_group_name(transaction, self.world_id, name).await?;
        let (group_id, _) = Store::spawn_group_branch(
            transaction,
            self.world_id,
            self.agent_id,
            self.location_id,
            &name,
            parents,
        )
        .await?;
        Ok(group_id)
    }
}

/// A split that passed every check, ready to write.
struct SplitPlan {
    site: GroupSite,
    group_id: i64,
    /// The group the characters join, when they do not form a new one.
    target_id: Option<i64>,
    leaving: Vec<i64>,
    remaining: Vec<i64>,
    /// The `(branch, position)` the group left behind continues.
    stay_parent: (i64, i64),
    /// What the new group continues: both groups when it absorbs a target, in
    /// ascending group order as a merge does.
    leaving_parents: Vec<(i64, i64)>,
    stay_name: String,
    leave_name: String,
}

impl SplitPlan {
    async fn check(
        transaction: &mut Transaction<'_, Sqlite>,
        group: WorldGroup,
        target: Option<WorldGroup>,
        split: tools::SplitGroup,
    ) -> Result<Self> {
        let group_id = group.id;
        let location_id = Store::active_group_location(transaction, group_id, "split").await?;
        let current: Vec<i64> = sqlx::query_scalar!(
            "SELECT character_id FROM character_group WHERE group_id = ? ORDER BY character_id",
            group_id,
        )
        .fetch_all(&mut **transaction)
        .await
        .with_context(|| format!("loading group {group_id}'s current membership"))?;
        let (leaving, remaining) = split_members(
            group_id,
            &current,
            &split.character_ids,
            split.continue_with_character_id,
        )?;
        if let Some(target) = &target {
            Self::check_target(transaction, group_id, location_id, target.id).await?;
        }
        check_split_names(&split, !remaining.is_empty())?;
        let branch_id = group.branch.branch_id();
        let through = Store::settled_position(transaction, branch_id).await?;
        let mut leaving_parents = vec![(group_id, branch_id, through)];
        if let Some(target) = &target {
            let target_branch = target.branch.branch_id();
            let through = Store::settled_position(transaction, target_branch).await?;
            leaving_parents.push((target.id, target_branch, through));
        }
        leaving_parents.sort_unstable_by_key(|(id, ..)| *id);
        Ok(Self {
            site: GroupSite {
                world_id: group.branch.world_id(),
                agent_id: group.branch.agent_id(),
                location_id,
            },
            group_id,
            target_id: target.map(|target| target.id),
            leaving,
            remaining,
            stay_parent: (branch_id, through),
            leaving_parents: leaving_parents
                .into_iter()
                .map(|(_, branch, through)| (branch, through))
                .collect(),
            stay_name: split.current_name,
            leave_name: split.target_name,
        })
    }

    async fn check_target(
        transaction: &mut Transaction<'_, Sqlite>,
        group_id: i64,
        location_id: i64,
        target_id: i64,
    ) -> Result<()> {
        let target_location: i64 =
            sqlx::query_scalar!("SELECT location_id FROM \"group\" WHERE id = ?", target_id)
                .fetch_one(&mut **transaction)
                .await
                .with_context(|| format!("loading target group {target_id}"))?;
        if target_id == group_id || target_location != location_id {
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
    ) -> Result<String> {
        let sources: Vec<i64> = std::iter::once(self.group_id)
            .chain(self.target_id)
            .collect();
        // Retiring first frees the names, so a group can keep the name it had.
        for source in &sources {
            Store::retire_group(transaction, *source).await?;
        }
        let mut result_group_ids = Vec::new();
        if !self.remaining.is_empty() {
            let stay = self
                .site
                .spawn_named(transaction, &self.stay_name, &[self.stay_parent])
                .await?;
            Store::move_characters(transaction, &self.remaining, stay).await?;
            result_group_ids.push(stay);
        }
        let leave = self
            .site
            .spawn_named(transaction, &self.leave_name, &self.leaving_parents)
            .await?;
        Store::move_characters(transaction, &self.leaving, leave).await?;
        if let Some(target_id) = self.target_id {
            sqlx::query!(
                "UPDATE character_group SET group_id = ? WHERE group_id = ?",
                leave,
                target_id,
            )
            .execute(&mut **transaction)
            .await
            .with_context(|| format!("moving target group {target_id}'s characters"))?;
        }
        result_group_ids.push(leave);
        Store::transfer_presence(transaction, &sources, &result_group_ids, presence_seconds)
            .await?;
        for source in &sources {
            Store::supersede_group_collections(transaction, *source).await?;
        }
        let stayed = result_group_ids
            .first()
            .filter(|id| **id != leave)
            .map_or_else(String::new, |id| format!(" The others stay in group {id}."));
        Ok(format!(
            "Group {} split: the characters are now in group {leave}.{stayed}",
            self.group_id
        ))
    }
}

/// Who leaves a group and who stays, given who is in it and who was named.
fn split_members(
    group_id: i64,
    current: &[i64],
    named: &[i64],
    continue_with: Option<i64>,
) -> Result<(Vec<i64>, Vec<i64>)> {
    let mut leaving = named.to_vec();
    leaving.sort_unstable();
    let distinct = leaving.windows(2).all(|pair| pair[0] != pair[1]);
    if leaving.is_empty() || !distinct || leaving.iter().any(|id| !current.contains(id)) {
        return reject(format!(
            "character_ids must be a nonempty list of distinct characters in group {group_id}"
        ));
    }
    if let Some(continue_with) = continue_with
        && !current.contains(&continue_with)
    {
        return reject(format!(
            "continue_with_character_id {continue_with} is not a member of group {group_id}"
        ));
    }
    let remaining = current
        .iter()
        .copied()
        .filter(|id| !leaving.contains(id))
        .collect();
    Ok((leaving, remaining))
}

/// The new group needs a name, and so does the one left behind if anyone stays.
fn check_split_names(split: &tools::SplitGroup, someone_stays: bool) -> Result<()> {
    if split.target_name.trim().is_empty()
        || (someone_stays && split.current_name.trim().is_empty())
    {
        return reject("group names must not be empty");
    }
    Ok(())
}

/// A merge that passed every check, ready to write.
struct MergePlan {
    site: GroupSite,
    /// The groups merged, in ascending order.
    group_ids: Vec<i64>,
    /// The `(branch, position)` of each, which the new group continues.
    parents: Vec<(i64, i64)>,
    name: String,
}

impl MergePlan {
    /// `merge_groups`: union distinct, active, co-located groups in one world
    /// into a new group whose branch bounds all of their settled positions,
    /// sorted ascending for parent order (design.md's "Merge").
    async fn check(
        transaction: &mut Transaction<'_, Sqlite>,
        mut groups: Vec<WorldGroup>,
        name: String,
    ) -> Result<Self> {
        groups.sort_unstable_by_key(|group| group.id);
        groups.dedup_by_key(|group| group.id);
        if groups.len() < 2 {
            return reject("merge_group needs another group, not this one");
        }
        let authority = groups[0].branch;
        let mut location_id = None;
        let mut parents = Vec::new();
        for group in &groups {
            let group_location =
                Store::active_group_location(transaction, group.id, "merge").await?;
            if *location_id.get_or_insert(group_location) != group_location {
                return reject("merge_group needs a group at this location");
            }
            let branch_id = group.branch.branch_id();
            parents.push((
                branch_id,
                Store::settled_position(transaction, branch_id).await?,
            ));
        }
        if name.trim().is_empty() {
            return reject("the group name must not be empty");
        }
        Ok(Self {
            site: GroupSite {
                world_id: authority.world_id(),
                agent_id: authority.agent_id(),
                location_id: location_id.expect("at least two group ids were validated above"),
            },
            group_ids: groups.iter().map(|group| group.id).collect(),
            parents,
            name,
        })
    }

    async fn apply(
        self,
        transaction: &mut Transaction<'_, Sqlite>,
        presence_seconds: u64,
    ) -> Result<String> {
        for group_id in &self.group_ids {
            Store::retire_group(transaction, *group_id).await?;
        }
        let new_group_id = self
            .site
            .spawn_named(transaction, &self.name, &self.parents)
            .await?;
        for &group_id in &self.group_ids {
            sqlx::query!(
                "UPDATE character_group SET group_id = ? WHERE group_id = ?",
                new_group_id,
                group_id,
            )
            .execute(&mut **transaction)
            .await
            .with_context(|| {
                format!("moving group {group_id}'s characters into merged group {new_group_id}")
            })?;
            Store::supersede_group_collections(transaction, group_id).await?;
        }
        Store::transfer_presence(
            transaction,
            &self.group_ids,
            &[new_group_id],
            presence_seconds,
        )
        .await?;
        let merged: Vec<String> = self.group_ids.iter().map(i64::to_string).collect();
        Ok(format!(
            "Groups {} merged into group {new_group_id}.",
            merged.join(", ")
        ))
    }
}

/// A proposal scoped to the groups it names, in the order it named them.
fn scope_change(
    change: tools::TopologyChange,
    groups: Vec<WorldGroup>,
) -> tools::TopologyChange<WorldGroup> {
    match change {
        tools::TopologyChange::Split { split, .. } => {
            let mut groups = groups.into_iter();
            tools::TopologyChange::Split {
                group_id: groups.next().expect("split resolves its own group"),
                target_group_id: groups.next(),
                split,
            }
        }
        tools::TopologyChange::Merge { name, .. } => tools::TopologyChange::Merge {
            group_ids: groups,
            name,
        },
    }
}
