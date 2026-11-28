-- Every edge that crosses a window of a world's chat graph, found through the spatial index whether or not either
-- end is in the window. CROSS JOIN keeps the order written: the spatial index first, then each edge's records by
-- key, so no chat table is ever scanned to find the edges. The world is three exact parts in the index (?1 to ?3):
-- a 63-bit id does not fit one float. ?4 and ?5 are the window's first row and the row after its last, ?6 the world.
SELECT graph_edge.chat_id, graph_edge.ordinal, graph_edge.rail,
       chat_source.source_chat_id,
       source.row_no AS source_row, source.column_no AS source_column,
       child.row_no AS chat_row, child.column_no AS chat_column,
       source_chat.interaction_group_id AS "source_group!: i64",
       child_chat.interaction_group_id AS "chat_group!: i64",
       (SELECT COUNT(*) FROM (SELECT 1 FROM chat_source AS more
                              WHERE more.chat_id = graph_edge.chat_id LIMIT 2)) > 1 AS "merges!: bool",
       (SELECT COUNT(*) FROM (SELECT 1 FROM chat_source AS more
                              WHERE more.source_chat_id = chat_source.source_chat_id LIMIT 2)) > 1 AS "splits!: bool"
FROM graph_edge_span
CROSS JOIN graph_edge ON graph_edge.id = graph_edge_span.id
CROSS JOIN chat_source ON chat_source.chat_id = graph_edge.chat_id AND chat_source.ordinal = graph_edge.ordinal
CROSS JOIN graph_node AS child ON child.chat_id = graph_edge.chat_id
CROSS JOIN graph_node AS source ON source.chat_id = chat_source.source_chat_id
CROSS JOIN chat AS child_chat ON child_chat.id = child.chat_id
CROSS JOIN chat AS source_chat ON source_chat.id = source.chat_id
WHERE graph_edge_span.world_low_min <= ?1 AND graph_edge_span.world_low_max >= ?1
  AND graph_edge_span.world_mid_min <= ?2 AND graph_edge_span.world_mid_max >= ?2
  AND graph_edge_span.world_high_min <= ?3 AND graph_edge_span.world_high_max >= ?3
  AND graph_edge_span.row_max >= ?4 AND graph_edge_span.row_min < ?5
  AND child.world_id = ?6 AND source.world_id = ?6
  AND child.row_no >= ?4 AND source.row_no < ?5
ORDER BY graph_edge.chat_id, graph_edge.ordinal
