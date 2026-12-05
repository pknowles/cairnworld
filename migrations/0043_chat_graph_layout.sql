-- Where Developer Mode's chat graph draws each GM chat, fixed when the chat is made (design.md, "Developer
-- navigation"). Derived from `chat` and `chat_source`, which stay the only record of the graph: a row is one chat
-- per world, a column is a lane, and an edge's rail is the column its line runs down. Nothing here is ever moved.
CREATE TABLE graph_node (
    chat_id INTEGER PRIMARY KEY REFERENCES chat (id),
    world_id INTEGER NOT NULL REFERENCES world (id),
    row_no INTEGER NOT NULL,
    column_no INTEGER NOT NULL,
    UNIQUE (world_id, row_no)
);

-- The latest row each column of a world is used at, by a chat or by a rail: a rail from a source is clear when its
-- column is not used below the source's row.
CREATE TABLE graph_column (
    world_id INTEGER NOT NULL REFERENCES world (id),
    column_no INTEGER NOT NULL,
    last_row INTEGER NOT NULL,
    PRIMARY KEY (world_id, column_no)
) WITHOUT ROWID;

-- The rail of the edge from one source of a chat to the chat. `id` links the edge to its entry in the spatial index.
CREATE TABLE graph_edge (
    id INTEGER PRIMARY KEY,
    chat_id INTEGER NOT NULL,
    ordinal INTEGER NOT NULL,
    rail INTEGER NOT NULL,
    UNIQUE (chat_id, ordinal),
    FOREIGN KEY (chat_id, ordinal) REFERENCES chat_source (chat_id, ordinal)
);

-- The rows each edge spans, with its world, so the edges that cross a window of rows are found whether or not
-- either end is in it. A world id is 63 bits, which a 32-bit float cannot hold, so it is stored as three exact
-- parts: its low 24 bits, the next 24 and the top 15. The row range rounds outward, so a reader repeats the exact
-- tests on the stored rows.
CREATE VIRTUAL TABLE graph_edge_span USING rtree(
    id,
    world_low_min, world_low_max,
    world_mid_min, world_mid_max,
    world_high_min, world_high_max,
    row_min, row_max
);

CREATE TRIGGER graph_edge_span_insert AFTER INSERT ON graph_edge
BEGIN
    INSERT INTO graph_edge_span
    SELECT NEW.id,
           child.world_id & 16777215, child.world_id & 16777215,
           (child.world_id >> 24) & 16777215, (child.world_id >> 24) & 16777215,
           (child.world_id >> 48) & 65535, (child.world_id >> 48) & 65535,
           source.row_no, child.row_no
    FROM graph_node AS child
    JOIN chat_source ON chat_source.chat_id = NEW.chat_id AND chat_source.ordinal = NEW.ordinal
    JOIN graph_node AS source ON source.chat_id = chat_source.source_chat_id
    WHERE child.chat_id = NEW.chat_id;
END;

CREATE TRIGGER graph_edge_span_delete AFTER DELETE ON graph_edge
BEGIN
    DELETE FROM graph_edge_span WHERE id = OLD.id;
END;
