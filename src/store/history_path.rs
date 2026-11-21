//! The continuous history Developer Mode scrolls: one chat's entries, then, past either end, the chat
//! the path follows next, with a crossing row between them and links to the chats it did not follow
//! (design.md's "Developer navigation").
//!
//! A path is not the union of every ancestor. Where a chat continues several older chats (a merge) or
//! several chats continue it (a split), the path takes the one with the most player characters, then
//! the most characters, then the lowest chat ID, so the same graph always gives the same path. Each
//! continuation carries what it decided (the chat it leaves into) and the newest chat and entry when
//! the window opened, so requests made later change neither.

use std::{cmp::Reverse, collections::HashMap};

use anyhow::{Context, Result, ensure};

use super::{
    Store,
    history::{EntryKind, HistoryEntry},
};
use crate::inspection::{
    ChatLink, ChatRelation, Crossing, HistoryCursor, HistoryPage, HistoryRow, Participants,
    PathBounds, PathWay,
};

/// A chat next to the one a path is in, and where the two meet: the last position of the older chat that
/// the newer one continues.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Neighbour {
    chat_id: i64,
    through_position: i64,
    participants: Participants,
}

/// The neighbour a path follows: the most player characters, then the most characters, then the lowest
/// chat ID.
fn choose(neighbours: &[Neighbour]) -> Option<Neighbour> {
    neighbours.iter().copied().min_by_key(|neighbour| {
        (
            Reverse(neighbour.participants.players),
            Reverse(neighbour.participants.total),
            neighbour.chat_id,
        )
    })
}

/// Where a path reading towards newer entries is: the next position in a chat, and the chat it leaves
/// into after position `through`.
#[derive(Clone, Copy)]
struct Later {
    chat_id: i64,
    position: i64,
    exit: Option<Exit>,
}

#[derive(Clone, Copy)]
struct Exit {
    chat_id: i64,
    through: i64,
}

impl Later {
    fn cursor(self, bounds: PathBounds) -> HistoryCursor {
        HistoryCursor {
            chat_id: self.chat_id,
            position: self.position,
            bounds,
            way: PathWay::Later {
                exit_chat_id: self.exit.map(|exit| exit.chat_id),
            },
        }
    }
}

impl Store {
    /// Open a window on a chat: its entries from `entry_id` (or its first), the page after them, and
    /// where each end continues. Anything the viewer may not inspect, or a chat of another world, fails.
    pub async fn history_window(
        &self,
        viewer_id: i64,
        world_id: i64,
        chat_id: i64,
        entry_id: Option<i64>,
        limit: i64,
    ) -> Result<HistoryPage> {
        self.inspecting(viewer_id, world_id).await?;
        self.require_chat_in_world(chat_id, world_id).await?;
        ensure!(limit > 0, "a history page holds at least one row");
        let bounds = self.path_bounds().await?;
        let position = match entry_id {
            Some(entry_id) => self.position_of_entry(chat_id, entry_id, bounds).await?,
            None => 0,
        };
        let start = self.enter_later(chat_id, position, bounds).await?;
        let (rows, later) = self.read_later(start, bounds, limit).await?;
        let has_earlier = position > 0 || !self.sources(chat_id).await?.is_empty();
        Ok(HistoryPage {
            rows,
            earlier: has_earlier.then_some(HistoryCursor {
                chat_id,
                position: position - 1,
                bounds,
                way: PathWay::Earlier,
            }),
            later,
        })
    }

    /// The page one end of a window asked for. The cursor came from the browser, so the viewer's access
    /// and the chat's world are checked again, and the chat it leaves into must really continue it.
    pub async fn history_continue(
        &self,
        viewer_id: i64,
        world_id: i64,
        cursor: HistoryCursor,
        limit: i64,
    ) -> Result<HistoryPage> {
        self.inspecting(viewer_id, world_id).await?;
        self.require_chat_in_world(cursor.chat_id, world_id).await?;
        ensure!(limit > 0, "a history page holds at least one row");
        let bounds = cursor.bounds;
        match cursor.way {
            PathWay::Later { exit_chat_id } => {
                let exit = match exit_chat_id {
                    Some(exit_chat_id) => {
                        Some(self.exit_edge(cursor.chat_id, exit_chat_id, bounds).await?)
                    }
                    None => None,
                };
                let at = Later {
                    chat_id: cursor.chat_id,
                    position: cursor.position,
                    exit,
                };
                let (rows, later) = self.read_later(at, bounds, limit).await?;
                Ok(HistoryPage {
                    rows,
                    earlier: None,
                    later,
                })
            }
            PathWay::Earlier => {
                let (rows, earlier) = self
                    .read_earlier(cursor.chat_id, cursor.position, bounds, limit)
                    .await?;
                Ok(HistoryPage {
                    rows,
                    earlier,
                    later: None,
                })
            }
        }
    }

