//! The world-wide graph of GM chats that Developer Mode pages (design.md's "Developer navigation"):
//! every GM chat of a world, newest first, with the older chats it continues and who was in it. The
//! browser keeps the loaded pages and draws the graph; nothing about the layout is stored here.
//!
//! A chat continues only older chats (`chat_source` requires smaller IDs), so paging by descending
//! chat ID always lists a chat before its sources and needs no sorting of the whole graph.

use std::collections::HashMap;

use anyhow::{Context, Result};

use super::Store;
use crate::inspection::{
    ChatGraphNode, ChatGraphPage, ChatGraphUpdate, ChatSource, InteractionGroupLabel, Participants,
};

impl Store {
    /// Up to `limit` GM chats of the world, newest first, older than `before` and no newer than
    /// `snapshot` (the newest GM chat when the view opened; `None` opens one now).
    pub async fn chat_graph_page(
        &self,
        viewer_id: i64,
        world_id: i64,
        snapshot: Option<i64>,
        before: Option<i64>,
        limit: i64,
    ) -> Result<ChatGraphPage> {
        self.inspecting(viewer_id, world_id).await?;
        let snapshot = match snapshot {
            Some(snapshot) => snapshot,
            None => self.newest_gm_chat(world_id).await?,
        };
        let limit_len = usize::try_from(limit).context("a page limit is positive")?;
        let mut chats = self
            .gm_chats_before(world_id, snapshot, before.unwrap_or(i64::MAX), limit + 1)
            .await?;
        // One extra row says whether an older page exists without a second query.
        let has_more = chats.len() > limit_len;
        chats.truncate(limit_len);
        let next_before = has_more.then(|| chats.last().map(|chat| chat.id)).flatten();

        let (nodes, groups) = self.graph_nodes(world_id, chats).await?;
        Ok(ChatGraphPage {
            snapshot,
            nodes,
            groups,
            next_before,
        })
    }

    /// What a browser's graph is missing: up to `limit` chats of the world newer than `after`, oldest first,
    /// and the chats of `current` as they are now. A request that names a chat of another world gets nothing for it.
    pub async fn chat_graph_updates(
        &self,
        viewer_id: i64,
        world_id: i64,
        after: i64,
        current: &[i64],
        limit: i64,
    ) -> Result<ChatGraphUpdate> {
        self.inspecting(viewer_id, world_id).await?;
        let limit_len = usize::try_from(limit).context("a page limit is positive")?;
        let mut newer = self.gm_chats_after(world_id, after, limit + 1).await?;
        let more = newer.len() > limit_len;
        newer.truncate(limit_len);
        let (newer, groups) = self.graph_nodes(world_id, newer).await?;
        let held = self.gm_chats_with_ids(world_id, current).await?;
        let (current, _) = self.graph_nodes(world_id, held).await?;
        Ok(ChatGraphUpdate {
            newer,
            more,
            current,
            groups,
        })
    }

    /// The nodes of `chats`, in their order, and the groups they belong to.
    async fn graph_nodes(
        &self,
        world_id: i64,
        chats: Vec<GmChatRow>,
    ) -> Result<(Vec<ChatGraphNode>, Vec<InteractionGroupLabel>)> {
        let ids: Vec<i64> = chats.iter().map(|chat| chat.id).collect();
        let mut sources = self.sources_of(&ids).await?;
        let participants = self.participants_by_chat(&ids).await?;
        let mut group_ids: Vec<i64> = chats.iter().map(|chat| chat.interaction_group_id).collect();
        group_ids.sort_unstable();
        group_ids.dedup();
        let groups = self.group_labels(world_id, &group_ids).await?;
        let nodes = chats
            .into_iter()
            .map(|chat| ChatGraphNode {
                chat_id: chat.id,
                interaction_group_id: chat.interaction_group_id,
                current: !chat.closed,
                sources: sources.remove(&chat.id).unwrap_or_default(),
                participants: participants.get(&chat.id).copied().unwrap_or_default(),
            })
            .collect();
        Ok((nodes, groups))
    }

