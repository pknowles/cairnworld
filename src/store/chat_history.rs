//! A chat's history for Developer Mode. A player, NPC or role agent has one chat that is never split or
//! merged, so its history is that chat's entries read straight through, in pages. A GM's chat runs on into
//! other chats where its group split or merged, which `history_path` reads as one path; it reads each
//! chat's entries through here, and nothing of crossings is in this file.

use anyhow::{Context, Result, ensure};

use super::{
    Store,
    history::{EntryKind, HistoryEntry},
};
use crate::inspection::{Direction, HistoryWindow, LinearCursor, LinearPage, RawHistoryEntry};

/// Entry IDs never reach this, so a read bounded by it is not bounded. A linear chat reads on to the
/// entries made since its window opened.
const NO_LIMIT: i64 = i64::MAX;

impl Store {
    /// Open a chat's history in the form its kind of chat has: a GM's path across chats, or any other
    /// agent's one chat.
    pub async fn open_history(
        &self,
        viewer_id: i64,
        world_id: i64,
        chat_id: i64,
        entry_id: Option<i64>,
        limit: i64,
    ) -> Result<HistoryWindow> {
        self.inspecting(viewer_id, world_id).await?;
        Ok(if self.chat_in_world(chat_id, world_id).await? {
            HistoryWindow::Path(
                self.history_window(viewer_id, world_id, chat_id, entry_id, limit)
                    .await?,
            )
        } else {
            HistoryWindow::Linear(
                self.linear_window(viewer_id, world_id, chat_id, entry_id, limit)
                    .await?,
            )
        })
    }

    /// Open a window on one chat: its entries from `entry_id` (or its first), and where each end continues.
    pub async fn linear_window(
        &self,
        viewer_id: i64,
        world_id: i64,
        chat_id: i64,
        entry_id: Option<i64>,
        limit: i64,
    ) -> Result<LinearPage> {
        self.inspecting(viewer_id, world_id).await?;
        self.chat_in_world(chat_id, world_id).await?;
        ensure!(limit > 0, "a history page holds at least one row");
        let position = match entry_id {
            Some(entry_id) => self.position_of_entry(chat_id, entry_id, NO_LIMIT).await?,
            None => 0,
        };
        let (rows, later) = self.read_linear_later(chat_id, position, limit).await?;
        Ok(LinearPage {
            rows,
            earlier: (position > 0).then_some(LinearCursor {
                chat_id,
                position: position - 1,
                direction: Direction::Earlier,
            }),
            later,
            agents: self.agents_of_chats(world_id, Some(&[chat_id])).await?,
        })
    }

    /// The page one end of a window asked for. The cursor came from the browser, so the viewer's access
    /// and the chat's world are checked again.
    pub async fn linear_continue(
        &self,
        viewer_id: i64,
        world_id: i64,
        cursor: LinearCursor,
        limit: i64,
    ) -> Result<LinearPage> {
        self.inspecting(viewer_id, world_id).await?;
        self.chat_in_world(cursor.chat_id, world_id).await?;
        ensure!(limit > 0, "a history page holds at least one row");
        match cursor.direction {
            Direction::Later => {
                let (rows, later) = self
                    .read_linear_later(cursor.chat_id, cursor.position, limit)
                    .await?;
                Ok(LinearPage {
                    rows,
                    earlier: None,
                    later,
                    agents: self
                        .agents_of_chats(world_id, Some(&[cursor.chat_id]))
                        .await?,
                })
            }
            Direction::Earlier => {
                let mut entries = self
                    .entries_up_to(cursor.chat_id, cursor.position, NO_LIMIT, limit + 1)
                    .await?;
                let limit = usize::try_from(limit).context("a page limit is positive")?;
                let more = entries.get(limit).map(|entry| entry.position);
                entries.truncate(limit);
                let mut rows = self.resolve_entries(entries).await?;
                rows.reverse();
                Ok(LinearPage {
                    rows,
                    earlier: more.map(|position| LinearCursor {
                        chat_id: cursor.chat_id,
                        position,
                        direction: Direction::Earlier,
                    }),
                    later: None,
                    agents: self
                        .agents_of_chats(world_id, Some(&[cursor.chat_id]))
                        .await?,
                })
            }
        }
    }

