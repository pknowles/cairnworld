//! Where each GM chat sits in the world's chat graph, written when the chat is attached to its group and never
//! moved (design.md's "Developer navigation"; `chat_graph_geometry` is the rule). The tables are derived from
//! `chat` and `chat_source`, which stay the record of the graph.

use std::collections::{HashMap, HashSet, hash_map::Entry};

use anyhow::{Context, Result};
use sqlx::{Sqlite, SqlitePool, Transaction};

use super::Store;
use cairnworld::chat_graph_geometry::{Placement, Spot, place, place_in_own_columns};

/// How many chats one transaction of the startup backfill positions.
const BACKFILL_BATCH: i64 = 5000;

/// A chat to place, and the world it is in.
struct ToPlace {
    chat_id: i64,
    world_id: i64,
}

/// What placing chats needs of one world: its next row and the columns the placements have read or changed.
struct WorldLayout {
    next_row: i64,
    /// The latest used row of the columns read so far, with the changes made since.
    columns: HashMap<usize, i64>,
    /// The same columns as the database has them, to write only what changed.
    stored: HashMap<usize, i64>,
    /// Every column of the world is in `columns`.
    complete: bool,
}

impl WorldLayout {
    /// Take columns read from the database: those read or changed already keep their value.
    fn remember(&mut self, read: HashMap<usize, i64>) {
        for (column, last_row) in read {
            self.stored.insert(column, last_row);
            self.columns.entry(column).or_insert(last_row);
        }
    }
}

/// What a batch of placements writes: the chats' nodes and their edges' rails.
#[derive(Default)]
struct Written {
    /// Each is `[chat id, world id, row, column]`.
    nodes: Vec<[i64; 4]>,
    /// Each is `[chat id, ordinal, rail]`.
    edges: Vec<[i64; 3]>,
}

impl Written {
    /// Note the node of `chat` and the rail of the edge from each of its sources.
    fn record(
        &mut self,
        chat: &ToPlace,
        row: i64,
        sources: &[(i64, i64)],
        placement: &Placement,
    ) -> Result<()> {
        let column = i64::try_from(placement.column).context("a graph column fits in i64")?;
        self.nodes.push([chat.chat_id, chat.world_id, row, column]);
        for ((ordinal, _), rail) in sources.iter().zip(&placement.rails) {
            let rail = i64::try_from(*rail).context("a graph column fits in i64")?;
            self.edges.push([chat.chat_id, *ordinal, rail]);
        }
        Ok(())
    }
}

/// The columns whose latest used row differs between `before` and `after`, in column order.
fn changed_columns(before: &HashMap<usize, i64>, after: &HashMap<usize, i64>) -> Vec<(usize, i64)> {
    let mut changed: Vec<(usize, i64)> = after
        .iter()
        .filter(|(column, last)| before.get(column) != Some(last))
        .map(|(column, last)| (*column, *last))
        .collect();
    changed.sort_unstable();
    changed
}