    async fn gm_chats_after(
        &self,
        world_id: i64,
        after: i64,
        limit: i64,
    ) -> Result<Vec<GmChatRow>> {
        sqlx::query_as!(
            GmChatRow,
            "SELECT chat.id, chat.interaction_group_id AS \"interaction_group_id!: i64\", \
                    chat.interaction_group_name IS NOT NULL AS \"closed!: bool\" \
             FROM chat JOIN agent ON agent.id = chat.agent_id \
             WHERE agent.world_id = ? AND chat.interaction_group_id IS NOT NULL AND chat.id > ? \
             ORDER BY chat.id LIMIT ?",
            world_id,
            after,
            limit,
        )
        .fetch_all(&self.pool)
        .await
        .context("loading the GM chats made since")
    }

    async fn gm_chats_with_ids(&self, world_id: i64, chat_ids: &[i64]) -> Result<Vec<GmChatRow>> {
        let ids = serde_json::to_string(chat_ids).context("encoding chat ids")?;
        sqlx::query_as!(
            GmChatRow,
            "SELECT chat.id, chat.interaction_group_id AS \"interaction_group_id!: i64\", \
                    chat.interaction_group_name IS NOT NULL AS \"closed!: bool\" \
             FROM chat JOIN agent ON agent.id = chat.agent_id \
             JOIN json_each(?) AS wanted ON wanted.value = chat.id \
             WHERE agent.world_id = ? AND chat.interaction_group_id IS NOT NULL \
             ORDER BY chat.id",
            ids,
            world_id,
        )
        .fetch_all(&self.pool)
        .await
        .context("loading GM chats by ID")
    }

    async fn newest_gm_chat(&self, world_id: i64) -> Result<i64> {
        sqlx::query_scalar!(
            "SELECT COALESCE(MAX(chat.id), 0) AS \"id!: i64\" FROM chat \
             JOIN agent ON agent.id = chat.agent_id \
             WHERE agent.world_id = ? AND chat.interaction_group_id IS NOT NULL",
            world_id,
        )
        .fetch_one(&self.pool)
        .await
        .context("finding the newest GM chat")
    }

    async fn gm_chats_before(
        &self,
        world_id: i64,
        snapshot: i64,
        before: i64,
        limit: i64,
    ) -> Result<Vec<GmChatRow>> {
        sqlx::query_as!(
            GmChatRow,
            "SELECT chat.id, chat.interaction_group_id AS \"interaction_group_id!: i64\", \
                    chat.interaction_group_name IS NOT NULL AS \"closed!: bool\" \
             FROM chat JOIN agent ON agent.id = chat.agent_id \
             WHERE agent.world_id = ? AND chat.interaction_group_id IS NOT NULL \
               AND chat.id <= ? AND chat.id < ? \
             ORDER BY chat.id DESC LIMIT ?",
            world_id,
            snapshot,
            before,
            limit,
        )
        .fetch_all(&self.pool)
        .await
        .context("paging the world's GM chats")
    }

    /// The older chats each of `chat_ids` continues, in order.
    async fn sources_of(&self, chat_ids: &[i64]) -> Result<HashMap<i64, Vec<ChatSource>>> {
        let ids = serde_json::to_string(chat_ids).context("encoding chat ids")?;
        let mut sources: HashMap<i64, Vec<ChatSource>> = HashMap::new();
        for row in sqlx::query!(
            "SELECT chat_source.chat_id, chat_source.source_chat_id, chat_source.through_position \
             FROM chat_source JOIN json_each(?) AS page ON page.value = chat_source.chat_id \
             ORDER BY chat_source.chat_id, chat_source.ordinal",
            ids,
        )
        .fetch_all(&self.pool)
        .await
        .context("loading the sources of a page of chats")?
        {
            sources.entry(row.chat_id).or_default().push(ChatSource {
                chat_id: row.source_chat_id,
                through_position: row.through_position,
            });
        }
        Ok(sources)
    }

