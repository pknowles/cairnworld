//! Where each GM chat sits in the world's chat graph, written when the chat is attached to its group and never
//! moved (design.md's "Developer navigation"; `chat_graph_geometry` is the rule). The tables are derived from
//! `chat` and `chat_source`, which stay the record of the graph.

use anyhow::{Context, Result, bail};
use sqlx::{Sqlite, SqlitePool, Transaction};

use super::Store;
use cairnworld::chat_graph_geometry::{Spot, place};

/// How many chats one transaction of the startup backfill positions.
const BACKFILL_BATCH: i64 = 500;

/// A source of the chat being placed, and where it is.
struct SourcePlace {
    ordinal: i64,
    source_chat_id: i64,
    spot: Spot,
}

impl Store {
    /// Give `chat_id`, a chat just attached to a group, the next row of its world, a column, and a rail for the
    /// edge from each of its sources. The sources are in the graph already, because a chat continues only older
    /// chats. Done in the writer's own transaction, so the chat and its place appear together or not at all.
    pub(super) async fn position_chat(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
    ) -> Result<()> {
        let world_id = sqlx::query_scalar!(
            "SELECT agent.world_id FROM chat JOIN agent ON agent.id = chat.agent_id WHERE chat.id = ?",
            chat_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("finding the world of chat {chat_id}"))?;
        let row = sqlx::query_scalar!(
            "SELECT COALESCE(MAX(row_no) + 1, 0) AS \"row_no!: i64\" FROM graph_node WHERE world_id = ?",
            world_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("finding the next graph row of world {world_id}"))?;
        let sources = Self::source_places(transaction, chat_id).await?;
        let before = sqlx::query_scalar!(
            "SELECT last_row FROM graph_column WHERE world_id = ? ORDER BY column_no",
            world_id,
        )
        .fetch_all(&mut **transaction)
        .await
        .with_context(|| format!("reading the graph columns of world {world_id}"))?;

        let mut last_rows = before.clone();
        let spots: Vec<Spot> = sources.iter().map(|source| source.spot).collect();
        let placement = place(&mut last_rows, row, &spots);

        Self::write_node(transaction, chat_id, world_id, row, placement.column).await?;
        Self::write_columns(transaction, world_id, &before, &last_rows).await?;
        Self::write_edges(transaction, chat_id, &sources, &placement.rails).await
    }

    /// Where each source of `chat_id` is, in the sources' order. A source that is not in the graph is an error.
    async fn source_places(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
    ) -> Result<Vec<SourcePlace>> {
        sqlx::query!(
            "SELECT chat_source.ordinal AS \"ordinal!: i64\", \
                    chat_source.source_chat_id AS \"source_chat_id!: i64\", \
                    graph_node.row_no AS \"row_no?: i64\", graph_node.column_no AS \"column_no?: i64\" \
             FROM chat_source \
             LEFT JOIN graph_node ON graph_node.chat_id = chat_source.source_chat_id \
             WHERE chat_source.chat_id = ? ORDER BY chat_source.ordinal",
            chat_id,
        )
        .fetch_all(&mut **transaction)
        .await
        .with_context(|| format!("reading the sources of chat {chat_id}"))?
        .into_iter()
        .map(|source| {
            let (Some(row), Some(column)) = (source.row_no, source.column_no) else {
                bail!(
                    "chat {chat_id} continues chat {}, which is not in the chat graph",
                    source.source_chat_id
                );
            };
            Ok(SourcePlace {
                ordinal: source.ordinal,
                source_chat_id: source.source_chat_id,
                spot: Spot {
                    row,
                    column: usize::try_from(column).context("a graph column is not negative")?,
                },
            })
        })
        .collect()
    }

    async fn write_node(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
        world_id: i64,
        row: i64,
        column: usize,
    ) -> Result<()> {
        let column = i64::try_from(column).context("a graph column fits in i64")?;
        sqlx::query!(
            "INSERT INTO graph_node (chat_id, world_id, row_no, column_no) VALUES (?, ?, ?, ?)",
            chat_id,
            world_id,
            row,
            column,
        )
        .execute(&mut **transaction)
        .await
        .with_context(|| format!("placing chat {chat_id} in the graph"))?;
        Ok(())
    }