/// Where each source of `chat_id` is, in the sources' order. A source that is not in the graph is an error.
fn spots_of(chat_id: i64, sources: &[(i64, i64)], spots: &HashMap<i64, Spot>) -> Result<Vec<Spot>> {
    sources
        .iter()
        .map(|(_, source)| {
            spots.get(source).copied().with_context(|| {
                format!("chat {chat_id} continues chat {source}, which is not in the chat graph")
            })
        })
        .collect()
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
        Self::place_chats(transaction, &[ToPlace { chat_id, world_id }]).await
    }

    /// Place `chats`, oldest first, exactly as placing them one at a time would, and write the result: the
    /// startup backfill places thousands in one transaction, a new chat is one.
    async fn place_chats(
        transaction: &mut Transaction<'_, Sqlite>,
        chats: &[ToPlace],
    ) -> Result<()> {
        let sources = Self::sources_of(transaction, chats).await?;
        let mut spots = Self::spots_of_sources(transaction, &sources).await?;
        let mut worlds: HashMap<i64, WorldLayout> = HashMap::new();
        let mut written = Written::default();
        for chat in chats {
            let layout = match worlds.entry(chat.world_id) {
                Entry::Occupied(world) => world.into_mut(),
                Entry::Vacant(world) => {
                    world.insert(Self::start_world(transaction, chat.world_id).await?)
                }
            };
            let chat_sources = sources.get(&chat.chat_id).map_or(&[][..], Vec::as_slice);
            let source_spots = spots_of(chat.chat_id, chat_sources, &spots)?;
            let row = layout.next_row;
            layout.next_row += 1;
            let placement =
                Self::place_in_world(transaction, chat.world_id, layout, row, &source_spots)
                    .await?;
            spots.insert(
                chat.chat_id,
                Spot {
                    row,
                    column: placement.column,
                },
            );
            written.record(chat, row, chat_sources, &placement)?;
        }
        Self::write_placed(transaction, &written).await?;
        for (world_id, layout) in &worlds {
            let changed = changed_columns(&layout.stored, &layout.columns);
            Self::write_columns(transaction, *world_id, &changed).await?;
        }
        Ok(())
    }

    /// The `(ordinal, source chat)` of each source of each chat, in the sources' order.
    async fn sources_of(
        transaction: &mut Transaction<'_, Sqlite>,
        chats: &[ToPlace],
    ) -> Result<HashMap<i64, Vec<(i64, i64)>>> {
        let ids = serde_json::to_string(&chats.iter().map(|chat| chat.chat_id).collect::<Vec<_>>())
            .context("listing the chats to place")?;
        let rows = sqlx::query!(
            "SELECT chat_source.chat_id AS \"chat_id!: i64\", chat_source.ordinal AS \"ordinal!: i64\", \
                    chat_source.source_chat_id AS \"source_chat_id!: i64\" \
             FROM json_each(?) AS placed \
             CROSS JOIN chat_source ON chat_source.chat_id = placed.value \
             ORDER BY chat_source.chat_id, chat_source.ordinal",
            ids,
        )
        .fetch_all(&mut **transaction)
        .await
        .context("reading the sources of the chats to place")?;
        let mut sources: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
        for row in rows {
            sources
                .entry(row.chat_id)
                .or_default()
                .push((row.ordinal, row.source_chat_id));
        }
        Ok(sources)
    }

    /// Where the sources that are already in the graph are. A source placed by this batch is added as it is placed.
    async fn spots_of_sources(
        transaction: &mut Transaction<'_, Sqlite>,
        sources: &HashMap<i64, Vec<(i64, i64)>>,
    ) -> Result<HashMap<i64, Spot>> {
        let wanted: HashSet<i64> = sources
            .values()
            .flatten()
            .map(|(_, source)| *source)
            .collect();
        let wanted = serde_json::to_string(&wanted).context("listing the sources to find")?;
        let rows = sqlx::query!(
            "SELECT graph_node.chat_id AS \"chat_id!: i64\", graph_node.row_no AS \"row_no!: i64\", \
                    graph_node.column_no AS \"column_no!: i64\" \
             FROM json_each(?) AS wanted CROSS JOIN graph_node ON graph_node.chat_id = wanted.value",
            wanted,
        )
        .fetch_all(&mut **transaction)
        .await
        .context("finding where the sources are")?;
        rows.into_iter()
            .map(|node| {
                let column =
                    usize::try_from(node.column_no).context("a graph column is not negative")?;
                Ok((
                    node.chat_id,
                    Spot {
                        row: node.row_no,
                        column,
                    },
                ))
            })
            .collect()
    }

    /// The world's next row. Its columns are read when a placement needs them.
    async fn start_world(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
    ) -> Result<WorldLayout> {
        let next_row = sqlx::query_scalar!(
            "SELECT COALESCE(MAX(row_no) + 1, 0) AS \"row_no!: i64\" FROM graph_node WHERE world_id = ?",
            world_id,
        )
        .fetch_one(&mut **transaction)
        .await
        .with_context(|| format!("finding the next graph row of world {world_id}"))?;
        Ok(WorldLayout {
            next_row,
            columns: HashMap::new(),
            stored: HashMap::new(),
            complete: false,
        })
    }

    /// Place a chat at `row` of the world. A chat whose every rail is its source's own column, which is nearly
    /// every chat, needs only those columns, so only they are read: the cost does not grow with the columns an old
    /// fan left behind. Any other chat looks for the leftmost clear column and so reads them all, once.
    async fn place_in_world(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        layout: &mut WorldLayout,
        row: i64,
        spots: &[Spot],
    ) -> Result<Placement> {
        if !layout.complete {
            let wanted: Vec<usize> = spots
                .iter()
                .map(|spot| spot.column)
                .chain([0])
                .filter(|column| !layout.columns.contains_key(column))
                .collect();
            let named = Self::columns_named(transaction, world_id, &wanted).await?;
            layout.remember(named);
        }
        if let Some(placement) = place_in_own_columns(&mut layout.columns, row, spots) {
            return Ok(placement);
        }
        if !layout.complete {
            let every = Self::all_columns(transaction, world_id).await?;
            layout.remember(every);
            layout.complete = true;
        }
        let mut last_rows: Vec<i64> = (0..layout.columns.len())
            .map(|column| layout.columns[&column])
            .collect();
        let placement = place(&mut last_rows, row, spots);
        layout.columns = last_rows.into_iter().enumerate().collect();
        Ok(placement)
    }

    /// The latest used row of the world's columns `wanted`, found by key (the CROSS JOIN keeps the wanted columns
    /// first, as the plan test checks); a column that does not exist is not in the answer.
    async fn columns_named(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        wanted: &[usize],
    ) -> Result<HashMap<usize, i64>> {
        if wanted.is_empty() {
            return Ok(HashMap::new());
        }
        let wanted = serde_json::to_string(wanted).context("listing the graph columns wanted")?;
        let columns = sqlx::query!(
            "SELECT graph_column.column_no AS \"column_no!: i64\", graph_column.last_row AS \"last_row!: i64\" \
             FROM json_each(?2) AS wanted \
             CROSS JOIN graph_column ON graph_column.world_id = ?1 AND graph_column.column_no = wanted.value",
            world_id,
            wanted,
        )
        .fetch_all(&mut **transaction)
        .await
        .with_context(|| format!("reading graph columns of world {world_id}"))?;
        columns
            .into_iter()
            .map(|column| Ok((usize::try_from(column.column_no)?, column.last_row)))
            .collect()
    }

    /// The latest used row of every column of the world.
    async fn all_columns(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
    ) -> Result<HashMap<usize, i64>> {
        let columns = sqlx::query!(
            "SELECT column_no AS \"column_no!: i64\", last_row AS \"last_row!: i64\" FROM graph_column \
             WHERE world_id = ?",
            world_id,
        )
        .fetch_all(&mut **transaction)
        .await
        .with_context(|| format!("reading the graph columns of world {world_id}"))?;
        columns
            .into_iter()
            .map(|column| Ok((usize::try_from(column.column_no)?, column.last_row)))
            .collect()
    }

    /// Write the nodes, then the edges, whose span the database's trigger records from the nodes.
    async fn write_placed(
        transaction: &mut Transaction<'_, Sqlite>,
        written: &Written,
    ) -> Result<()> {
        let nodes = serde_json::to_string(&written.nodes).context("listing the nodes placed")?;
        sqlx::query!(
            "INSERT INTO graph_node (chat_id, world_id, row_no, column_no) \
             SELECT value ->> 0, value ->> 1, value ->> 2, value ->> 3 FROM json_each(?)",
            nodes,
        )
        .execute(&mut **transaction)
        .await
        .context("placing chats in the graph")?;
        let edges = serde_json::to_string(&written.edges).context("listing the edges routed")?;
        sqlx::query!(
            "INSERT INTO graph_edge (chat_id, ordinal, rail) \
             SELECT value ->> 0, value ->> 1, value ->> 2 FROM json_each(?)",
            edges,
        )
        .execute(&mut **transaction)
        .await
        .context("routing the edges of the chats placed")?;
        Ok(())
    }

    /// Record the columns whose latest used row changed.
    async fn write_columns(
        transaction: &mut Transaction<'_, Sqlite>,
        world_id: i64,
        changed: &[(usize, i64)],
    ) -> Result<()> {
        for (index, last_row) in changed {
            let index = i64::try_from(*index).context("a graph column fits in i64")?;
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

    /// Place the GM chats an earlier version of the database made, oldest first, as writing them would have.
    /// Run once as the store opens and before any writer: each batch is its own transaction, and a restart
    /// continues after the highest chat placed, so nothing placed is placed again.
    pub(super) async fn backfill_graph_layout(pool: &SqlitePool) -> Result<()> {
        while Self::backfill_batch(pool, BACKFILL_BATCH).await? > 0 {}
        Ok(())
    }

    /// Place the next `size` chats the graph does not place yet, in one transaction; how many were placed.
    pub(super) async fn backfill_batch(pool: &SqlitePool, size: i64) -> Result<usize> {
        let mut transaction = pool
            .begin()
            .await
            .context("starting a batch of the chat graph backfill")?;
        let chats: Vec<ToPlace> = sqlx::query!(
            "SELECT chat.id AS \"chat_id!: i64\", agent.world_id AS \"world_id!: i64\" FROM chat \
             JOIN agent ON agent.id = chat.agent_id \
             WHERE chat.interaction_group_id IS NOT NULL \
               AND chat.id > COALESCE((SELECT MAX(chat_id) FROM graph_node), 0) \
             ORDER BY chat.id LIMIT ?",
            size,
        )
        .fetch_all(&mut *transaction)
        .await
        .context("finding the chats the graph does not place yet")?
        .into_iter()
        .map(|chat| ToPlace {
            chat_id: chat.chat_id,
            world_id: chat.world_id,
        })
        .collect();
        if !chats.is_empty() {
            Self::place_chats(&mut transaction, &chats).await?;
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
    use super::*;
    use crate::inspection::{ChatGraphWindow, ChatGraphWindowRequest};
    use crate::store::graph_fixtures::{chain, foreign_world, instructions, world};
    use crate::store::{add_test_chat, add_test_group};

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
        let missing = store
            .chat_graph_window(
                viewer,
                world_id,
                ChatGraphWindowRequest::Around { chat_id: 999_999 },
                10,
            )
            .await
            .unwrap();
        assert_eq!(missing.missing_chat, Some(999_999));
        assert_eq!(
            missing
                .latest_row
                .map(|latest| missing.end_row - 1 == latest),
            Some(true),
            "a chat that is not in the graph is answered with the newest rows and says so"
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

    /// What reading the agents the inspector names costs, in SQLite instructions, in a history of `length` chats.
    async fn agent_costs(name: &str, length: usize) -> Vec<(&'static str, usize)> {
        let world = world(name).await;
        let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
        let foreign = foreign_world(store).await;
        let chats = chain(store, world_id, foreign, length).await;
        let middle = chats[length / 2];
        let agent: i64 = sqlx::query_scalar("SELECT agent_id FROM chat WHERE id = ?")
            .bind(middle)
            .fetch_one(&store.pool())
            .await
            .unwrap();
        let (found, by_chat) =
            instructions(store, store.agents_of_chats(world_id, &[middle])).await;
        assert_eq!(found.unwrap().len(), 1);
        let (found, by_id) = instructions(store, store.agents_named(world_id, &[agent])).await;
        assert_eq!(found.unwrap().len(), 1);
        let (listed, tab) = instructions(store, store.world_agents(viewer, world_id)).await;
        let listed = listed.unwrap();
        assert!(!listed.is_empty() && listed.iter().all(|agent| agent.role != "gm"));
        vec![
            ("the agent of a chat", by_chat),
            ("an agent by its id", by_id),
            ("the Agents tab", tab),
        ]
    }

    /// Scalability by counting: the agents the inspector reads cost the same in a history ten times longer.
    #[tokio::test]
    async fn reading_agents_costs_the_same_in_a_short_history_and_a_long_one() {
        let short = agent_costs("agent-cost-short", 300).await;
        let long = agent_costs("agent-cost-long", 3000).await;
        for ((label, short_steps), (_, long_steps)) in short.iter().zip(&long) {
            assert!(
                *long_steps * 10 <= *short_steps * 13,
                "{label}: {short_steps} instructions on 300 chats and {long_steps} on 3000"
            );
        }
    }

    /// The Agents tab reads from the partial index of chats that are not a game master's, and the agents of
    /// chats are found by key: neither scans a table that grows with the history.
    #[tokio::test]
    async fn the_agent_reads_use_keys_and_the_partial_index() {
        let world = world("agent-plans").await;
        let plan: Vec<String> = sqlx::query(&format!(
            "EXPLAIN QUERY PLAN {}",
            Store::AGENT_LIST_CHATS_SQL
        ))
        .bind(world.installed.world_id)
        .fetch_all(&world.store.pool())
        .await
        .unwrap()
        .iter()
        .map(|row| sqlx::Row::get::<String, _>(row, "detail"))
        .collect();
        assert!(
            plan.iter().any(|step| step.contains("agent_list_chats")),
            "the agent list is read through its partial index: {plan:?}"
        );
        assert!(
            plan.iter().all(|step| !step.starts_with("SCAN agent")),
            "no scan of every agent: {plan:?}"
        );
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

    /// What adding a chat that continues the newest costs, after `fan` children of one chat were made: a fan keeps
    /// one column per child, so the world has that many columns that the new chat has nothing to do with.
    async fn continuation_cost_after_a_fan(name: &str, fan: usize) -> usize {
        let world = world(name).await;
        let (store, world_id) = (&world.store, world.installed.world_id);
        // Chats without characters, so that only the graph's writer is measured.
        let chat = async |name: &str, sources: &[(i64, i64)]| {
            add_test_group(store, world_id, name, &[], sources).await.1
        };
        let root = chat("root", &[]).await;
        let mut newest = root;
        for number in 0..fan {
            newest = chat(&format!("child {number}"), &[(root, 0)]).await;
        }
        let (_, steps) = instructions(store, chat("straight on", &[(newest, 0)])).await;
        steps
    }

    /// Scalability by counting: a chat that continues the newest, in its own column, reads and writes nothing about
    /// the other columns, however many an old fan left behind.
    #[tokio::test]
    async fn a_straight_continuation_costs_the_same_after_a_wide_history_as_after_a_narrow_one() {
        let narrow = continuation_cost_after_a_fan("fan-narrow", 3).await;
        let wide = continuation_cost_after_a_fan("fan-wide", 300).await;
        assert!(
            wide * 10 <= narrow * 13,
            "{narrow} instructions after a fan of 3 and {wide} after a fan of 300"
        );
    }
}