    /// Who was in each of `chat_ids`: the characters recorded when a chat closed, or, for a chat its group
    /// still uses, the group's own. A chat with none is empty, not unknown.
    pub(super) async fn participants_by_chat(
        &self,
        chat_ids: &[i64],
    ) -> Result<HashMap<i64, Participants>> {
        let mut counts = self.current_chat_participants(chat_ids).await?;
        counts.extend(self.closed_chat_participants(chat_ids).await?);
        Ok(counts)
    }

    /// The characters recorded on chats that have closed.
    async fn closed_chat_participants(
        &self,
        chat_ids: &[i64],
    ) -> Result<HashMap<i64, Participants>> {
        let ids = serde_json::to_string(chat_ids).context("encoding chat ids")?;
        Ok(sqlx::query!(
            "SELECT chat_participant.chat_id, COUNT(*) AS \"total!: i64\", \
                    COALESCE(SUM(character.role = 'pc'), 0) AS \"players!: i64\" \
             FROM chat_participant \
             JOIN character ON character.id = chat_participant.character_id \
             JOIN json_each(?) AS page ON page.value = chat_participant.chat_id \
             GROUP BY chat_participant.chat_id",
            ids,
        )
        .fetch_all(&self.pool)
        .await
        .context("counting the characters of closed chats")?
        .into_iter()
        .map(|row| {
            (
                row.chat_id,
                Participants {
                    players: row.players,
                    total: row.total,
                },
            )
        })
        .collect())
    }

    /// The characters of the groups whose current chat is one of `chat_ids`.
    async fn current_chat_participants(
        &self,
        chat_ids: &[i64],
    ) -> Result<HashMap<i64, Participants>> {
        let ids = serde_json::to_string(chat_ids).context("encoding chat ids")?;
        Ok(sqlx::query!(
            "SELECT interaction_group.chat_id, COUNT(*) AS \"total!: i64\", \
                    COALESCE(SUM(character.role = 'pc'), 0) AS \"players!: i64\" \
             FROM interaction_group \
             JOIN character_interaction_group \
               ON character_interaction_group.interaction_group_id = interaction_group.id \
             JOIN character ON character.id = character_interaction_group.character_id \
             JOIN json_each(?) AS page ON page.value = interaction_group.chat_id \
             GROUP BY interaction_group.chat_id",
            ids,
        )
        .fetch_all(&self.pool)
        .await
        .context("counting the characters of current chats")?
        .into_iter()
        .map(|row| {
            (
                row.chat_id,
                Participants {
                    players: row.players,
                    total: row.total,
                },
            )
        })
        .collect())
    }

    async fn group_labels(
        &self,
        world_id: i64,
        group_ids: &[i64],
    ) -> Result<Vec<InteractionGroupLabel>> {
        let ids = serde_json::to_string(group_ids).context("encoding group ids")?;
        sqlx::query_as!(
            InteractionGroupLabel,
            "SELECT interaction_group.id AS interaction_group_id, \
                    interaction_group.name AS interaction_group_name \
             FROM interaction_group JOIN json_each(?) AS page ON page.value = interaction_group.id \
             WHERE interaction_group.world_id = ? ORDER BY interaction_group.id",
            ids,
            world_id,
        )
        .fetch_all(&self.pool)
        .await
        .context("loading the interaction groups of a page of chats")
    }
}

/// A GM chat as stored, before its sources and participants are attached.
struct GmChatRow {
    id: i64,
    interaction_group_id: i64,
    /// True once the chat was replaced and its characters recorded.
    closed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenario::Scenario;
    use crate::store::{TestWorld, add_test_chat as add_chat};

    async fn newest_chat(store: &Store, world_id: i64) -> i64 {
        sqlx::query_scalar(
            "SELECT MAX(chat.id) FROM chat JOIN agent ON agent.id = chat.agent_id \
             WHERE agent.world_id = ? AND chat.interaction_group_id IS NOT NULL",
        )
        .bind(world_id)
        .fetch_one(&store.pool())
        .await
        .unwrap()
    }

