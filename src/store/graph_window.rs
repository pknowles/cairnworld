//! Reading a window of a world's chat graph (design.md's "Developer navigation"): consecutive rows of the
//! positions `graph_layout` fixed, and every edge that crosses them. The whole read is one transaction on one
//! connection, so the access check, the chats and the edges are one snapshot, and the one-connection pool is never
//! asked for a second connection while the transaction holds the first.

use anyhow::{Context, Result, ensure};
use cairnworld::chat_graph_state::edge_group;
use sqlx::SqliteConnection;

use super::Store;
use crate::inspection::{ChatGraphWindow, ChatGraphWindowRequest, WindowChat, WindowEdge};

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
        let Some(rows) = Self::rows_of_window(&mut transaction, world_id, request, limit).await?
        else {
            return Ok(ChatGraphWindow {
                first_row: 0,
                end_row: 0,
                latest_row: None,
                width,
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
            chats,
            edges,
        })
    }

    /// The rows `request` covers, or none while the world has no GM chat.
    async fn rows_of_window(
        connection: &mut SqliteConnection,
        world_id: i64,
        request: ChatGraphWindowRequest,
        limit: i64,
    ) -> Result<Option<Rows>> {
        let latest = sqlx::query_scalar!(
            "SELECT MAX(row_no) AS \"latest?: i64\" FROM graph_node WHERE world_id = ?",
            world_id,
        )
        .fetch_one(&mut *connection)
        .await
        .context("finding the newest row of the chat graph")?;
        let chat_row = match request {
            ChatGraphWindowRequest::Around { chat_id } => Some(
                sqlx::query_scalar!(
                    "SELECT row_no FROM graph_node WHERE chat_id = ? AND world_id = ?",
                    chat_id,
                    world_id,
                )
                .fetch_optional(&mut *connection)
                .await
                .context("finding the row of a chat in the chat graph")?
                .with_context(|| {
                    format!("chat {chat_id} is not in the chat graph of world {world_id}")
                })?,
            ),
            _ => None,
        };
        Ok(latest.map(|latest| window_rows(request, chat_row, latest, limit)))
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
        // CROSS JOIN keeps the order written: the spatial index first, then each edge's records by key, so no
        // chat table is ever scanned to find the edges.
        let edges = sqlx::query!(
            "SELECT graph_edge.chat_id, graph_edge.ordinal, graph_edge.rail, \
                    chat_source.source_chat_id, \
                    source.row_no AS source_row, source.column_no AS source_column, \
                    child.row_no AS chat_row, child.column_no AS chat_column, \
                    source_chat.interaction_group_id AS \"source_group!: i64\", \
                    child_chat.interaction_group_id AS \"chat_group!: i64\", \
                    (SELECT COUNT(*) FROM (SELECT 1 FROM chat_source AS more \
                                           WHERE more.chat_id = graph_edge.chat_id LIMIT 2)) > 1 AS \"merges!: bool\", \
                    (SELECT COUNT(*) FROM (SELECT 1 FROM chat_source AS more \
                                           WHERE more.source_chat_id = chat_source.source_chat_id LIMIT 2)) > 1 AS \"splits!: bool\" \
             FROM graph_edge_span \
             CROSS JOIN graph_edge ON graph_edge.id = graph_edge_span.id \
             CROSS JOIN chat_source ON chat_source.chat_id = graph_edge.chat_id AND chat_source.ordinal = graph_edge.ordinal \
             CROSS JOIN graph_node AS child ON child.chat_id = graph_edge.chat_id \
             CROSS JOIN graph_node AS source ON source.chat_id = chat_source.source_chat_id \
             CROSS JOIN chat AS child_chat ON child_chat.id = child.chat_id \
             CROSS JOIN chat AS source_chat ON source_chat.id = source.chat_id \
             WHERE graph_edge_span.world_low_min <= ?1 AND graph_edge_span.world_low_max >= ?1 \
               AND graph_edge_span.world_mid_min <= ?2 AND graph_edge_span.world_mid_max >= ?2 \
               AND graph_edge_span.world_high_min <= ?3 AND graph_edge_span.world_high_max >= ?3 \
               AND graph_edge_span.row_max >= ?4 AND graph_edge_span.row_min < ?5 \
               AND child.world_id = ?6 AND source.world_id = ?6 \
               AND child.row_no >= ?4 AND source.row_no < ?5 \
             ORDER BY graph_edge.chat_id, graph_edge.ordinal",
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
}
