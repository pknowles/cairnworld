//! The drawing of Developer Mode's chat graph: one row per GM chat, laid out like `git log --graph`.
//!
//! Chats arrive newest first, a page at a time. The renderer keeps a lane open for every source that
//! has not loaded yet, so a row is drawn the same however the graph was paged, and nothing about the
//! layout is stored on the server (design.md's "Developer navigation"). Lane assignment is done by a
//! library (`sapling-renderdag`, Meta's Sapling `smartlog` renderer) because that is what it does.
//!
//! The library's text output is not used: its box-drawing glyphs can lose a line that its own lane data
//! keeps (a lane joined by a fork is drawn as if it stopped). This module reads the lane data itself
//! into a grid of [`Cell`]s, each saying which sides of its square a line leaves through, and the browser
//! draws the cells as SVG. The tests do not trust the drawing either: they follow the drawn lanes back
//! into edges (`trace`) and require exactly the chats' real sources, with no line left over.

use renderdag::{Ancestor, GraphRowRenderer, LinkLine, NodeLine, PadLine, Renderer};

/// One drawn chat: its graph lines and its label. A line is a row of cells, one per lane column.
#[derive(Clone, Debug, PartialEq)]
pub struct ChatGraphRow {
    pub chat_id: i64,
    pub label: String,
    /// The first line holds the chat's own node; an optional second joins it to its sources; the last
    /// carries the other lanes down to the next row.
    pub lines: Vec<Vec<Cell>>,
}

pub struct ChatGraphLayout {
    renderer: GraphRowRenderer<i64>,
}

impl Default for ChatGraphLayout {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatGraphLayout {
    pub fn new() -> Self {
        Self {
            renderer: GraphRowRenderer::new(),
        }
    }

    /// Draw the next chat, labelled `label`. Chats must be pushed newest first, every chat after the
    /// chats that continue it; its `sources` are the older chats it continues, in order.
    pub fn push(&mut self, chat_id: i64, sources: &[i64], label: String) -> ChatGraphRow {
        let sources = sources
            .iter()
            .map(|source| Ancestor::Parent(*source))
            .collect();
        let row = self
            .renderer
            .next_row(chat_id, sources, String::new(), String::new());
        let mut lines = vec![row.node_line.iter().map(Cell::of_node_line).collect()];
        if let Some(link) = &row.link_line {
            // The link line carries every lane down to the next row, so no pad line follows it.
            lines.push(link.iter().copied().map(Cell::of_link_line).collect());
        } else if row.pad_lines.iter().any(|pad| *pad != PadLine::Blank) {
            lines.push(row.pad_lines.iter().map(Cell::of_pad_line).collect());
        }
        ChatGraphRow {
            chat_id,
            label,
            lines,
        }
    }
}

/// The size of one cell in the drawing's own units; the browser scales it.
pub const CELL_WIDTH: u32 = 16;
pub const CELL_HEIGHT: u32 = 24;
/// How far a lane stops short of a line crossing it, either side of the crossing's centre.
const CROSSING_GAP: f64 = 3.0;

/// What one lane column of a line connects, as separate joins between the sides of its square. A cell
/// can hold several at once: a lane passing straight down with another chat's fork joining it is
/// `vertical` and `fork_right`, which are two lines that meet, not one line to every side.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cell {
    /// The chat itself. Its lines to the lanes above and below it are `stub_up` and `stub_down`.
    pub node: bool,
    pub stub_up: bool,
    pub stub_down: bool,
    /// A lane passing straight through, top to bottom.
    pub vertical: bool,
    /// A line passing straight through, left to right, over whatever else is in the cell.
    pub horizontal: bool,
    /// A chat to the left or right forks to a source whose lane runs down this column: side to bottom.
    pub fork_left: bool,
    pub fork_right: bool,
    /// A chat's lane from above runs to its sources to the left or right: top to side.
    pub merge_left: bool,
    pub merge_right: bool,
}