    async fn all_pages(
        store: &Store,
        viewer: i64,
        world_id: i64,
        limit: i64,
    ) -> Vec<ChatGraphNode> {
        let first = store
            .chat_graph_page(viewer, world_id, None, None, limit)
            .await
            .unwrap();
        let snapshot = first.snapshot;
        let mut nodes = first.nodes;
        let mut next = first.next_before;
        while let Some(before) = next {
            let page = store
                .chat_graph_page(viewer, world_id, Some(snapshot), Some(before), limit)
                .await
                .unwrap();
            assert_eq!(
                page.snapshot, snapshot,
                "later pages keep the first page's snapshot"
            );
            assert!(i64::try_from(page.nodes.len()).unwrap() <= limit);
            nodes.extend(page.nodes);
            next = page.next_before;
        }
        nodes
    }

    fn shape(nodes: &[ChatGraphNode]) -> Vec<(i64, Vec<(i64, i64)>)> {
        nodes
            .iter()
            .map(|node| {
                let sources = node
                    .sources
                    .iter()
                    .map(|s| (s.chat_id, s.through_position))
                    .collect();
                (node.chat_id, sources)
            })
            .collect()
    }

    #[tokio::test]
    async fn pages_of_any_size_list_the_same_chats_with_their_sources_and_no_foreign_chats() {
        let TestWorld {
            db: _db,
            store,
            owner,
            installed,
            ..
        } = TestWorld::hut("graph-test", "warden@example.test", "Warden").await;
        store
            .set_developer_mode(owner.id, installed.world_id, true)
            .await
            .unwrap();
        let other_owner = store
            .find_or_create_user("other@example.test", "Other")
            .await
            .unwrap();
        let other = store
            .install_scenario(&other_owner, &Scenario::hut())
            .await
            .unwrap();
        let world = installed.world_id;

        // The hut's own GM chat, then two roots, a merge of them, a split of that, a merge of the
        // split (a diamond) and an independent head, with the other world's chats made in between.
        let start = newest_chat(&store, world).await;
        let r1 = add_chat(&store, world, "r1", &[]).await;
        add_chat(&store, other.world_id, "f1", &[]).await;
        let r2 = add_chat(&store, world, "r2", &[]).await;
        add_chat(&store, other.world_id, "f2", &[]).await;
        let m = add_chat(&store, world, "m", &[(r1, 3), (r2, 5)]).await;
        add_chat(&store, other.world_id, "f3", &[]).await;
        let s1 = add_chat(&store, world, "s1", &[(m, 2)]).await;
        let s2 = add_chat(&store, world, "s2", &[(m, 2)]).await;
        add_chat(&store, other.world_id, "f4", &[]).await;
        let j = add_chat(&store, world, "j", &[(s1, 1), (s2, 4)]).await;
        let h = add_chat(&store, world, "h", &[]).await;

        let expected = vec![
            (h, vec![]),
            (j, vec![(s1, 1), (s2, 4)]),
            (s2, vec![(m, 2)]),
            (s1, vec![(m, 2)]),
            (m, vec![(r1, 3), (r2, 5)]),
            (r2, vec![]),
            (r1, vec![]),
            (start, vec![]),
        ];
        for limit in [1, 2, 3, 50] {
            let nodes = all_pages(&store, owner.id, world, limit).await;
            assert_eq!(shape(&nodes), expected, "page size {limit}");
        }
    }