    /// Entries from `at` onwards, then across the chosen exit into the next chat, until `limit` rows.
    /// Every crossing counts as a row, so a chain of empty chats still stops with a continuation.
    async fn read_later(
        &self,
        mut at: Later,
        bounds: PathBounds,
        limit: i64,
    ) -> Result<(Vec<HistoryRow>, Option<HistoryCursor>)> {
        let mut rows = Vec::new();
        let mut budget = limit;
        loop {
            let through = at.exit.map(|exit| exit.through);
            let mut entries = self
                .entries_after(at.chat_id, at.position, through, bounds, budget + 1)
                .await?;
            let budget_len = usize::try_from(budget).context("a row budget is positive")?;
            if entries.len() > budget_len {
                let next = entries[budget_len].position;
                entries.truncate(budget_len);
                rows.extend(self.entry_rows(entries).await?);
                at.position = next;
                return Ok((rows, Some(at.cursor(bounds))));
            }
            budget -= i64::try_from(entries.len()).context("entry count fits in i64")?;
            rows.extend(self.entry_rows(entries).await?);
            let Some(exit) = at.exit else {
                return Ok((rows, None));
            };
            rows.push(HistoryRow::Crossing(
                self.crossing(at.chat_id, exit.chat_id, bounds).await?,
            ));
            budget -= 1;
            at = self.enter_later(exit.chat_id, 0, bounds).await?;
            if budget <= 0 {
                return Ok((rows, Some(at.cursor(bounds))));
            }
        }
    }

    /// Entries from `position` downwards, then across into the chosen older chat, until `limit` rows;
    /// returned oldest first.
    async fn read_earlier(
        &self,
        mut chat_id: i64,
        mut position: i64,
        bounds: PathBounds,
        limit: i64,
    ) -> Result<(Vec<HistoryRow>, Option<HistoryCursor>)> {
        let mut newest_first = Vec::new();
        let mut budget = limit;
        let earlier = loop {
            let mut entries = self
                .entries_up_to(chat_id, position, bounds, budget + 1)
                .await?;
            let budget_len = usize::try_from(budget).context("a row budget is positive")?;
            let more = entries.get(budget_len).map(|entry| entry.position);
            entries.truncate(budget_len);
            budget -= i64::try_from(entries.len()).context("entry count fits in i64")?;
            newest_first.extend(self.entry_rows(entries).await?);
            if let Some(next) = more {
                break Some(earlier_cursor(chat_id, next, bounds));
            }
            let Some(source) = choose(&self.sources(chat_id).await?) else {
                break None;
            };
            newest_first.push(HistoryRow::Crossing(
                self.crossing(source.chat_id, chat_id, bounds).await?,
            ));
            budget -= 1;
            chat_id = source.chat_id;
            position = source.through_position;
            if budget <= 0 {
                break Some(earlier_cursor(chat_id, position, bounds));
            }
        };
        newest_first.reverse();
        Ok((newest_first, earlier))
    }

    /// A path entering `chat_id` at `position` towards newer entries, with the chat it leaves into: the
    /// best of the chats that continue this one at or after `position`.
    async fn enter_later(&self, chat_id: i64, position: i64, bounds: PathBounds) -> Result<Later> {
        // A chat continued before it had any entry is continued through position -1.
        let first_reachable = if position == 0 { -1 } else { position };
        let ahead: Vec<Neighbour> = self
            .successors(chat_id, bounds)
            .await?
            .into_iter()
            .filter(|neighbour| neighbour.through_position >= first_reachable)
            .collect();
        Ok(Later {
            chat_id,
            position,
            exit: choose(&ahead).map(|neighbour| Exit {
                chat_id: neighbour.chat_id,
                through: neighbour.through_position,
            }),
        })
    }