impl Cell {
    fn of_node_line(node_line: &NodeLine) -> Self {
        match node_line {
            NodeLine::Node => Self {
                node: true,
                ..Self::default()
            },
            NodeLine::Parent | NodeLine::Ancestor => Self::lane(),
            NodeLine::Blank => Self::default(),
        }
    }

    fn of_pad_line(pad_line: &PadLine) -> Self {
        match pad_line {
            PadLine::Parent | PadLine::Ancestor => Self::lane(),
            PadLine::Blank => Self::default(),
        }
    }

    /// A lane that continues through the column.
    fn lane() -> Self {
        Self {
            vertical: true,
            ..Self::default()
        }
    }

    /// The column of a link line, where a chat's lanes fork to its sources and merge with other lanes.
    fn of_link_line(flags: LinkLine) -> Self {
        Self {
            node: false,
            stub_up: false,
            stub_down: false,
            vertical: flags.intersects(LinkLine::VERTICAL),
            horizontal: flags.intersects(LinkLine::HORIZONTAL),
            fork_left: flags.intersects(LinkLine::LEFT_FORK),
            fork_right: flags.intersects(LinkLine::RIGHT_FORK),
            merge_left: flags.intersects(LinkLine::LEFT_MERGE),
            merge_right: flags.intersects(LinkLine::RIGHT_MERGE),
        }
    }

    /// The joins this cell holds, by name. The drawing writes them onto each cell, so a reader of the page
    /// can trace the lanes without trusting how the lines look.
    pub fn joins(&self) -> Vec<&'static str> {
        [
            ("vertical", self.vertical),
            ("horizontal", self.horizontal),
            ("fork_left", self.fork_left),
            ("fork_right", self.fork_right),
            ("merge_left", self.merge_left),
            ("merge_right", self.merge_right),
        ]
        .into_iter()
        .filter_map(|(name, present)| present.then_some(name))
        .collect()
    }

    /// The SVG path of this cell's lines, in a square [`CELL_WIDTH`] by [`CELL_HEIGHT`], one subpath per
    /// join. A fork or merge is a curve from the side to the bottom or from the top to the side, so a
    /// chat's line leaves its lane and arrives at the lane of its source in one smooth stroke. A node's
    /// short lines to the lanes above and below it are part of the path; its dot is drawn separately.
    pub fn svg_path(&self) -> String {
        let (w, h) = (CELL_WIDTH, CELL_HEIGHT);
        let (w, h) = (f64::from(w), f64::from(h));
        let (cx, cy) = (w / 2.0, h / 2.0);
        let mut path = String::new();
        let mut line = |segment: String| {
            if !path.is_empty() {
                path.push(' ');
            }
            path.push_str(&segment);
        };
        if self.stub_up {
            line(format!("M{cx} 0V{cy}"));
        }
        if self.stub_down {
            line(format!("M{cx} {cy}V{h}"));
        }
        if self.vertical && self.horizontal {
            // Another chat's line passes over this lane without joining it. The lane is broken around
            // the crossing, as Sapling's own drawing does, so the two do not look like a junction.
            line(format!("M{cx} 0V{}", cy - CROSSING_GAP));
            line(format!("M{cx} {}V{h}", cy + CROSSING_GAP));
        } else if self.vertical {
            line(format!("M{cx} 0V{h}"));
        }
        if self.horizontal {
            line(format!("M0 {cy}H{w}"));
        }
        if self.fork_left {
            line(format!("M0 {cy}Q{cx} {cy} {cx} {h}"));
        }
        if self.fork_right {
            line(format!("M{w} {cy}Q{cx} {cy} {cx} {h}"));
        }
        if self.merge_left {
            line(format!("M{cx} 0Q{cx} {cy} 0 {cy}"));
        }
        if self.merge_right {
            line(format!("M{cx} 0Q{cx} {cy} {w} {cy}"));
        }
        path
    }

    /// A line reaches the bottom of this cell.
    pub fn reaches_down(&self) -> bool {
        self.stub_down || self.vertical || self.fork_left || self.fork_right
    }

    /// A line reaches the top of this cell.
    pub fn reaches_up(&self) -> bool {
        self.stub_up || self.vertical || self.merge_left || self.merge_right
    }
}