    #[tokio::test]
    async fn a_chat_made_after_the_snapshot_does_not_move_the_pages() {
        let TestWorld {
            db: _db,
            store,
            owner,
            installed,
            ..
        } = TestWorld::hut("graph-snapshot", "warden@example.test", "Warden").await;
        store
            .set_developer_mode(owner.id, installed.world_id, true)
            .await
            .unwrap();
        let world = installed.world_id;
        let a = add_chat(&store, world, "a", &[]).await;
        let b = add_chat(&store, world, "b", &[]).await;

        let first = store
            .chat_graph_page(owner.id, world, None, None, 1)
            .await
            .unwrap();
        assert_eq!(
            first.nodes.iter().map(|n| n.chat_id).collect::<Vec<_>>(),
            vec![b]
        );

        let newer = add_chat(&store, world, "newer", &[(b, 0)]).await;
        let second = store
            .chat_graph_page(owner.id, world, Some(first.snapshot), first.next_before, 1)
            .await
            .unwrap();
        assert_eq!(
            second.nodes.iter().map(|n| n.chat_id).collect::<Vec<_>>(),
            vec![a],
            "the next page continues the snapshot and does not shift for the newer chat"
        );
        let refreshed = store
            .chat_graph_page(owner.id, world, None, None, 1)
            .await
            .unwrap();
        assert_eq!(
            refreshed.nodes[0].chat_id, newer,
            "a new snapshot starts with the newest chat"
        );
        assert!(refreshed.snapshot > first.snapshot);
    }

    #[tokio::test]
    async fn a_group_is_named_once_and_its_chats_count_who_was_in_them() {
        let TestWorld {
            db: _db,
            store,
            owner,
            installed,
            ..
        } = TestWorld::hut("graph-labels", "warden@example.test", "Warden").await;
        store
            .set_developer_mode(owner.id, installed.world_id, true)
            .await
            .unwrap();
        let world = installed.world_id;
        let group_id = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let current = store
            .interaction_group_chat(group_id)
            .await
            .unwrap()
            .chat_id();
        let mara: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Mara'")
            .fetch_one(&store.pool())
            .await
            .unwrap();

        // A chat the hut's group already replaced: closed, with two recorded characters.
        let mut transaction = store.pool().begin().await.unwrap();
        let old = Store::new_interaction_group_chat(&mut transaction, world, &[])
            .await
            .unwrap();
        Store::attach_chat(&mut transaction, old, group_id)
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        for character_id in [installed.member.character_id, mara] {
            sqlx::query("INSERT INTO chat_participant (chat_id, character_id) VALUES (?, ?)")
                .bind(old)
                .bind(character_id)
                .execute(&store.pool())
                .await
                .unwrap();
        }
        sqlx::query("UPDATE chat SET interaction_group_name = 'player and Mara' WHERE id = ?")
            .bind(old)
            .execute(&store.pool())
            .await
            .unwrap();

        let page = store
            .chat_graph_page(owner.id, world, None, None, 50)
            .await
            .unwrap();
        let by_chat = |chat_id: i64| page.nodes.iter().find(|n| n.chat_id == chat_id).unwrap();
        assert_eq!(
            by_chat(old).participants,
            Participants {
                players: 1,
                total: 2
            }
        );
        assert_eq!(
            by_chat(current).participants,
            Participants {
                players: 1,
                total: 3
            },
            "a current chat counts its group's characters: the player, Mara and Toma"
        );
        assert_eq!(by_chat(old).interaction_group_id, group_id);
        assert!(by_chat(current).current && !by_chat(old).current);
        assert_eq!(
            page.groups,
            vec![InteractionGroupLabel {
                interaction_group_id: group_id,
                interaction_group_name: "charcoal hut".into(),
            }],
            "the group stores the name once, however many chats it has"
        );
    }

    #[tokio::test]
    async fn only_an_active_member_with_developer_mode_on_can_read_the_graph() {
        let TestWorld {
            db: _db,
            store,
            owner,
            installed,
            ..
        } = TestWorld::hut("graph-access", "warden@example.test", "Warden").await;
        let world = installed.world_id;
        let stranger = store
            .find_or_create_user("stranger@example.test", "Stranger")
            .await
            .unwrap();

        assert!(
            store
                .chat_graph_page(owner.id, world, None, None, 10)
                .await
                .is_err(),
            "developer mode is off"
        );
        store
            .set_developer_mode(owner.id, world, true)
            .await
            .unwrap();
        assert!(
            store
                .chat_graph_page(owner.id, world, None, None, 10)
                .await
                .is_ok()
        );
        assert!(
            store
                .chat_graph_page(stranger.id, world, None, None, 10)
                .await
                .is_err(),
            "a user who is not a member of the world"
        );
    }

