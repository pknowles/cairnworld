//! The text of Developer Mode's chat graph: one row per GM chat, drawn like `git log --graph`.
//!
//! Chats arrive newest first, a page at a time. The renderer keeps a lane open for every source that
//! has not loaded yet, so a row is drawn the same however the graph was paged, and nothing about the
//! layout is stored on the server (design.md's "Developer navigation"). It is a library
//! (`sapling-renderdag`, Meta's Sapling `smartlog` renderer) because lane assignment is what it does.

use renderdag::{Ancestor, BoxDrawingRenderer, GraphRowRenderer, Renderer};

/// One drawn chat: its line with the graph in front of it, then any connector lines down to the next row.
#[derive(Clone, Debug, PartialEq)]
pub struct ChatGraphRow {
    pub chat_id: i64,
    text: String,
}

impl ChatGraphRow {
    /// The line that names the chat, with the graph columns in front of it.
    pub fn chat_line(&self) -> &str {
        self.text.lines().next().unwrap_or_default()
    }

    /// The lines after it, which join this chat to its sources and carry other lanes past it.
    pub fn connector_lines(&self) -> impl Iterator<Item = &str> {
        self.text.lines().skip(1)
    }
}

pub struct ChatGraphLayout {
    renderer: BoxDrawingRenderer<i64, GraphRowRenderer<i64>>,
}

impl Default for ChatGraphLayout {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatGraphLayout {
    pub fn new() -> Self {
        Self {
            renderer: GraphRowRenderer::new().output().build_box_drawing(),
        }
    }

    /// Draw the next chat, labelled `label`. Chats must be pushed newest first, every chat after the
    /// chats that continue it; its `sources` are the older chats it continues, in order.
    pub fn push(&mut self, chat_id: i64, sources: &[i64], label: String) -> ChatGraphRow {
        let sources = sources
            .iter()
            .map(|source| Ancestor::Parent(*source))
            .collect();
        // The last row of a graph with no lane left ends with a blank line; it carries nothing.
        let text = self
            .renderer
            .next_row(chat_id, sources, "o".into(), label)
            .trim_end()
            .to_string();
        ChatGraphRow { chat_id, text }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Newest first: 9 merges 7 and 8, which both split from 5; 6 is an independent head; 5 continues
    /// 3; 4 is a second root; 3 merges 1 and 2.
    const CHATS: &[(i64, &[i64])] = &[
        (9, &[7, 8]),
        (8, &[5]),
        (7, &[5]),
        (6, &[4]),
        (5, &[3]),
        (4, &[]),
        (3, &[1, 2]),
        (2, &[]),
        (1, &[]),
    ];

    /// Draw `CHATS` loading `page` chats at a time.
    fn drawn(page: usize) -> Vec<ChatGraphRow> {
        let mut layout = ChatGraphLayout::new();
        let mut rows = Vec::new();
        for loaded in CHATS.chunks(page) {
            for (id, sources) in loaded {
                rows.push(layout.push(*id, sources, format!("chat {id}")));
            }
        }
        rows
    }

    fn text(rows: &[ChatGraphRow]) -> String {
        rows.iter()
            .map(|row| {
                let mut lines = vec![row.chat_line()];
                lines.extend(row.connector_lines());
                lines.join("\n")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_split_a_merge_independent_heads_and_a_diamond_are_drawn_with_the_right_lanes() {
        // Written out by hand from the graph above, not taken from the renderer: each `o` is one
        // chat, `├─╮` a chat joining the lane of its second source, `├─╯` two lanes meeting at the
        // shared source, and a lone `│` a lane waiting for a source further down.
        let expected = "\
o    chat 9
├─╮
│ o  chat 8
│ │
o │  chat 7
├─╯
│ o  chat 6
│ │
o │  chat 5
│ │
│ o  chat 4
│
o    chat 3
├─╮
│ o  chat 2
│
o  chat 1";
        assert_eq!(text(&drawn(9)), expected);
    }

    #[test]
    fn the_graph_is_the_same_however_it_was_paged() {
        let whole = drawn(CHATS.len());
        for page in [1, 2, 3, 4] {
            assert_eq!(drawn(page), whole, "page size {page}");
        }
    }

    #[test]
    fn a_source_that_has_not_loaded_keeps_its_lane_open() {
        let mut layout = ChatGraphLayout::new();
        layout.push(9, &[7, 8], "chat 9".into());
        let row = layout.push(8, &[5], "chat 8".into());
        // 7 is still to come, so its lane runs down past chat 8 instead of ending.
        assert!(
            row.connector_lines().any(|line| line.starts_with('│')),
            "{row:?}"
        );
    }
}