/// The drawn rows as one grid of cells, a grid row per line of the drawing. Each node connects up where
/// a lane reaches it from the line above and down where a lane leaves it to the line below.
pub fn grid(rows: &[ChatGraphRow]) -> Vec<Vec<Cell>> {
    let mut cells: Vec<Vec<Cell>> = rows
        .iter()
        .flat_map(|row| row.lines.iter().cloned())
        .collect();
    let stubs: Vec<(usize, usize, bool, bool)> = cells
        .iter()
        .enumerate()
        .flat_map(|(y, line)| {
            let cells = &cells;
            line.iter()
                .enumerate()
                .filter(|(_, cell)| cell.node)
                .map(move |(x, _)| {
                    let above = y > 0 && cells[y - 1].get(x).is_some_and(Cell::reaches_down);
                    let below = cells
                        .get(y + 1)
                        .and_then(|line| line.get(x))
                        .is_some_and(Cell::reaches_up);
                    (y, x, above, below)
                })
        })
        .collect();
    for (y, x, above, below) in stubs {
        cells[y][x].stub_up = above;
        cells[y][x].stub_down = below;
    }
    cells
}

/// A group's container in the drawing: a bar down the lines from its newest chat to its oldest loaded
/// chat. A group persists while it has characters, so its chats can be separated by other groups' chats
/// and the bar still spans them; a name belongs to the group, shown once, not on every chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupBar {
    pub group: i64,
    pub from_line: usize,
    pub to_line: usize,
    /// Which side-by-side track the bar sits in. Bars whose lines overlap take different tracks; bars
    /// that do not overlap share one, which keeps the strip narrow.
    pub track: usize,
}

