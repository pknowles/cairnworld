//! Reading a window of a world's chat graph (design.md's "Developer navigation"): consecutive rows of the
//! positions `graph_layout` fixed, and every edge that crosses them. The whole read is one transaction on one
//! connection, so the access check, the chats and the edges are one snapshot, and the one-connection pool is never
//! asked for a second connection while the transaction holds the first.

use anyhow::{Context, Result, ensure};
use cairnworld::chat_graph_state::edge_group;
use sqlx::SqliteConnection;

use super::Store;
use crate::inspection::{ChatGraphWindow, ChatGraphWindowRequest, WindowChat, WindowEdge};

/// The edges of a window, as SQL, so a test can ask SQLite for its plan.
#[cfg(test)]
pub(super) const EDGES_ACROSS_WINDOW_SQL: &str = include_str!("graph_edges_across_window.sql");

/// The most rows one graph window holds: the viewport and two pages of overscan each side, with room to spare.
pub const MAX_WINDOW_ROWS: i64 = 1000;

/// The rows of a window: the first, the one after the last, and the world's newest.
struct Rows {
    start: i64,
    end: i64,
    latest: i64,
}

/// Which rows a request covers, at most `limit` of them, given the world's `latest` row and, for a request
/// around a chat, that chat's row. A window around a chat or at the newest end is full unless the world has
/// fewer rows.
fn window_rows(
    request: ChatGraphWindowRequest,
    chat_row: Option<i64>,
    latest: i64,
    limit: i64,
) -> Rows {
    let wanted_start = match (request, chat_row) {
        (ChatGraphWindowRequest::From { row }, _) => row,
        (_, Some(row)) => row - limit / 2,
        _ => latest + 1 - limit,
    };
    let start = wanted_start.clamp(0, latest);
    let end = (start + limit).min(latest + 1);
    let start = match request {
        ChatGraphWindowRequest::From { .. } => start,
        _ => (end - limit).max(0),
    };
    Rows { start, end, latest }
}

impl Store {
    /// One window of the world's chat graph and the edges that cross it. The window is at most `limit`
    /// consecutive rows (1 to [`MAX_WINDOW_ROWS`]): the newest, the ones around a chat, or the ones from a row. Every
    /// edge that crosses the window is returned, found through the spatial index, whether or not either end is in it.
    pub async fn chat_graph_window(
        &self,
        viewer_id: i64,
        world_id: i64,
        request: ChatGraphWindowRequest,
        limit: i64,
    ) -> Result<ChatGraphWindow> {
        ensure!(
            (1..=MAX_WINDOW_ROWS).contains(&limit),
            "a graph window holds 1 to {MAX_WINDOW_ROWS} rows, not {limit}"
        );
        if let ChatGraphWindowRequest::From { row } = request {
            ensure!(row >= 0, "a graph row is not negative, not {row}");
        }
        let mut transaction = self
            .pool
            .begin()
            .await
            .context("starting a chat graph window read")?;
        let access = Self::access_on(&mut transaction, viewer_id, world_id).await?;
        Self::ensure_inspecting(access, viewer_id, world_id)?;
        let width = sqlx::query_scalar!(
            "SELECT COALESCE(MAX(column_no) + 1, 0) AS \"width!: i64\" FROM graph_column WHERE world_id = ?",
            world_id,
        )
        .fetch_one(&mut *transaction)
        .await
        .context("finding the width of the chat graph")?;
        let (rows, missing_chat) =
            Self::rows_of_window(&mut transaction, world_id, request, limit).await?;
        let Some(rows) = rows else {
            return Ok(ChatGraphWindow {
                first_row: 0,
                end_row: 0,
                latest_row: None,
                width,
                missing_chat,
                chats: Vec::new(),
                edges: Vec::new(),
            });
        };
        let chats = Self::chats_of_window(&mut transaction, world_id, &rows).await?;
        let edges = Self::edges_across_window(&mut transaction, world_id, &rows).await?;
        transaction
            .commit()
            .await
            .context("ending a chat graph window read")?;
        Ok(ChatGraphWindow {
            first_row: rows.start,
            end_row: rows.end,
            latest_row: Some(rows.latest),
            width,
            missing_chat,
            chats,
            edges,
        })
    }