    async fn read_linear_later(
        &self,
        chat_id: i64,
        position: i64,
        limit: i64,
    ) -> Result<(Vec<RawHistoryEntry>, Option<LinearCursor>)> {
        let mut entries = self
            .entries_after(chat_id, position, None, NO_LIMIT, limit + 1)
            .await?;
        let limit = usize::try_from(limit).context("a page limit is positive")?;
        let later = entries.get(limit).map(|entry| LinearCursor {
            chat_id,
            position: entry.position,
            direction: Direction::Later,
        });
        entries.truncate(limit);
        Ok((self.resolve_entries(entries).await?, later))
    }

    /// The entries as the inspector shows them.
    pub(super) async fn resolve_entries(
        &self,
        entries: Vec<HistoryEntry>,
    ) -> Result<Vec<RawHistoryEntry>> {
        let mut resolved = Vec::with_capacity(entries.len());
        for entry in entries {
            resolved.push(self.resolve_raw_history_entry(entry).await?);
        }
        Ok(resolved)
    }

    /// The entries of `chat_id` from `position` to `through` (or the end), no newer than the entry
    /// `upper_entry_id`, at most `limit`, in order.
    pub(super) async fn entries_after(
        &self,
        chat_id: i64,
        position: i64,
        through: Option<i64>,
        upper_entry_id: i64,
        limit: i64,
    ) -> Result<Vec<HistoryEntry>> {
        let through = through.unwrap_or(i64::MAX);
        sqlx::query!(
            "SELECT id, position, kind FROM history_entry \
             WHERE chat_id = ? AND position >= ? AND position <= ? AND id <= ? \
             ORDER BY position LIMIT ?",
            chat_id,
            position,
            through,
            upper_entry_id,
            limit,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading entries of chat {chat_id}"))?
        .into_iter()
        .map(|row| entry_of(row.id, chat_id, row.position, &row.kind))
        .collect()
    }

    /// The entries of `chat_id` at or before `position`, no newer than the entry `upper_entry_id`, newest
    /// first, at most `limit`.
    pub(super) async fn entries_up_to(
        &self,
        chat_id: i64,
        position: i64,
        upper_entry_id: i64,
        limit: i64,
    ) -> Result<Vec<HistoryEntry>> {
        sqlx::query!(
            "SELECT id, position, kind FROM history_entry \
             WHERE chat_id = ? AND position <= ? AND id <= ? \
             ORDER BY position DESC LIMIT ?",
            chat_id,
            position,
            upper_entry_id,
            limit,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading earlier entries of chat {chat_id}"))?
        .into_iter()
        .map(|row| entry_of(row.id, chat_id, row.position, &row.kind))
        .collect()
    }

    pub(super) async fn position_of_entry(
        &self,
        chat_id: i64,
        entry_id: i64,
        upper_entry_id: i64,
    ) -> Result<i64> {
        sqlx::query_scalar!(
            "SELECT position FROM history_entry WHERE id = ? AND chat_id = ? AND id <= ?",
            entry_id,
            chat_id,
            upper_entry_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("finding a history entry")?
        .with_context(|| format!("history entry {entry_id} is not in chat {chat_id}"))
    }

    /// Whether `chat_id` is a GM's chat. Fails for a chat of another world.
    pub(super) async fn chat_in_world(&self, chat_id: i64, world_id: i64) -> Result<bool> {
        let found = sqlx::query_scalar!(
            "SELECT chat.interaction_group_id IS NOT NULL AS \"gm!: bool\" \
             FROM chat JOIN agent ON agent.id = chat.agent_id \
             WHERE chat.id = ? AND agent.world_id = ?",
            chat_id,
            world_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("checking a chat's world")?;
        found.with_context(|| format!("chat {chat_id} is not in world {world_id}"))
    }
}

fn entry_of(id: i64, chat_id: i64, position: i64, kind: &str) -> Result<HistoryEntry> {
    Ok(HistoryEntry {
        id,
        chat_id,
        position,
        kind: EntryKind::parse(kind)?,
    })
}

#[cfg(test)]
impl Store {
    /// A chat's own entries, read the way the browser does: a window, then each later page until the
    /// chat ends.
    pub(crate) async fn chat_entries(
        &self,
        viewer_id: i64,
        world_id: i64,
        chat_id: i64,
        page_size: i64,
    ) -> Result<Vec<RawHistoryEntry>> {
        let mut page = self
            .linear_window(viewer_id, world_id, chat_id, None, page_size)
            .await?;
        let mut entries = Vec::new();
        loop {
            entries.append(&mut page.rows);
            let Some(cursor) = page.later else {
                return Ok(entries);
            };
            page = self
                .linear_continue(viewer_id, world_id, cursor, page_size)
                .await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        inspection::MessageContent,
        llm::{Message, Role},
        scenario::Scenario,
        store::{TestWorld, add_test_chat},
    };

    /// A world with developer mode on, and a chat of a plain agent holding `texts`.
    async fn world_with_chat(name: &str, texts: &[&str]) -> (TestWorld, i64, i64) {
        let world = TestWorld::hut(name, "warden@example.test", "Warden").await;
        let world_id = world.installed.world_id;
        world
            .store
            .set_developer_mode(world.owner.id, world_id, true)
            .await
            .unwrap();
        let agent_id = world.store.create_agent(world_id).await.unwrap();
        for text in texts {
            world
                .store
                .append_message(agent_id, &Message::text(Role::User, *text))
                .await
                .unwrap();
        }
        let chat_id = world.store.agent_chat(agent_id).await.unwrap().chat_id();
        (world, agent_id, chat_id)
    }

    fn shown(entries: &[RawHistoryEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| match entry {
                RawHistoryEntry::Message {
                    content: MessageContent::Text(text),
                    ..
                } => text.clone(),
                _ => "other".to_string(),
            })
            .collect()
    }

    fn message_ids(entries: &[RawHistoryEntry]) -> Vec<i64> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                RawHistoryEntry::Message { id, .. } => Some(*id),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_chat_pages_straight_through_and_opens_at_an_entry() {
        let (world, _, chat_id) =
            world_with_chat("linear-pages", &["n0", "n1", "n2", "n3", "n4"]).await;
        let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
        let expected = ["n0", "n1", "n2", "n3", "n4"];
        for size in [1, 2, 50] {
            let all = store
                .chat_entries(viewer, world_id, chat_id, size)
                .await
                .unwrap();
            assert_eq!(shown(&all), expected, "page size {size}");
        }
        let ids = message_ids(
            &store
                .chat_entries(viewer, world_id, chat_id, 50)
                .await
                .unwrap(),
        );

        let at_start = store
            .linear_window(viewer, world_id, chat_id, Some(ids[0]), 2)
            .await
            .unwrap();
        assert!(
            at_start.earlier.is_none(),
            "nothing lies before the first entry"
        );

        // Opened in the middle, both ends continue, and each end holds only its own side.
        let middle = store
            .linear_window(viewer, world_id, chat_id, Some(ids[2]), 2)
            .await
            .unwrap();
        assert_eq!(shown(&middle.rows), ["n2", "n3"]);
        let named = |agents: &[crate::inspection::AgentInfo]| -> Vec<i64> {
            agents.iter().map(|agent| agent.chat_id).collect()
        };
        assert_eq!(
            named(&middle.agents),
            [chat_id],
            "a window names its chat's agent"
        );
        let after = store
            .linear_continue(viewer, world_id, middle.later.unwrap(), 2)
            .await
            .unwrap();
        assert_eq!(shown(&after.rows), ["n4"]);
        assert_eq!(
            named(&after.agents),
            [chat_id],
            "so does each page after it"
        );
        assert!(after.later.is_none() && after.earlier.is_none());
        let before = store
            .linear_continue(viewer, world_id, middle.earlier.unwrap(), 1)
            .await
            .unwrap();
        assert_eq!(
            shown(&before.rows),
            ["n1"],
            "an earlier page is oldest first and bounded by its limit"
        );
        let before_that = store
            .linear_continue(viewer, world_id, before.earlier.unwrap(), 5)
            .await
            .unwrap();
        assert_eq!(shown(&before_that.rows), ["n0"]);
        assert!(before_that.earlier.is_none(), "the start of the chat");
    }

    #[tokio::test]
    async fn entries_made_after_a_window_opened_are_read_by_paging_on() {
        let (world, agent_id, chat_id) = world_with_chat("linear-live", &["a", "b", "c"]).await;
        let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
        let opened = store
            .linear_window(viewer, world_id, chat_id, None, 2)
            .await
            .unwrap();
        store
            .append_message(agent_id, &Message::text(Role::User, "d"))
            .await
            .unwrap();
        let rest = store
            .linear_continue(viewer, world_id, opened.later.unwrap(), 5)
            .await
            .unwrap();
        assert_eq!(shown(&rest.rows), ["c", "d"]);
    }

    #[tokio::test]
    async fn a_gm_chat_opens_as_a_path_and_any_other_agents_chat_as_one_chat() {
        let (world, _, chat_id) = world_with_chat("linear-dispatch", &["p0"]).await;
        let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
        let gm_chat = add_test_chat(store, world_id, "gm", &[]).await;
        assert!(matches!(
            store.open_history(viewer, world_id, chat_id, None, 5).await.unwrap(),
            HistoryWindow::Linear(page) if shown(&page.rows) == ["p0"]
        ));
        assert!(matches!(
            store
                .open_history(viewer, world_id, gm_chat, None, 5)
                .await
                .unwrap(),
            HistoryWindow::Path(_)
        ));
    }

    #[tokio::test]
    async fn every_request_rechecks_who_may_read_and_which_chat_and_entry_it_names() {
        let (world, _, chat_id) = world_with_chat("linear-access", &["a", "b"]).await;
        let (store, owner, world_id) = (&world.store, world.owner.id, world.installed.world_id);
        let other_owner = store
            .find_or_create_user("other@example.test", "Other")
            .await
            .unwrap();
        let other = store
            .install_scenario(&other_owner, &Scenario::hut())
            .await
            .unwrap();
        let other_agent = store.create_agent(other.world_id).await.unwrap();
        let other_chat = store.agent_chat(other_agent).await.unwrap().chat_id();
        let ids = message_ids(
            &store
                .chat_entries(owner, world_id, chat_id, 50)
                .await
                .unwrap(),
        );
        let cursor = store
            .linear_window(owner, world_id, chat_id, None, 1)
            .await
            .unwrap()
            .later
            .unwrap();

        assert!(
            store
                .linear_window(owner, world_id, other_chat, None, 5)
                .await
                .is_err(),
            "a chat of another world"
        );
        let foreign = LinearCursor {
            chat_id: other_chat,
            ..cursor
        };
        assert!(
            store
                .linear_continue(owner, world_id, foreign, 5)
                .await
                .is_err(),
            "a cursor naming a chat of another world"
        );
        let err = store
            .linear_window(owner, world_id, chat_id, Some(ids[1] + 1000), 5)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("is not in chat"), "{err}");

        let stranger = store
            .find_or_create_user("stranger@example.test", "Stranger")
            .await
            .unwrap();
        assert!(
            store
                .linear_window(stranger.id, world_id, chat_id, None, 5)
                .await
                .is_err()
        );
        assert!(
            store
                .linear_continue(stranger.id, world_id, cursor, 5)
                .await
                .is_err()
        );
        store
            .set_developer_mode(owner, world_id, false)
            .await
            .unwrap();
        assert!(
            store
                .linear_window(owner, world_id, chat_id, None, 5)
                .await
                .is_err(),
            "developer mode off"
        );
        assert!(
            store
                .open_history(owner, world_id, chat_id, None, 5)
                .await
                .is_err(),
            "developer mode off"
        );
    }
}