/// The containers of the groups whose chats are drawn: `chats` gives each chat's group and the line of its
/// node, in drawing order.
pub fn group_bars(chats: &[(i64, usize)]) -> Vec<GroupBar> {
    let mut spans: Vec<(i64, usize, usize)> = Vec::new();
    for &(group, line) in chats {
        match spans.iter_mut().find(|span| span.0 == group) {
            Some(span) => span.2 = span.2.max(line),
            None => spans.push((group, line, line)),
        }
    }
    spans.sort_by_key(|&(group, from, _)| (from, group));
    // The last line each track is occupied to.
    let mut occupied_to: Vec<usize> = Vec::new();
    spans
        .into_iter()
        .map(|(group, from_line, to_line)| {
            let track = occupied_to
                .iter()
                .position(|&end| end < from_line)
                .unwrap_or(occupied_to.len());
            if track == occupied_to.len() {
                occupied_to.push(to_line);
            } else {
                occupied_to[track] = to_line;
            }
            GroupBar {
                group,
                from_line,
                to_line,
                track,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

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

    /// Draw `chats` loading `page` of them at a time.
    fn drawn(chats: &[(i64, Vec<i64>)], page: usize) -> Vec<ChatGraphRow> {
        let mut layout = ChatGraphLayout::new();
        let mut rows = Vec::new();
        for loaded in chats.chunks(page) {
            for (id, sources) in loaded {
                rows.push(layout.push(*id, sources, format!("chat {id}")));
            }
        }
        rows
    }

    fn diamond() -> Vec<(i64, Vec<i64>)> {
        CHATS
            .iter()
            .map(|(id, sources)| (*id, sources.to_vec()))
            .collect()
    }

    /// The sides a cell's lines reach, for reading a drawing in a test.
    fn sides(cell: &Cell) -> (bool, bool, bool, bool) {
        (
            cell.reaches_up(),
            cell.reaches_down(),
            cell.horizontal || cell.fork_left || cell.merge_left,
            cell.horizontal || cell.fork_right || cell.merge_right,
        )
    }

    /// One character for a cell: box-drawing for its lines, `o` for a node. Several joins in one cell
    /// show as the character for the sides they reach together, which is why the tracer below reads the
    /// joins themselves.
    fn glyph(cell: &Cell) -> char {
        if cell.node {
            return 'o';
        }
        match sides(cell) {
            (false, false, false, false) => ' ',
            (true, true, false, false) => '│',
            (false, false, true, true) => '─',
            (true, true, false, true) => '├',
            (true, true, true, false) => '┤',
            (false, true, true, true) => '┬',
            (true, false, true, true) => '┴',
            (true, true, true, true) => '┼',
            (false, true, false, true) => '╭',
            (false, true, true, false) => '╮',
            (true, false, true, false) => '╯',
            (true, false, false, true) => '╰',
            _ => '?',
        }
    }

    /// The drawing as text, a lane column and a gap for each cell, as `git log --graph` does.
    fn text(rows: &[ChatGraphRow]) -> Vec<String> {
        grid(rows)
            .iter()
            .map(|line| {
                let text: String = line
                    .iter()
                    .flat_map(|cell| [glyph(cell), if sides(cell).3 { '─' } else { ' ' }])
                    .collect();
                text.trim_end().to_string()
            })
            .collect()
    }

    /// The drawing's lines with their numbers, for a failure message.
    fn numbered(rows: &[ChatGraphRow]) -> String {
        text(rows)
            .iter()
            .enumerate()
            .map(|(number, line)| format!("{number:3} {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Where the drawing's lanes lead, read back from the joins alone: for each chat, the chats its
    /// lanes reach going down. A lane that runs off the bottom of the loaded rows is `open`.
    struct Traced {
        sources: BTreeMap<i64, BTreeSet<i64>>,
        open_lanes: usize,
        /// Joins that are drawn but that no chat's lane uses: a line that belongs to no edge.
        unused: Vec<(usize, usize, &'static str)>,
    }

    /// How a line came into a cell.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    enum Entered {
        Top,
        Left,
        Right,
    }

    struct Walk<'a> {
        grid: &'a [Vec<Cell>],
        node_at: &'a BTreeMap<(usize, usize), i64>,
        reached: BTreeSet<i64>,
        open: usize,
        used: &'a mut BTreeSet<(usize, usize, &'static str)>,
        seen: BTreeSet<(usize, usize, Entered)>,
    }

    type Next = (&'static str, (usize, usize, Entered));

    impl Walk<'_> {
        /// Enter the cell at `y`, `x` and follow each join that continues from where the line came in,
        /// never upward.
        fn visit(&mut self, y: usize, x: usize, entered: Entered) -> Result<(), String> {
            let Some(cell) = self.grid.get(y).and_then(|line| line.get(x)).copied() else {
                // Off the bottom of the loaded rows: the lane waits for a source not loaded yet.
                if y >= self.grid.len() && entered == Entered::Top {
                    self.open += 1;
                    return Ok(());
                }
                return Err(format!("a lane left the drawing at line {y} column {x}"));
            };
            if !self.seen.insert((y, x, entered)) {
                return Ok(());
            }
            if cell.node {
                if entered != Entered::Top || !cell.stub_up {
                    return Err(format!(
                        "a lane reached the node at line {y} column {x} where it has no line"
                    ));
                }
                self.reached.insert(self.node_at[&(y, x)]);
                self.used.insert((y, x, "node"));
                return Ok(());
            }
            let next = Self::continues(&cell, y, x, entered);
            if next.is_empty() {
                return Err(format!(
                    "a lane ended at line {y} column {x}: it came in {entered:?} where nothing continues"
                ));
            }
            for (join, (to_y, to_x, how)) in next {
                self.used.insert((y, x, join));
                self.visit(to_y, to_x, how)?;
            }
            Ok(())
        }

        /// The joins of `cell` that carry a line that came in as `entered`, and where each goes next.
        fn continues(cell: &Cell, y: usize, x: usize, entered: Entered) -> Vec<Next> {
            let left = x.wrapping_sub(1);
            let mut next: Vec<Next> = Vec::new();
            match entered {
                Entered::Top => {
                    if cell.vertical {
                        next.push(("vertical", (y + 1, x, Entered::Top)));
                    }
                    if cell.merge_left {
                        next.push(("merge_left", (y, left, Entered::Right)));
                    }
                    if cell.merge_right {
                        next.push(("merge_right", (y, x + 1, Entered::Left)));
                    }
                }
                Entered::Left => {
                    if cell.horizontal {
                        next.push(("horizontal", (y, x + 1, Entered::Left)));
                    }
                    if cell.fork_left {
                        next.push(("fork_left", (y + 1, x, Entered::Top)));
                    }
                }
                Entered::Right => {
                    if cell.horizontal {
                        next.push(("horizontal", (y, left, Entered::Right)));
                    }
                    if cell.fork_right {
                        next.push(("fork_right", (y + 1, x, Entered::Top)));
                    }
                }
            }
            next
        }
    }

    fn trace(rows: &[ChatGraphRow]) -> Result<Traced, String> {
        let grid = grid(rows);
        let mut node_at = BTreeMap::new();
        let mut y = 0;
        for row in rows {
            let x = grid[y].iter().position(|cell| cell.node);
            node_at.insert(
                (
                    y,
                    x.ok_or_else(|| format!("chat {} has no node", row.chat_id))?,
                ),
                row.chat_id,
            );
            y += row.lines.len();
        }
        let mut sources = BTreeMap::new();
        let mut open_lanes = 0;
        let mut used = BTreeSet::new();
        for (&(y, x), &chat) in &node_at {
            let mut walk = Walk {
                grid: &grid,
                node_at: &node_at,
                reached: BTreeSet::new(),
                open: 0,
                used: &mut used,
                seen: BTreeSet::new(),
            };
            if grid[y][x].stub_down {
                walk.visit(y + 1, x, Entered::Top)?;
            }
            sources.insert(chat, walk.reached);
            open_lanes += walk.open;
        }
        let mut unused = Vec::new();
        for (y, line) in grid.iter().enumerate() {
            for (x, cell) in line.iter().enumerate() {
                for join in cell.joins() {
                    if !used.contains(&(y, x, join)) {
                        unused.push((y, x, join));
                    }
                }
            }
        }
        Ok(Traced {
            sources,
            open_lanes,
            unused,
        })
    }

    /// Each loaded chat's sources that are also loaded.
    fn expected(chats: &[(i64, Vec<i64>)], loaded: usize) -> BTreeMap<i64, BTreeSet<i64>> {
        let ids: BTreeSet<i64> = chats[..loaded].iter().map(|(id, _)| *id).collect();
        chats[..loaded]
            .iter()
            .map(|(id, sources)| {
                (
                    *id,
                    sources
                        .iter()
                        .copied()
                        .filter(|source| ids.contains(source))
                        .collect(),
                )
            })
            .collect()
    }

    #[test]
    fn a_split_a_merge_independent_heads_and_a_diamond_are_drawn_with_the_right_lanes() {
        // Written out by hand from the graph above, not taken from the renderer: each `o` is one
        // chat, `├─╮` a chat joining the lane of its second source, `├─╯` two lanes meeting at the
        // shared source, and a lone `│` a lane waiting for a source further down.
        let expected = "\
o
├─╮
│ o
│ │
o │
├─╯
│ o
│ │
o │
│ │
│ o
│
o
├─╮
│ o
│
o";
        assert_eq!(text(&drawn(&diamond(), 9)).join("\n"), expected);
    }

    #[test]
    fn a_chat_that_continues_a_lane_already_running_draws_a_join_not_a_stop() {
        // The library's own text output draws chat 3 here as `╭─┤`, a lane that stops. Its lane data
        // keeps the vertical, which is drawn: `├─┤`.
        let chats = vec![(4, vec![1]), (3, vec![1, 2]), (2, vec![1]), (1, vec![])];
        assert_eq!(
            text(&drawn(&chats, 4)).join("\n"),
            "\
o
│
│ o
├─┤
│ o
├─╯
o"
        );
    }

    #[test]
    fn the_graph_is_the_same_however_it_was_paged() {
        let whole = drawn(&diamond(), CHATS.len());
        for page in [1, 2, 3, 4] {
            assert_eq!(drawn(&diamond(), page), whole, "page size {page}");
        }
    }

    #[test]
    fn a_cell_with_a_lane_and_a_fork_draws_both_lines() {
        let cell = Cell {
            vertical: true,
            fork_right: true,
            ..Cell::default()
        };
        assert_eq!(cell.joins(), vec!["vertical", "fork_right"]);
        assert_eq!(cell.svg_path(), "M8 0V24 M16 12Q8 12 8 24");
    }

    #[test]
    fn a_group_container_spans_its_chats_across_other_groups_chats() {
        // Groups 1 and 2 are interleaved: group 1's chats are on lines 0 and 4, group 2's on line 2.
        // Group 3 comes later, after group 1's bar has ended, so it can use group 1's track.
        let bars = group_bars(&[(1, 0), (2, 2), (1, 4), (3, 6), (4, 8), (3, 9)]);
        let bar = |group| *bars.iter().find(|bar| bar.group == group).unwrap();
        assert_eq!((bar(1).from_line, bar(1).to_line, bar(1).track), (0, 4, 0));
        assert_eq!(
            (bar(2).from_line, bar(2).to_line, bar(2).track),
            (2, 2, 1),
            "overlaps group 1, so a second track"
        );
        assert_eq!(
            (bar(3).from_line, bar(3).to_line, bar(3).track),
            (6, 9, 0),
            "starts after group 1's bar ended"
        );
        assert_eq!(
            (bar(4).from_line, bar(4).to_line, bar(4).track),
            (8, 8, 1),
            "inside group 3's span, so not its track"
        );
        assert_eq!(
            bars.len(),
            4,
            "one bar for each group, however many chats it has"
        );
    }

    #[test]
    fn a_group_with_one_chat_still_has_a_container() {
        assert_eq!(
            group_bars(&[(7, 3)]),
            vec![GroupBar {
                group: 7,
                from_line: 3,
                to_line: 3,
                track: 0
            }]
        );
    }

    #[test]
    fn a_line_passing_over_a_lane_breaks_the_lane_instead_of_looking_like_a_junction() {
        // Both lines are present, but they are two edges: the lane has a gap where the other crosses.
        let crossing = Cell {
            vertical: true,
            horizontal: true,
            ..Cell::default()
        };
        assert_eq!(crossing.svg_path(), "M8 0V9 M8 15V24 M0 12H16");
        // A lane that a fork joins is one connected shape, with no gap.
        let junction = Cell {
            vertical: true,
            fork_right: true,
            ..Cell::default()
        };
        assert!(junction.svg_path().starts_with("M8 0V24"));
    }

    #[test]
    fn a_crossing_occurs_in_graphs_whose_lanes_the_tracer_follows() {
        // The tracer keeps a crossing's two lines apart; this checks that the random graphs really
        // contain crossings, so the gap above is exercised by drawings and not only by a hand-made cell.
        let crossings = (1..=60u64)
            .flat_map(|seed| grid(&drawn(&random_dag(seed, 45), 45)))
            .flatten()
            .filter(|cell| cell.vertical && cell.horizontal)
            .count();
        assert!(crossings > 0, "no random graph drew a crossing");
    }

    #[test]
    fn a_source_that_has_not_loaded_keeps_its_lane_open() {
        let mut layout = ChatGraphLayout::new();
        layout.push(9, &[7, 8], "chat 9".into());
        let row = layout.push(8, &[5], "chat 8".into());
        // 7 is still to come, so its lane runs down past chat 8 instead of ending.
        assert!(
            row.lines
                .last()
                .is_some_and(|line| line.first().is_some_and(|cell| cell.vertical)),
            "{row:?}"
        );
    }

    #[test]
    fn the_lanes_of_the_diamond_lead_exactly_to_each_chats_sources() {
        let traced = trace(&drawn(&diamond(), 9)).unwrap();
        assert_eq!(traced.sources, expected(&diamond(), 9));
        assert_eq!(traced.open_lanes, 0);
        assert_eq!(
            traced.unused,
            vec![],
            "every line drawn belongs to a real edge"
        );
    }

    /// A reproducible pseudo-random DAG of `count` chats, newest first, each continuing up to three
    /// older ones, mostly recent: splits, merges, independent heads and several roots all occur.
    fn random_dag(seed: u64, count: usize) -> Vec<(i64, Vec<i64>)> {
        let mut state = seed;
        let mut next = move |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound.max(1)
        };
        let mut oldest_first: Vec<(i64, Vec<i64>)> = Vec::new();
        for id in 1..=count as i64 {
            let mut sources = BTreeSet::new();
            let wanted = match next(10) {
                0..=2 => 0,
                3..=7 => 1,
                8 => 2,
                _ => 3,
            };
            for _ in 0..wanted.min(oldest_first.len()) {
                // Mostly one of the last few chats, sometimes any older one.
                let back = if next(4) == 0 {
                    next(oldest_first.len() as u64)
                } else {
                    next(5.min(oldest_first.len() as u64))
                };
                sources.insert(oldest_first[oldest_first.len() - 1 - back as usize].0);
            }
            oldest_first.push((id, sources.into_iter().collect()));
        }
        oldest_first.reverse();
        oldest_first
    }

    #[test]
    fn random_graphs_are_drawn_with_exactly_their_edges_at_every_page_size() {
        for seed in 1..=60u64 {
            let chats = random_dag(seed, 45);
            let whole = drawn(&chats, chats.len());
            let traced = trace(&whole)
                .unwrap_or_else(|error| panic!("seed {seed}: {error}\n{}", numbered(&whole)));
            assert_eq!(
                traced.sources,
                expected(&chats, chats.len()),
                "seed {seed}\n{}",
                numbered(&whole)
            );
            assert_eq!(traced.open_lanes, 0, "seed {seed}");
            assert_eq!(
                traced.unused,
                vec![],
                "seed {seed}: a line that belongs to no edge\n{}",
                numbered(&whole)
            );
            for page in [1, 7, 20] {
                assert_eq!(drawn(&chats, page), whole, "seed {seed}, page size {page}");
            }
        }
    }

    #[test]
    fn a_partly_loaded_graph_draws_open_lanes_for_the_sources_still_to_come() {
        for seed in 1..=30u64 {
            let chats = random_dag(seed, 45);
            let loaded = 25;
            let rows = drawn(&chats[..loaded], loaded);
            let traced = trace(&rows)
                .unwrap_or_else(|error| panic!("seed {seed}: {error}\n{}", numbered(&rows)));
            assert_eq!(traced.sources, expected(&chats, loaded), "seed {seed}");
            let ids: BTreeSet<i64> = chats[..loaded].iter().map(|(id, _)| *id).collect();
            let waiting: BTreeSet<i64> = chats[..loaded]
                .iter()
                .flat_map(|(_, sources)| sources.iter().copied())
                .filter(|source| !ids.contains(source))
                .collect();
            assert!(
                traced.open_lanes >= waiting.len(),
                "seed {seed}: {} open for {waiting:?}",
                traced.open_lanes
            );
            assert_eq!(traced.unused, vec![], "seed {seed}");
        }
    }
}