    async fn world(name: &str) -> TestWorld {
        let world = TestWorld::hut(name, "warden@example.test", "Warden").await;
        world
            .store
            .set_developer_mode(world.owner.id, world.installed.world_id, true)
            .await
            .unwrap();
        world
    }

    async fn other_world(store: &Store) -> i64 {
        let owner = store
            .find_or_create_user("other@example.test", "Other")
            .await
            .unwrap();
        store
            .install_scenario(&owner, &Scenario::hut())
            .await
            .unwrap()
            .world_id
    }

    fn ids(nodes: &[ChatGraphNode]) -> Vec<i64> {
        nodes.iter().map(|node| node.chat_id).collect()
    }

    #[tokio::test]
    async fn chats_made_since_come_oldest_first_in_batches_and_only_from_this_world() {
        let world = world("graph-updates").await;
        let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
        let foreign = other_world(store).await;
        add_chat(store, world_id, "first", &[]).await;
        let held = store
            .chat_graph_page(viewer, world_id, None, None, 50)
            .await
            .unwrap();
        let newest = held.nodes[0].chat_id;

        let a = add_chat(store, world_id, "a", &[]).await;
        add_chat(store, foreign, "elsewhere", &[]).await;
        let b = add_chat(store, world_id, "b", &[(a, 2)]).await;
        let c = add_chat(store, world_id, "c", &[]).await;

        let batch = store
            .chat_graph_updates(viewer, world_id, newest, &[], 2)
            .await
            .unwrap();
        assert_eq!(ids(&batch.newer), [a, b], "oldest first, at most the limit");
        assert!(batch.more);
        assert_eq!(
            batch.newer[1].sources.len(),
            1,
            "a node carries its sources"
        );
        assert_eq!(batch.groups.len(), 2, "and its groups come with the chats");

        let rest = store
            .chat_graph_updates(viewer, world_id, b, &[], 2)
            .await
            .unwrap();
        assert_eq!(
            ids(&rest.newer),
            [c],
            "the next request continues from the last received"
        );
        assert!(!rest.more);
        let none = store
            .chat_graph_updates(viewer, world_id, c, &[], 2)
            .await
            .unwrap();
        assert!(none.newer.is_empty() && !none.more);
    }

    #[tokio::test]
    async fn held_chats_are_read_as_the_graph_page_shows_them_and_other_worlds_chats_are_not() {
        let world = world("graph-held").await;
        let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
        let foreign = other_world(store).await;
        let first = add_chat(store, world_id, "first", &[]).await;
        add_chat(store, world_id, "second", &[(first, 1)]).await;
        let foreign_chat = add_chat(store, foreign, "elsewhere", &[]).await;

        let page = store
            .chat_graph_page(viewer, world_id, None, None, 50)
            .await
            .unwrap();
        let mut held = ids(&page.nodes);
        held.push(foreign_chat);
        let update = store
            .chat_graph_updates(viewer, world_id, i64::MAX, &held, 50)
            .await
            .unwrap();
        let mut expected = page.nodes.clone();
        expected.sort_by_key(|node| node.chat_id);
        assert_eq!(
            update.current, expected,
            "each held chat as the page shows it, and no foreign chat"
        );
    }

    #[tokio::test]
    async fn only_a_viewer_who_may_inspect_the_world_reads_updates() {
        let world = world("graph-access").await;
        let (store, world_id) = (&world.store, world.installed.world_id);
        let stranger = store
            .find_or_create_user("stranger@example.test", "Stranger")
            .await
            .unwrap();
        assert!(
            store
                .chat_graph_updates(stranger.id, world_id, 0, &[], 10)
                .await
                .is_err()
        );
    }
}