    /// The crossing between two chats the path passes through, with the other chats beside them: older
    /// chats the later one also continues, and other chats continuing the earlier one.
    async fn crossing(
        &self,
        earlier_chat_id: i64,
        later_chat_id: i64,
        bounds: PathBounds,
    ) -> Result<Crossing> {
        let mut others: Vec<(i64, ChatRelation)> = Vec::new();
        for neighbour in self.sources(later_chat_id).await? {
            if neighbour.chat_id != earlier_chat_id {
                others.push((neighbour.chat_id, ChatRelation::Source));
            }
        }
        for neighbour in self.successors(earlier_chat_id, bounds).await? {
            if neighbour.chat_id != later_chat_id {
                others.push((neighbour.chat_id, ChatRelation::Successor));
            }
        }
        let ids: Vec<i64> = others.iter().map(|(chat_id, _)| *chat_id).collect();
        let participants = self.participants_by_chat(&ids).await?;
        let groups = self.interaction_group_of_chats(&ids).await?;
        Ok(Crossing {
            earlier_chat_id,
            later_chat_id,
            alternatives: others
                .into_iter()
                .map(|(chat_id, relation)| ChatLink {
                    chat_id,
                    relation,
                    interaction_group_id: groups.get(&chat_id).copied().flatten(),
                    participants: participants.get(&chat_id).copied().unwrap_or_default(),
                })
                .collect(),
        })
    }