    /// Record the columns whose latest used row changed.
    async fn write_columns(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        before: &[i64],
        after: &[i64],
    ) -> Result<()> {
        for (index, last_row) in after.iter().enumerate() {
            if before.get(index) == Some(last_row) {
                continue;
            }
            let index = i64::try_from(index).context("a graph column fits in i64")?;
            sqlx::query!(
                "INSERT INTO graph_column (world_id, column_no, last_row) VALUES (?, ?, ?) \
                 ON CONFLICT (world_id, column_no) DO UPDATE SET last_row = excluded.last_row",
                world_id,
                index,
                last_row,
            )
            .execute(&mut **transaction)
            .await
            .with_context(|| format!("marking graph column {index} of world {world_id} used"))?;
        }
        Ok(())
    }

    /// Record the rail of the edge from each source to the chat.
    async fn write_edges(
        transaction: &mut Transaction<'_, Sqlite>,
        chat_id: i64,
        sources: &[SourcePlace],
        rails: &[usize],
    ) -> Result<()> {
        for (source, rail) in sources.iter().zip(rails) {
            let rail = i64::try_from(*rail).context("a graph column fits in i64")?;
            sqlx::query!(
                "INSERT INTO graph_edge (chat_id, ordinal, rail) VALUES (?, ?, ?)",
                chat_id,
                source.ordinal,
                rail,
            )
            .execute(&mut **transaction)
            .await
            .with_context(|| {
                format!(
                    "routing the edge from chat {} to chat {chat_id}",
                    source.source_chat_id
                )
            })?;
        }
        Ok(())
    }

    /// Place the GM chats an earlier version of the database made, oldest first, as `position_chat` would have.
    /// Run once as the store opens and before any writer: each batch is its own transaction, and a restart
    /// continues after the highest chat placed, so nothing placed is placed again.
    pub(super) async fn backfill_graph_layout(pool: &SqlitePool) -> Result<()> {
        while Self::backfill_batch(pool, BACKFILL_BATCH).await? > 0 {}
        Ok(())
    }