    /// The rows `request` covers, or none while the world has no GM chat. A request around a chat that is not in the
    /// graph is answered as one for the newest rows, and says which chat was missing.
    async fn rows_of_window(
        connection: &mut SqliteConnection,
        world_id: i64,
        request: ChatGraphWindowRequest,
        limit: i64,
    ) -> Result<(Option<Rows>, Option<i64>)> {
        let latest = sqlx::query_scalar!(
            "SELECT MAX(row_no) AS \"latest?: i64\" FROM graph_node WHERE world_id = ?",
            world_id,
        )
        .fetch_one(&mut *connection)
        .await
        .context("finding the newest row of the chat graph")?;
        let (request, chat_row, missing) = match request {
            ChatGraphWindowRequest::Around { chat_id } => {
                let row = sqlx::query_scalar!(
                    "SELECT row_no FROM graph_node WHERE chat_id = ? AND world_id = ?",
                    chat_id,
                    world_id,
                )
                .fetch_optional(&mut *connection)
                .await
                .context("finding the row of a chat in the chat graph")?;
                match row {
                    Some(row) => (request, Some(row), None),
                    None => (ChatGraphWindowRequest::Latest, None, Some(chat_id)),
                }
            }
            other => (other, None, None),
        };
        Ok((
            latest.map(|latest| window_rows(request, chat_row, latest, limit)),
            missing,
        ))
    }

    /// The chats of the window's rows, oldest first, with their labels.
    async fn chats_of_window(
        connection: &mut SqliteConnection,
        world_id: i64,
        rows: &Rows,
    ) -> Result<Vec<WindowChat>> {
        let chats = sqlx::query!(
            "SELECT graph_node.chat_id AS \"chat_id!: i64\", graph_node.row_no, graph_node.column_no, \
                    chat.interaction_group_id AS \"interaction_group_id!: i64\", \
                    COALESCE(chat.interaction_group_name, interaction_group.name) AS \"interaction_group_name!: String\", \
                    chat.interaction_group_name IS NOT NULL AS \"closed!: bool\" \
             FROM graph_node JOIN chat ON chat.id = graph_node.chat_id \
             JOIN interaction_group ON interaction_group.id = chat.interaction_group_id \
             WHERE graph_node.world_id = ? AND graph_node.row_no >= ? AND graph_node.row_no < ? \
             ORDER BY graph_node.row_no",
            world_id,
            rows.start,
            rows.end,
        )
        .fetch_all(&mut *connection)
        .await
        .context("reading the chats of a chat graph window")?;
        let ids: Vec<i64> = chats.iter().map(|chat| chat.chat_id).collect();
        let participants = Self::participants_by_chat(connection, &ids).await?;
        Ok(chats
            .into_iter()
            .map(|chat| WindowChat {
                chat_id: chat.chat_id,
                row: chat.row_no,
                column: chat.column_no,
                interaction_group_id: chat.interaction_group_id,
                interaction_group_name: chat.interaction_group_name,
                current: !chat.closed,
                participants: participants.get(&chat.chat_id).copied().unwrap_or_default(),
            })
            .collect())
    }