    /// The older chats `chat_id` continues, in order, each with who was in it.
    async fn sources(&self, chat_id: i64) -> Result<Vec<Neighbour>> {
        let rows = sqlx::query!(
            "SELECT source_chat_id, through_position FROM chat_source \
             WHERE chat_id = ? ORDER BY ordinal",
            chat_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading the sources of chat {chat_id}"))?;
        self.with_participants(
            rows.into_iter()
                .map(|row| (row.source_chat_id, row.through_position))
                .collect(),
        )
        .await
    }

    /// The chats that continue `chat_id`, no newer than the window's bounds, each with who was in it.
    async fn successors(&self, chat_id: i64, bounds: PathBounds) -> Result<Vec<Neighbour>> {
        let rows = sqlx::query!(
            "SELECT chat_id, through_position FROM chat_source \
             WHERE source_chat_id = ? AND chat_id <= ? ORDER BY chat_id",
            chat_id,
            bounds.upper_chat_id,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading the chats that continue chat {chat_id}"))?;
        self.with_participants(
            rows.into_iter()
                .map(|row| (row.chat_id, row.through_position))
                .collect(),
        )
        .await
    }

    async fn with_participants(&self, edges: Vec<(i64, i64)>) -> Result<Vec<Neighbour>> {
        let ids: Vec<i64> = edges.iter().map(|(chat_id, _)| *chat_id).collect();
        let participants = self.participants_by_chat(&ids).await?;
        Ok(edges
            .into_iter()
            .map(|(chat_id, through_position)| Neighbour {
                chat_id,
                through_position,
                participants: participants.get(&chat_id).copied().unwrap_or_default(),
            })
            .collect())
    }

    async fn interaction_group_of_chats(
        &self,
        chat_ids: &[i64],
    ) -> Result<HashMap<i64, Option<i64>>> {
        let ids = serde_json::to_string(chat_ids).context("encoding chat ids")?;
        Ok(sqlx::query!(
            "SELECT chat.id, chat.interaction_group_id FROM chat \
             JOIN json_each(?) AS wanted ON wanted.value = chat.id",
            ids,
        )
        .fetch_all(&self.pool)
        .await
        .context("loading the interaction groups of chats")?
        .into_iter()
        .map(|row| (row.id, row.interaction_group_id))
        .collect())
    }

    /// The edge a browser-supplied cursor says the path leaves along; it must be a real one.
    async fn exit_edge(&self, chat_id: i64, exit_chat_id: i64, bounds: PathBounds) -> Result<Exit> {
        let through = sqlx::query_scalar!(
            "SELECT through_position FROM chat_source \
             WHERE source_chat_id = ? AND chat_id = ? AND chat_id <= ?",
            chat_id,
            exit_chat_id,
            bounds.upper_chat_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("checking the chat a history cursor leaves into")?
        .with_context(|| format!("chat {exit_chat_id} does not continue chat {chat_id}"))?;
        Ok(Exit {
            chat_id: exit_chat_id,
            through,
        })
    }

    /// The entries of `chat_id` from `position` to `through` (or the end), at most `limit`, in order.
    async fn entries_after(
        &self,
        chat_id: i64,
        position: i64,
        through: Option<i64>,
        bounds: PathBounds,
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
            bounds.upper_entry_id,
            limit,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading entries of chat {chat_id}"))?
        .into_iter()
        .map(|row| entry_of(row.id, chat_id, row.position, &row.kind))
        .collect()
    }

    /// The entries of `chat_id` at or before `position`, newest first, at most `limit`.
    async fn entries_up_to(
        &self,
        chat_id: i64,
        position: i64,
        bounds: PathBounds,
        limit: i64,
    ) -> Result<Vec<HistoryEntry>> {
        sqlx::query!(
            "SELECT id, position, kind FROM history_entry \
             WHERE chat_id = ? AND position <= ? AND id <= ? \
             ORDER BY position DESC LIMIT ?",
            chat_id,
            position,
            bounds.upper_entry_id,
            limit,
        )
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("loading earlier entries of chat {chat_id}"))?
        .into_iter()
        .map(|row| entry_of(row.id, chat_id, row.position, &row.kind))
        .collect()
    }

    async fn entry_rows(&self, entries: Vec<HistoryEntry>) -> Result<Vec<HistoryRow>> {
        let mut rows = Vec::with_capacity(entries.len());
        for entry in entries {
            let chat_id = entry.chat_id;
            rows.push(HistoryRow::Entry {
                chat_id,
                entry: self.resolve_raw_history_entry(entry).await?,
            });
        }
        Ok(rows)
    }

    /// The newest chat and entry now, read together so they describe one moment.
    async fn path_bounds(&self) -> Result<PathBounds> {
        let row = sqlx::query!(
            "SELECT (SELECT COALESCE(MAX(id), 0) FROM chat) AS \"upper_chat_id!: i64\", \
                    (SELECT COALESCE(MAX(id), 0) FROM history_entry) AS \"upper_entry_id!: i64\"",
        )
        .fetch_one(&self.pool)
        .await
        .context("reading the newest chat and history entry")?;
        Ok(PathBounds {
            upper_chat_id: row.upper_chat_id,
            upper_entry_id: row.upper_entry_id,
        })
    }

    async fn position_of_entry(
        &self,
        chat_id: i64,
        entry_id: i64,
        bounds: PathBounds,
    ) -> Result<i64> {
        sqlx::query_scalar!(
            "SELECT position FROM history_entry WHERE id = ? AND chat_id = ? AND id <= ?",
            entry_id,
            chat_id,
            bounds.upper_entry_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("finding a history entry")?
        .with_context(|| format!("history entry {entry_id} is not in chat {chat_id}"))
    }

    async fn require_chat_in_world(&self, chat_id: i64, world_id: i64) -> Result<()> {
        let found = sqlx::query_scalar!(
            "SELECT 1 FROM chat JOIN agent ON agent.id = chat.agent_id \
             WHERE chat.id = ? AND agent.world_id = ?",
            chat_id,
            world_id,
        )
        .fetch_optional(&self.pool)
        .await
        .context("checking a chat's world")?;
        ensure!(found.is_some(), "chat {chat_id} is not in world {world_id}");
        Ok(())
    }
}

#[cfg(test)]
impl Store {
    /// A chat's own entries, read the way the browser does: a window, then each later page until the
    /// chat ends, which is where the path reaches a crossing or its end.
    pub(crate) async fn chat_entries(
        &self,
        viewer_id: i64,
        world_id: i64,
        chat_id: i64,
        page_size: i64,
    ) -> Result<Vec<crate::inspection::RawHistoryEntry>> {
        let mut page = self
            .history_window(viewer_id, world_id, chat_id, None, page_size)
            .await?;
        let mut entries = Vec::new();
        loop {
            for row in page.rows {
                match row {
                    HistoryRow::Entry { entry, .. } => entries.push(entry),
                    HistoryRow::Crossing(_) => return Ok(entries),
                }
            }
            let Some(cursor) = page.later else {
                return Ok(entries);
            };
            page = self
                .history_continue(viewer_id, world_id, cursor, page_size)
                .await?;
        }
    }
}

fn earlier_cursor(chat_id: i64, position: i64, bounds: PathBounds) -> HistoryCursor {
    HistoryCursor {
        chat_id,
        position,
        bounds,
        way: PathWay::Earlier,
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
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::{
        inspection::{MessageContent, RawHistoryEntry},
        llm::{Message, Role},
        scenario::Scenario,
        store::{TestWorld, add_test_chat},
    };

    fn neighbour(chat_id: i64, players: i64, total: i64) -> Neighbour {
        Neighbour {
            chat_id,
            through_position: 0,
            participants: Participants { players, total },
        }
    }

    #[test]
    fn the_path_follows_the_most_players_then_the_most_characters_then_the_lowest_chat() {
        let chosen = |neighbours: &[Neighbour]| choose(neighbours).map(|n| n.chat_id);
        assert_eq!(chosen(&[]), None);
        assert_eq!(
            chosen(&[neighbour(3, 1, 2), neighbour(4, 2, 2), neighbour(5, 0, 9)]),
            Some(4),
            "players first, however many characters another chat has"
        );
        assert_eq!(
            chosen(&[neighbour(3, 1, 2), neighbour(4, 1, 3)]),
            Some(4),
            "then the most characters"
        );
        assert_eq!(
            chosen(&[neighbour(9, 1, 2), neighbour(4, 1, 2), neighbour(7, 1, 2)]),
            Some(4),
            "then the lowest chat ID, whatever order they are listed in"
        );
    }

    /// A world with developer mode on, and the three characters of the hut.
    struct Fixture {
        world: TestWorld,
        player: i64,
        mara: i64,
        toma: i64,
    }

    impl Fixture {
        async fn new(name: &str) -> Self {
            let world = TestWorld::hut(name, "warden@example.test", "Warden").await;
            world
                .store
                .set_developer_mode(world.owner.id, world.installed.world_id, true)
                .await
                .unwrap();
            let pool = world.store.pool();
            let character = |name: &'static str| {
                let pool = pool.clone();
                async move {
                    sqlx::query_scalar::<_, i64>("SELECT id FROM character WHERE name = ?")
                        .bind(name)
                        .fetch_one(&pool)
                        .await
                        .unwrap()
                }
            };
            let (mara, toma) = (character("Mara").await, character("Toma").await);
            let player = world.installed.member.character_id;
            Self {
                world,
                player,
                mara,
                toma,
            }
        }

        fn store(&self) -> &Store {
            &self.world.store
        }

        fn world_id(&self) -> i64 {
            self.world.installed.world_id
        }

        /// A chat continuing `sources`, holding `texts` as its own messages, with `who` recorded in it.
        async fn chat(
            &self,
            name: &str,
            sources: &[(i64, i64)],
            texts: &[&str],
            who: &[i64],
        ) -> i64 {
            let chat_id = add_test_chat(self.store(), self.world_id(), name, sources).await;
            self.append(chat_id, texts).await;
            for character_id in who {
                sqlx::query("INSERT INTO chat_participant (chat_id, character_id) VALUES (?, ?)")
                    .bind(chat_id)
                    .bind(character_id)
                    .execute(&self.store().pool())
                    .await
                    .unwrap();
            }
            chat_id
        }

        async fn append(&self, chat_id: i64, texts: &[&str]) {
            let agent_id = self.store().chat(chat_id).await.unwrap().agent_id();
            for text in texts {
                self.store()
                    .append_message(agent_id, &Message::text(Role::User, *text))
                    .await
                    .unwrap();
            }
        }

        /// The last position of `chat_id` now, which a chat continuing it is cut at (-1 when empty).
        async fn end_of(&self, chat_id: i64) -> i64 {
            sqlx::query_scalar("SELECT next_position - 1 FROM chat WHERE id = ?")
                .bind(chat_id)
                .fetch_one(&self.store().pool())
                .await
                .unwrap()
        }

        async fn open(&self, chat_id: i64, entry: Option<i64>, limit: i64) -> Result<HistoryPage> {
            self.store()
                .history_window(self.world.owner.id, self.world_id(), chat_id, entry, limit)
                .await
        }

        async fn more(&self, cursor: HistoryCursor, limit: i64) -> Result<HistoryPage> {
            self.store()
                .history_continue(self.world.owner.id, self.world_id(), cursor, limit)
                .await
        }

        /// The whole path through `chat_id`, opened at its start and paged `limit` rows at a time in
        /// both directions, oldest first. A page holds at most `limit` rows and the crossing after them.
        async fn whole(&self, chat_id: i64, limit: i64) -> Vec<HistoryRow> {
            let most = usize::try_from(limit).unwrap() + 1;
            let first = self.open(chat_id, None, limit).await.unwrap();
            assert!(first.rows.len() <= most);
            let mut later = first.rows;
            let mut next = first.later;
            while let Some(cursor) = next {
                let page = self.more(cursor, limit).await.unwrap();
                assert!(page.rows.len() <= most, "a page is bounded by its limit");
                later.extend(page.rows);
                next = page.later;
            }
            let mut earlier = Vec::new();
            let mut next = first.earlier;
            while let Some(cursor) = next {
                let page = self.more(cursor, limit).await.unwrap();
                assert!(page.rows.len() <= most, "a page is bounded by its limit");
                earlier.splice(0..0, page.rows);
                next = page.earlier;
            }
            earlier.extend(later);
            earlier
        }
    }

    /// What each row shows, for comparing paths: a message's chat and text, or a crossing's two chats
    /// and the links beside them.
    fn shown(rows: &[HistoryRow]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                HistoryRow::Entry {
                    chat_id,
                    entry:
                        RawHistoryEntry::Message {
                            content: MessageContent::Text(text),
                            ..
                        },
                } => format!("{chat_id}:{text}"),
                HistoryRow::Entry { chat_id, .. } => format!("{chat_id}:other"),
                HistoryRow::Crossing(crossing) => {
                    let links: Vec<String> = crossing
                        .alternatives
                        .iter()
                        .map(|link| format!("{:?} {}", link.relation, link.chat_id))
                        .collect();
                    format!(
                        "cross {}->{} [{}]",
                        crossing.earlier_chat_id,
                        crossing.later_chat_id,
                        links.join(", ")
                    )
                }
            })
            .collect()
    }

    fn message_ids(rows: &[HistoryRow]) -> Vec<i64> {
        rows.iter()
            .filter_map(|row| match row {
                HistoryRow::Entry {
                    entry: RawHistoryEntry::Message { id, .. },
                    ..
                } => Some(*id),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_split_is_followed_into_the_chat_with_the_most_players_and_links_the_other() {
        let f = Fixture::new("path-split").await;
        let source = f.chat("source", &[], &["s0", "s1", "s2"], &[]).await;
        let cut = f.end_of(source).await;
        // Two chats continue it: one with a player, and one with more characters but no player.
        let with_player = f
            .chat("p", &[(source, cut)], &["p0", "p1"], &[f.player])
            .await;
        let crowd = f
            .chat("c", &[(source, cut)], &["c0"], &[f.mara, f.toma])
            .await;

        let page = f.open(source, None, 50).await.unwrap();
        assert_eq!(
            shown(&page.rows),
            [
                format!("{source}:s0"),
                format!("{source}:s1"),
                format!("{source}:s2"),
                format!("cross {source}->{with_player} [Successor {crowd}]"),
                format!("{with_player}:p0"),
                format!("{with_player}:p1"),
            ]
        );
        assert!(page.later.is_none() && page.earlier.is_none());
        let HistoryRow::Crossing(crossing) = &page.rows[3] else {
            panic!("the fourth row is the crossing");
        };
        assert_eq!(
            crossing.alternatives[0].participants,
            Participants {
                players: 0,
                total: 2
            }
        );
        assert!(crossing.alternatives[0].interaction_group_id.is_some());

        // The other branch is reached by opening it; it runs back into the same source.
        assert_eq!(
            shown(&f.whole(crowd, 50).await),
            [
                format!("{source}:s0"),
                format!("{source}:s1"),
                format!("{source}:s2"),
                format!("cross {source}->{crowd} [Successor {with_player}]"),
                format!("{crowd}:c0"),
            ]
        );
    }

    #[tokio::test]
    async fn a_merge_is_followed_back_into_the_source_with_the_most_players_and_links_the_other() {
        let f = Fixture::new("path-merge").await;
        let quiet = f.chat("quiet", &[], &["q0", "q1"], &[f.mara]).await;
        let lively = f.chat("lively", &[], &["l0"], &[f.player]).await;
        let merged = f
            .chat(
                "merged",
                &[
                    (quiet, f.end_of(quiet).await),
                    (lively, f.end_of(lively).await),
                ],
                &["m0"],
                &[f.player, f.mara],
            )
            .await;

        assert_eq!(
            shown(&f.whole(merged, 50).await),
            [
                format!("{lively}:l0"),
                format!("cross {lively}->{merged} [Source {quiet}]"),
                format!("{merged}:m0"),
            ]
        );
        // From the other source, the same chat is the way on.
        assert_eq!(
            shown(&f.whole(quiet, 50).await),
            [
                format!("{quiet}:q0"),
                format!("{quiet}:q1"),
                format!("cross {quiet}->{merged} [Source {lively}]"),
                format!("{merged}:m0"),
            ]
        );
    }

    #[tokio::test]
    async fn any_page_size_gives_the_same_rows_with_no_entry_twice() {
        let f = Fixture::new("path-sizes").await;
        // A diamond: a source, two chats continuing it, one chat merging them.
        let root = f.chat("root", &[], &["r0", "r1"], &[]).await;
        let cut = f.end_of(root).await;
        let left = f
            .chat("left", &[(root, cut)], &["a0", "a1"], &[f.player])
            .await;
        let right = f.chat("right", &[(root, cut)], &["b0"], &[f.mara]).await;
        let join = f
            .chat(
                "join",
                &[(left, f.end_of(left).await), (right, f.end_of(right).await)],
                &["j0", "j1", "j2"],
                &[f.player, f.mara],
            )
            .await;

        let expected = shown(&f.whole(join, 200).await);
        assert_eq!(
            expected,
            [
                format!("{root}:r0"),
                format!("{root}:r1"),
                format!("cross {root}->{left} [Successor {right}]"),
                format!("{left}:a0"),
                format!("{left}:a1"),
                format!("cross {left}->{join} [Source {right}]"),
                format!("{join}:j0"),
                format!("{join}:j1"),
                format!("{join}:j2"),
            ]
        );
        for limit in [1, 2, 3, 4] {
            let rows = f.whole(join, limit).await;
            assert_eq!(shown(&rows), expected, "page size {limit}");
            let ids = message_ids(&rows);
            assert_eq!(ids.len(), ids.iter().collect::<HashSet<_>>().len());
        }
        // Reading from the start of the root takes the same path forwards.
        assert_eq!(shown(&f.whole(root, 2).await), expected);
    }

    /// A player's or NPC's history is one chat with no sources: a plain scroll with no crossing.
    #[tokio::test]
    async fn a_chat_with_no_sources_is_only_its_own_entries_at_any_page_size() {
        let f = Fixture::new("path-lone").await;
        let texts = ["n0", "n1", "n2", "n3", "n4"];
        let lone = f.chat("npc", &[], &texts, &[]).await;
        let expected: Vec<String> = texts.iter().map(|text| format!("{lone}:{text}")).collect();
        for limit in [1, 2, 50] {
            assert_eq!(
                shown(&f.whole(lone, limit).await),
                expected,
                "page size {limit}"
            );
        }
        // Opened at its first entry, nothing lies before it; opened at a later one, only its own entries do.
        let ids = message_ids(&f.whole(lone, 50).await);
        let at_start = f.open(lone, Some(ids[0]), 2).await.unwrap();
        assert!(at_start.earlier.is_none());
        let in_middle = f.open(lone, Some(ids[3]), 2).await.unwrap();
        let before = f.more(in_middle.earlier.unwrap(), 50).await.unwrap();
        assert_eq!(
            shown(&before.rows),
            expected[..3],
            "only its own earlier entries"
        );
        assert!(before.earlier.is_none());
    }

    #[tokio::test]
    async fn a_chain_of_empty_chats_still_makes_progress_a_page_at_a_time() {
        let f = Fixture::new("path-empty").await;
        let start = f.chat("start", &[], &["a", "b"], &[]).await;
        let first_empty = f
            .chat("e1", &[(start, f.end_of(start).await)], &[], &[])
            .await;
        let second_empty = f
            .chat(
                "e2",
                &[(first_empty, f.end_of(first_empty).await)],
                &[],
                &[],
            )
            .await;
        assert_eq!(
            f.end_of(first_empty).await,
            -1,
            "the chats really are empty"
        );
        let end = f
            .chat(
                "end",
                &[(second_empty, f.end_of(second_empty).await)],
                &["z"],
                &[],
            )
            .await;

        let expected = [
            format!("{start}:a"),
            format!("{start}:b"),
            format!("cross {start}->{first_empty} []"),
            format!("cross {first_empty}->{second_empty} []"),
            format!("cross {second_empty}->{end} []"),
            format!("{end}:z"),
        ];
        for limit in [1, 2, 50] {
            assert_eq!(
                shown(&f.whole(start, limit).await),
                expected,
                "from the start, {limit}"
            );
            assert_eq!(
                shown(&f.whole(end, limit).await),
                expected,
                "from the end, {limit}"
            );
        }
    }

    #[tokio::test]
    async fn a_window_opened_at_an_entry_reaches_everything_before_it_by_scrolling_back() {
        let f = Fixture::new("path-deep-link").await;
        let source = f.chat("source", &[], &["s0", "s1", "s2"], &[]).await;
        let next = f
            .chat(
                "next",
                &[(source, f.end_of(source).await)],
                &["n0", "n1"],
                &[f.player],
            )
            .await;
        let whole = f.whole(source, 50).await;
        let ids = message_ids(&whole);
        let middle = ids[1];

        let page = f.open(source, Some(middle), 50).await.unwrap();
        assert_eq!(
            shown(&page.rows),
            [
                format!("{source}:s1"),
                format!("{source}:s2"),
                format!("cross {source}->{next} []"),
                format!("{next}:n0"),
                format!("{next}:n1"),
            ]
        );
        let earlier = f.more(page.earlier.unwrap(), 50).await.unwrap();
        assert_eq!(shown(&earlier.rows), [format!("{source}:s0")]);
        assert!(earlier.earlier.is_none(), "the start of the history");

        let err = f.open(next, Some(middle), 50).await.unwrap_err();
        assert!(
            err.to_string().contains("is not in chat"),
            "an entry of another chat is not a deep link into this one: {err}"
        );
    }

    #[tokio::test]
    async fn a_window_keeps_its_path_and_reaches_nothing_made_after_it_opened() {
        let f = Fixture::new("path-bounds").await;
        let source = f.chat("source", &[], &["s0", "s1"], &[]).await;
        let cut = f.end_of(source).await;
        let first = f
            .chat("first", &[(source, cut)], &["f0", "f1"], &[f.mara])
            .await;

        // The page is full after the source's two entries, and ends with the crossing that chose `first`.
        let opened = f.open(source, None, 2).await.unwrap();
        assert_eq!(
            shown(&opened.rows).last().unwrap(),
            &format!("cross {source}->{first} []")
        );
        let cursor = opened.later.expect("more to read");

        // Afterwards: a chat that would now win the choice, and a late entry in the source.
        let rival = f
            .chat("rival", &[(source, cut)], &["r0"], &[f.player])
            .await;
        f.append(source, &["late"]).await;

        let rest = f.more(cursor, 50).await.unwrap();
        assert_eq!(
            shown(&rest.rows),
            [format!("{first}:f0"), format!("{first}:f1")],
            "the path chosen when the window opened, without the rival or the late entry"
        );
        // A window opened now sees the new chat and takes it.
        let fresh = f.open(source, None, 50).await.unwrap();
        assert!(
            shown(&fresh.rows).contains(&format!("cross {source}->{rival} [Successor {first}]"))
        );
    }

    #[tokio::test]
    async fn every_request_rechecks_who_may_read_and_which_world_the_chat_is_in() {
        let f = Fixture::new("path-access").await;
        let source = f.chat("source", &[], &["s0", "s1"], &[]).await;
        let cut = f.end_of(source).await;
        let next = f.chat("next", &[(source, cut)], &["n0"], &[]).await;
        let unrelated = f.chat("unrelated", &[], &["u0"], &[]).await;
        let opened = f.open(source, None, 1).await.unwrap();
        let cursor = opened.later.unwrap();

        // A chat of another world, in the same database.
        let other_owner = f
            .store()
            .find_or_create_user("other@example.test", "Other")
            .await
            .unwrap();
        let other = f
            .store()
            .install_scenario(&other_owner, &Scenario::hut())
            .await
            .unwrap();
        let foreign = add_test_chat(f.store(), other.world_id, "foreign", &[]).await;
        assert!(
            f.open(foreign, None, 5).await.is_err(),
            "a chat of another world"
        );
        let mut foreign_cursor = cursor;
        foreign_cursor.chat_id = foreign;
        assert!(
            f.more(foreign_cursor, 5).await.is_err(),
            "a cursor naming a chat of another world"
        );

        // A cursor that claims to leave along an edge that is not there.
        let mut forged = cursor;
        forged.way = PathWay::Later {
            exit_chat_id: Some(unrelated),
        };
        let err = f.more(forged, 5).await.unwrap_err();
        assert!(err.to_string().contains("does not continue"), "{err}");
        assert!(f.more(cursor, 5).await.is_ok());
        let _ = next;

        let stranger = f
            .store()
            .find_or_create_user("stranger@example.test", "Stranger")
            .await
            .unwrap();
        assert!(
            f.store()
                .history_window(stranger.id, f.world_id(), source, None, 5)
                .await
                .is_err()
        );
        assert!(
            f.store()
                .history_continue(stranger.id, f.world_id(), cursor, 5)
                .await
                .is_err()
        );
        f.store()
            .set_developer_mode(f.world.owner.id, f.world_id(), false)
            .await
            .unwrap();
        assert!(f.open(source, None, 5).await.is_err(), "developer mode off");
        assert!(f.more(cursor, 5).await.is_err(), "developer mode off");
    }
}