    /// Place the next `size` chats the graph does not place yet, in one transaction; how many were placed.
    async fn backfill_batch(pool: &SqlitePool, size: i64) -> Result<usize> {
        let mut transaction = pool
            .begin()
            .await
            .context("starting a batch of the chat graph backfill")?;
        let chats: Vec<i64> = sqlx::query_scalar!(
            "SELECT chat.id FROM chat \
             WHERE chat.interaction_group_id IS NOT NULL \
               AND chat.id > COALESCE((SELECT MAX(chat_id) FROM graph_node), 0) \
             ORDER BY chat.id LIMIT ?",
            size,
        )
        .fetch_all(&mut *transaction)
        .await
        .context("finding the chats the graph does not place yet")?;
        for chat_id in &chats {
            Self::position_chat(&mut transaction, *chat_id).await?;
        }
        transaction
            .commit()
            .await
            .context("committing a batch of the chat graph backfill")?;
        Ok(chats.len())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::inspection::{ChatGraphWindow, ChatGraphWindowRequest};
    use crate::store::{TestWorld, add_test_chat};

    async fn world(name: &str) -> TestWorld {
        let world = TestWorld::hut(name, "warden@example.test", "Warden").await;
        world
            .store
            .set_developer_mode(world.owner.id, world.installed.world_id, true)
            .await
            .unwrap();
        world
    }

    async fn foreign_world(store: &Store) -> i64 {
        let owner = store
            .find_or_create_user("other@example.test", "Other")
            .await
            .unwrap();
        store
            .install_scenario(&owner, &crate::scenario::Scenario::hut())
            .await
            .unwrap()
            .world_id
    }

    /// `length` chats of `world_id`, each continuing the one before, with a chat of `foreign` between each, in one
    /// transaction so a long history is quick to make. Returns the chats, oldest first.
    async fn chain(store: &Store, world_id: i64, foreign: i64, length: usize) -> Vec<i64> {
        let location_of = |world: i64| async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT id FROM location WHERE world_id = ? ORDER BY id LIMIT 1",
            )
            .bind(world)
            .fetch_one(&store.pool())
            .await
            .unwrap()
        };
        let (location, foreign_location) =
            (location_of(world_id).await, location_of(foreign).await);
        let mut transaction = store.pool().begin().await.unwrap();
        let mut chats: Vec<i64> = Vec::new();
        for number in 0..length {
            let sources: Vec<(i64, i64)> =
                chats.last().map(|&chat| (chat, 0)).into_iter().collect();
            let (_, chat) = Store::spawn_interaction_group_chat(
                &mut transaction,
                world_id,
                location,
                &format!("chain {number}"),
                &sources,
            )
            .await
            .unwrap();
            chats.push(chat);
            Store::spawn_interaction_group_chat(
                &mut transaction,
                foreign,
                foreign_location,
                &format!("elsewhere {number}"),
                &[],
            )
            .await
            .unwrap();
        }
        transaction.commit().await.unwrap();
        chats
    }

    type Nodes = Vec<(i64, i64, i64, i64)>;

    /// Everything the graph stores, to compare one run of placing with another.
    async fn stored(store: &Store) -> (Nodes, Vec<(i64, i64)>, Vec<(i64, i64, i64)>) {
        let pool = store.pool();
        let nodes = sqlx::query_as(
            "SELECT chat_id, world_id, row_no, column_no FROM graph_node ORDER BY chat_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let columns = sqlx::query_as(
            "SELECT world_id * 1000 + column_no, last_row FROM graph_column ORDER BY 1",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let edges = sqlx::query_as(
            "SELECT chat_id, ordinal, rail FROM graph_edge ORDER BY chat_id, ordinal",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        (nodes, columns, edges)
    }

    #[tokio::test]
    async fn a_chat_keeps_its_row_and_column_as_more_chats_are_made_and_each_world_has_its_own_rows()
     {
        let world = world("graph-fixed").await;
        let (store, world_id) = (&world.store, world.installed.world_id);
        let foreign = foreign_world(store).await;
        let first = chain(store, world_id, foreign, 12).await;
        let before = stored(store).await;
        let rows_of = |nodes: &Nodes, world: i64| -> Vec<i64> {
            nodes
                .iter()
                .filter(|node| node.1 == world)
                .map(|node| node.2)
                .collect()
        };
        let rows = rows_of(&before.0, world_id);
        assert_eq!(
            rows,
            (0..rows.len() as i64).collect::<Vec<_>>(),
            "one row per chat, from 0, in this world"
        );
        let foreign_rows = rows_of(&before.0, foreign);
        assert_eq!(
            foreign_rows,
            (0..foreign_rows.len() as i64).collect::<Vec<_>>(),
            "the other world has its own rows"
        );

        // A split, a merge and a late child of the oldest chat of the chain.
        let a = add_test_chat(store, world_id, "a", &[(first[5], 0)]).await;
        let b = add_test_chat(store, world_id, "b", &[(first[5], 0)]).await;
        add_test_chat(store, world_id, "merged", &[(a, 0), (b, 0)]).await;
        add_test_chat(store, world_id, "late", &[(first[0], 0)]).await;
        let after = stored(store).await;
        assert!(
            before.0.iter().all(|node| after.0.contains(node)),
            "no chat moved"
        );
        assert!(
            before.2.iter().all(|edge| after.2.contains(edge)),
            "no earlier edge changed its rail"
        );
    }

    #[tokio::test]
    async fn the_backfill_places_chats_exactly_as_writing_them_did_and_continues_after_a_partial_run()
     {
        let world = world("graph-backfill").await;
        let (store, world_id) = (&world.store, world.installed.world_id);
        let foreign = foreign_world(store).await;
        let chats = chain(store, world_id, foreign, 25).await;
        let a = add_test_chat(store, world_id, "a", &[(chats[10], 0)]).await;
        let b = add_test_chat(store, world_id, "b", &[(chats[10], 0)]).await;
        add_test_chat(store, world_id, "merged", &[(a, 0), (b, 0)]).await;
        add_test_chat(store, world_id, "late", &[(chats[0], 0)]).await;
        let written = stored(store).await;

        for table in ["graph_edge", "graph_column", "graph_node"] {
            sqlx::query(&format!("DELETE FROM {table}"))
                .execute(&store.pool())
                .await
                .unwrap();
        }
        // A run that stopped after one small batch, then the rest.
        assert_eq!(Store::backfill_batch(&store.pool(), 7).await.unwrap(), 7);
        Store::backfill_graph_layout(&store.pool()).await.unwrap();
        assert_eq!(
            stored(store).await,
            written,
            "the backfill places each chat where writing it did"
        );
        let spans: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM graph_edge_span")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        assert_eq!(
            spans,
            i64::try_from(written.2.len()).unwrap(),
            "every edge has its entry in the spatial index"
        );
    }

    #[tokio::test]
    async fn a_chat_that_continues_a_chat_outside_the_graph_is_refused_and_leaves_nothing_behind() {
        let world = world("graph-refused").await;
        let (store, world_id) = (&world.store, world.installed.world_id);
        let player = store.create_agent(world_id).await.unwrap();
        let player_chat = store.agent_chat(player).await.unwrap().chat_id();
        let before = stored(store).await;
        let mut transaction = store.pool().begin().await.unwrap();
        let location: i64 =
            sqlx::query_scalar("SELECT id FROM location WHERE world_id = ? LIMIT 1")
                .bind(world_id)
                .fetch_one(&mut *transaction)
                .await
                .unwrap();
        let error = Store::spawn_interaction_group_chat(
            &mut transaction,
            world_id,
            location,
            "bad",
            &[(player_chat, 0)],
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("not in the chat graph"),
            "{error:#}"
        );
        drop(transaction);
        assert_eq!(
            stored(store).await,
            before,
            "the refused write left no place behind"
        );
    }

    /// The edges whose rows overlap `rows`, found with plain SQL over the canonical sources.
    async fn crossing_edges(
        store: &Store,
        world_id: i64,
        rows: std::ops::Range<i64>,
    ) -> Vec<(i64, i64)> {
        sqlx::query_as(
            "SELECT chat_source.chat_id, chat_source.ordinal FROM chat_source \
             JOIN graph_node AS child ON child.chat_id = chat_source.chat_id \
             JOIN graph_node AS source ON source.chat_id = chat_source.source_chat_id \
             WHERE child.world_id = ? AND child.row_no >= ? AND source.row_no < ? ORDER BY 1, 2",
        )
        .bind(world_id)
        .bind(rows.start)
        .bind(rows.end)
        .fetch_all(&store.pool())
        .await
        .unwrap()
    }

    fn edge_keys(window: &ChatGraphWindow) -> Vec<(i64, i64)> {
        window
            .edges
            .iter()
            .map(|edge| (edge.chat_id, edge.ordinal))
            .collect()
    }

    #[tokio::test]
    async fn a_window_has_its_chats_and_every_edge_across_it_including_edges_with_neither_end_in_it()
     {
        let world = world("graph-window").await;
        let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
        let foreign = foreign_world(store).await;
        let chats = chain(store, world_id, foreign, 60).await;
        // A late child of the oldest chat: its edge runs the whole length of the graph.
        let late = add_test_chat(store, world_id, "late", &[(chats[0], 0)]).await;
        let latest =
            sqlx::query_scalar::<_, i64>("SELECT MAX(row_no) FROM graph_node WHERE world_id = ?")
                .bind(world_id)
                .fetch_one(&store.pool())
                .await
                .unwrap();

        let newest = store
            .chat_graph_window(viewer, world_id, ChatGraphWindowRequest::Latest, 10)
            .await
            .unwrap();
        assert_eq!(
            (newest.first_row, newest.end_row, newest.latest_row),
            (latest - 9, latest + 1, Some(latest))
        );
        assert_eq!(newest.chats.last().unwrap().chat_id, late);
        assert_eq!(newest.chats.len(), 10);

        let middle = store
            .chat_graph_window(
                viewer,
                world_id,
                ChatGraphWindowRequest::Around { chat_id: chats[30] },
                10,
            )
            .await
            .unwrap();
        assert!(middle.chats.iter().any(|chat| chat.chat_id == chats[30]));
        let (first, end) = (middle.first_row, middle.end_row);
        assert_eq!(end - first, 10);
        assert_eq!(
            edge_keys(&middle),
            crossing_edges(store, world_id, first..end).await
        );
        let long = middle
            .edges
            .iter()
            .find(|edge| edge.chat_id == late)
            .expect("the long edge crosses the middle window");
        assert!(
            long.source_row < first && long.chat_row >= end,
            "neither end is in the window"
        );

        let from = store
            .chat_graph_window(
                viewer,
                world_id,
                ChatGraphWindowRequest::From { row: 0 },
                10,
            )
            .await
            .unwrap();
        assert_eq!((from.first_row, from.end_row), (0, 10));
        assert_eq!(
            edge_keys(&from),
            crossing_edges(store, world_id, 0..10).await
        );
        // Any window agrees with the canonical sources.
        for start in [0, 7, 33, latest - 3] {
            let window = store
                .chat_graph_window(
                    viewer,
                    world_id,
                    ChatGraphWindowRequest::From { row: start },
                    5,
                )
                .await
                .unwrap();
            assert_eq!(
                edge_keys(&window),
                crossing_edges(store, world_id, window.first_row..window.end_row).await,
                "window from {start}"
            );
        }
    }

    #[tokio::test]
    async fn only_an_active_member_with_developer_mode_reads_a_window_and_a_bad_request_is_refused()
    {
        let world = world("graph-window-access").await;
        let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
        let stranger = store
            .find_or_create_user("stranger@example.test", "Stranger")
            .await
            .unwrap();
        assert!(
            store
                .chat_graph_window(stranger.id, world_id, ChatGraphWindowRequest::Latest, 10)
                .await
                .is_err()
        );
        for limit in [0, 1001] {
            assert!(
                store
                    .chat_graph_window(viewer, world_id, ChatGraphWindowRequest::Latest, limit)
                    .await
                    .is_err(),
                "limit {limit}"
            );
        }
        assert!(
            store
                .chat_graph_window(
                    viewer,
                    world_id,
                    ChatGraphWindowRequest::From { row: -1 },
                    10
                )
                .await
                .is_err()
        );
        assert!(
            store
                .chat_graph_window(
                    viewer,
                    world_id,
                    ChatGraphWindowRequest::Around { chat_id: 999_999 },
                    10
                )
                .await
                .is_err()
        );
        let empty = store.create_world("no chats").await.unwrap();
        sqlx::query("INSERT INTO world_member (world_id, user_id, access) VALUES (?, ?, 'active')")
            .bind(empty)
            .bind(viewer)
            .execute(&store.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE world SET developer_mode = 1 WHERE id = ?")
            .bind(empty)
            .execute(&store.pool())
            .await
            .unwrap();
        let window = store
            .chat_graph_window(viewer, empty, ChatGraphWindowRequest::Latest, 10)
            .await
            .unwrap();
        assert_eq!(
            (
                window.latest_row,
                window.chats.len(),
                window.edges.len(),
                window.width
            ),
            (None, 0, 0, 0)
        );
    }

    /// How many instructions SQLite runs for `work`, counted by its progress handler on the store's one connection.
    async fn instructions<T>(
        store: &Store,
        work: impl std::future::Future<Output = T>,
    ) -> (T, usize) {
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        {
            let mut connection = store.pool().acquire().await.unwrap();
            connection
                .lock_handle()
                .await
                .unwrap()
                .set_progress_handler(1, move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    // Returning false would interrupt the statement.
                    true
                });
        }
        let result = work.await;
        store
            .pool()
            .acquire()
            .await
            .unwrap()
            .lock_handle()
            .await
            .unwrap()
            .remove_progress_handler();
        (result, count.load(Ordering::Relaxed))
    }

    /// What reading and writing the graph costs, in SQLite instructions, in a history of `length` chats.
    async fn costs(name: &str, length: usize) -> Vec<(&'static str, usize)> {
        let world = world(name).await;
        let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
        let foreign = foreign_world(store).await;
        let chats = chain(store, world_id, foreign, length).await;
        let mut costs = Vec::new();
        for (label, request) in [
            ("window at the newest chats", ChatGraphWindowRequest::Latest),
            (
                "window around a chat in the middle",
                ChatGraphWindowRequest::Around {
                    chat_id: chats[length / 2],
                },
            ),
            (
                "window around the oldest chat",
                ChatGraphWindowRequest::Around { chat_id: chats[0] },
            ),
        ] {
            let (window, steps) = instructions(
                store,
                store.chat_graph_window(viewer, world_id, request, 50),
            )
            .await;
            assert_eq!(window.unwrap().chats.len(), 50);
            costs.push((label, steps));
        }
        let (_, steps) = instructions(
            store,
            add_test_chat(store, world_id, "next", &[(*chats.last().unwrap(), 0)]),
        )
        .await;
        costs.push(("adding a chat that continues the newest", steps));
        let (_, steps) = instructions(
            store,
            add_test_chat(store, world_id, "late", &[(chats[0], 0)]),
        )
        .await;
        costs.push(("adding a late child of the oldest chat", steps));
        costs
    }

    /// Scalability by counting: each use costs the same number of instructions, within a B-tree level or two, in a
    /// history ten times longer. A scan would multiply the count by ten.
    #[tokio::test]
    async fn reading_and_writing_the_graph_cost_the_same_in_a_short_history_and_a_long_one() {
        let short = costs("graph-cost-short", 300).await;
        let long = costs("graph-cost-long", 3000).await;
        for ((label, short_steps), (_, long_steps)) in short.iter().zip(&long) {
            assert!(
                *long_steps * 10 <= *short_steps * 13,
                "{label}: {short_steps} instructions on 300 chats and {long_steps} on 3000"
            );
        }
    }
}