    /// Every edge that crosses the window's rows, whether or not either end is in them.
    async fn edges_across_window(
        connection: &mut SqliteConnection,
        world_id: i64,
        rows: &Rows,
    ) -> Result<Vec<WindowEdge>> {
        // The world is three exact parts in the spatial index: a 63-bit id does not fit one float.
        let (low, mid, high) = (
            world_id & 0xff_ffff,
            (world_id >> 24) & 0xff_ffff,
            (world_id >> 48) & 0xffff,
        );
        let edges = sqlx::query_file!(
            "src/store/graph_edges_across_window.sql",
            low,
            mid,
            high,
            rows.start,
            rows.end,
            world_id,
        )
        .fetch_all(connection)
        .await
        .context("reading the edges across a chat graph window")?;
        Ok(edges
            .into_iter()
            .map(|edge| WindowEdge {
                chat_id: edge.chat_id,
                ordinal: edge.ordinal,
                source_chat_id: edge.source_chat_id,
                source_row: edge.source_row,
                source_column: edge.source_column,
                chat_row: edge.chat_row,
                chat_column: edge.chat_column,
                rail: edge.rail,
                group_id: edge_group(
                    (edge.chat_group, edge.source_group),
                    (
                        if edge.merges { 2 } else { 1 },
                        if edge.splits { 2 } else { 1 },
                    ),
                ),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TestWorld;
    use crate::store::add_test_chat;
    use crate::store::graph_fixtures::{chain, foreign_world, world};
    use std::collections::HashSet;

    /// What a window read changed on the page: the chats and edges it received, and the ones it drew that the window
    /// before did not have and the ones it no longer has. A page that keeps what it can draws only the first.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct Work {
        requests: usize,
        chats_received: usize,
        edges_received: usize,
        chats_created: usize,
        chats_removed: usize,
        edges_created: usize,
        edges_removed: usize,
    }

    impl Work {
        /// What was done since `before`, an earlier reading of the same counts.
        fn since(self, before: Work) -> Work {
            Work {
                requests: self.requests - before.requests,
                chats_received: self.chats_received - before.chats_received,
                edges_received: self.edges_received - before.edges_received,
                chats_created: self.chats_created - before.chats_created,
                chats_removed: self.chats_removed - before.chats_removed,
                edges_created: self.edges_created - before.edges_created,
                edges_removed: self.edges_removed - before.edges_removed,
            }
        }
    }

    /// The chats and edges a window draws, by the keys the page draws them under.
    fn drawn(
        window: Option<&cairnworld::inspection::ChatGraphWindow>,
    ) -> (HashSet<i64>, HashSet<(i64, i64)>) {
        window.map_or_else(Default::default, |window| {
            (
                window.chats.iter().map(|chat| chat.chat_id).collect(),
                window
                    .edges
                    .iter()
                    .map(|edge| (edge.chat_id, edge.ordinal))
                    .collect(),
            )
        })
    }

    /// A browser's graph, doing what the page does: it asks for the windows its state says and takes the replies.
    struct Browser<'a> {
        store: &'a Store,
        viewer: i64,
        world_id: i64,
        state: cairnworld::chat_graph_state::ChatGraphState,
        work: Work,
    }

    /// What the server answers, as the page receives it: across the wire into the page's own types.
    fn wire<T: serde::Serialize, U: serde::de::DeserializeOwned>(sent: &T) -> U {
        serde_json::from_value(serde_json::to_value(sent).unwrap()).unwrap()
    }

    impl<'a> Browser<'a> {
        fn new(store: &'a Store, viewer: i64, world_id: i64) -> Self {
            Self {
                store,
                viewer,
                world_id,
                state: cairnworld::chat_graph_state::ChatGraphState::new(),
                work: Work::default(),
            }
        }

        async fn read(&mut self, ask: cairnworld::chat_graph_state::Ask) {
            let id = self.state.begin().expect("no request is on its way");
            let window = self
                .store
                .chat_graph_window(self.viewer, self.world_id, wire(&ask.request), ask.limit)
                .await
                .unwrap();
            let (before_chats, before_edges) = drawn(self.state.window.as_ref());
            assert!(self.state.finish(id, wire(&window)));
            let (chats, edges) = drawn(self.state.window.as_ref());
            let work = &mut self.work;
            work.requests += 1;
            work.chats_received += window.chats.len();
            work.edges_received += window.edges.len();
            work.chats_created += chats.difference(&before_chats).count();
            work.chats_removed += before_chats.difference(&chats).count();
            work.edges_created += edges.difference(&before_edges).count();
            work.edges_removed += before_edges.difference(&edges).count();
        }

        /// Run `operation` and say what the graph did for it.
        async fn measured(&mut self, operation: impl AsyncFnOnce(&mut Self)) -> Work {
            let before = self.work;
            operation(self).await;
            self.work.since(before)
        }
    }

    /// What each use of the graph costs the page in a history of `length` chats.
    async fn page_costs(name: &str, length: usize) -> Vec<(String, Work)> {
        use cairnworld::chat_graph_state::ChatGraphState;
        let world = world(name).await;
        let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
        let foreign = foreign_world(store).await;
        let chats = chain(store, world_id, foreign, length).await;
        let mut costs = Vec::new();

        let mut browser = Browser::new(store, viewer, world_id);
        let work = browser
            .measured(async |b| b.read(ChatGraphState::first_ask(None)).await)
            .await;
        costs.push(("opened at the newest chats".to_string(), work));
        add_test_chat(store, world_id, "new 1", &[(*chats.last().unwrap(), 0)]).await;
        add_test_chat(store, world_id, "new 2", &[]).await;
        let work = browser
            .measured(async |b| {
                let ask = b.state.refresh_ask(true);
                b.read(ask).await
            })
            .await;
        costs.push(("chats made at the end".to_string(), work));
        for page in 1..=6 {
            let work = browser
                .measured(async |b| {
                    let ask = b.state.older_ask().unwrap();
                    b.read(ask).await
                })
                .await;
            costs.push((format!("older page {page}"), work));
        }
        for page in 1..=2 {
            let work = browser
                .measured(async |b| {
                    let ask = b.state.newer_ask().unwrap();
                    b.read(ask).await
                })
                .await;
            costs.push((format!("newer page {page}"), work));
        }
        for (label, target) in [("middle", chats[length / 2]), ("oldest", chats[0])] {
            let mut browser = Browser::new(store, viewer, world_id);
            let work = browser
                .measured(async |b| b.read(ChatGraphState::first_ask(Some(target))).await)
                .await;
            assert!(browser.state.draws(target));
            costs.push((format!("jumped to the {label} chat"), work));
            let work = browser
                .measured(async |b| {
                    let ask = b
                        .state
                        .older_ask()
                        .unwrap_or_else(|| b.state.refresh_ask(true));
                    b.read(ask).await
                })
                .await;
            costs.push((
                format!("scrolled up after the jump to the {label} chat"),
                work,
            ));
            let work = browser
                .measured(async |b| {
                    let ask = b.state.newer_ask().unwrap();
                    b.read(ask).await
                })
                .await;
            costs.push((
                format!("scrolled down after the jump to the {label} chat"),
                work,
            ));
        }
        costs
    }

    /// Scalability by counting what the page is sent and draws: whatever the graph is used for, it reads one window
    /// and creates one page of rows, in a short history and in one ten times longer, and a page far into a scroll
    /// costs what the first did.
    #[tokio::test]
    async fn what_the_page_reads_and_draws_for_each_use_does_not_depend_on_the_length_of_the_history()
     {
        let short = page_costs("page-cost-short", 500).await;
        let long = page_costs("page-cost-long", 3000).await;
        let differing: Vec<String> = short
            .iter()
            .zip(&long)
            .filter(|(short, long)| short != long)
            .map(|(short, long)| {
                format!(
                    "{}: {:?} on 500 chats, {:?} on 3000",
                    short.0, short.1, long.1
                )
            })
            .collect();
        assert!(
            differing.is_empty(),
            "the page's work depends on the history:
{}",
            differing.join(
                "
"
            )
        );
        // Every use reads at most one window, and what a page creates is a page of rows.
        for (label, work) in &long {
            assert_eq!(work.requests, 1, "{label}");
            assert!(
                work.chats_received <= 150 && work.chats_created <= 150,
                "{label}: {work:?}"
            );
        }
        let pages: Vec<_> = long
            .iter()
            .filter(|(label, _)| label.starts_with("older page"))
            .collect();
        assert!(
            pages.iter().all(|(_, work)| work.chats_created == 50),
            "{pages:?}"
        );
        assert!(
            pages
                .windows(2)
                .all(|pair| pair[0].1.chats_received <= pair[1].1.chats_received.max(150))
        );
    }

    #[test]
    fn the_rows_of_a_window_are_full_unless_the_world_has_fewer_and_never_leave_the_world() {
        let rows = |request, chat_row, latest, limit| {
            let rows = window_rows(request, chat_row, latest, limit);
            (rows.start, rows.end)
        };
        let around = ChatGraphWindowRequest::Around { chat_id: 0 };
        assert_eq!(
            rows(ChatGraphWindowRequest::Latest, None, 99, 10),
            (90, 100)
        );
        assert_eq!(rows(ChatGraphWindowRequest::Latest, None, 3, 10), (0, 4));
        assert_eq!(rows(around, Some(50), 99, 10), (45, 55));
        assert_eq!(
            rows(around, Some(0), 99, 10),
            (0, 10),
            "the window slides in from the oldest end"
        );
        assert_eq!(
            rows(around, Some(99), 99, 10),
            (90, 100),
            "and from the newest end"
        );
        assert_eq!(
            rows(ChatGraphWindowRequest::From { row: 95 }, None, 99, 10),
            (95, 100)
        );
        assert_eq!(
            rows(ChatGraphWindowRequest::From { row: 500 }, None, 99, 10),
            (99, 100),
            "a row past the end is the last"
        );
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
            .chat_graph_window(owner.id, world, ChatGraphWindowRequest::Latest, 50)
            .await
            .unwrap();
        let by_chat = |chat_id: i64| page.chats.iter().find(|n| n.chat_id == chat_id).unwrap();
        assert_eq!(
            by_chat(old).participants,
            crate::inspection::Participants {
                players: 1,
                total: 2
            }
        );
        assert_eq!(
            by_chat(current).participants,
            crate::inspection::Participants {
                players: 1,
                total: 3
            },
            "a current chat counts its group's characters: the player, Mara and Toma"
        );
        assert_eq!(by_chat(old).interaction_group_id, group_id);
        assert!(by_chat(current).current && !by_chat(old).current);
        assert_eq!(
            by_chat(old).interaction_group_name,
            "player and Mara",
            "a closed chat keeps the name its group had when it ended"
        );
        assert_eq!(
            by_chat(current).interaction_group_name,
            "charcoal hut",
            "a current chat has its group's name now"
        );
    }
}
