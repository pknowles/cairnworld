//! Where Developer Mode's chat graph puts each chat, fixed when the chat is made (design.md's "Developer
//! navigation"). A chat takes the next row, one row per chat, oldest at row 0, and a column chosen from what the
//! older rows already use, so adding a chat never moves another. Every edge from a source to the chat runs down a
//! rail, a column that nothing else uses between the source's row and the chat's row. Only the plain data lives
//! here: the database keeps the result and the browser draws it.

use std::collections::HashMap;

use crate::inspection::{ChatGraphWindow, WindowChat};

/// Where a source chat is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spot {
    pub row: i64,
    pub column: usize,
}

/// Where a new chat goes and the rail of the edge from each of its sources, in the sources' order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub column: usize,
    pub rails: Vec<usize>,
}

/// Put the chat at `row`, which is below every row in use, given its `sources` in order. `last_rows[c]` is the
/// latest row column `c` is used at and is updated; a column no rail needs is not added. An edge ends on the new,
/// last row, so a rail from a source at row `s` is clear exactly when its column is not used below `s`.
///
/// The first source's rail is the chat's own column. Each rail prefers its source's own column, then the leftmost
/// clear one, and a new column if none is clear. A chat with no source takes column 0.
pub fn place(last_rows: &mut Vec<i64>, row: i64, sources: &[Spot]) -> Placement {
    let mut rails = Vec::with_capacity(sources.len());
    for source in sources {
        let clear = |column: usize, last_rows: &[i64]| last_rows[column] <= source.row;
        let rail = if source.column < last_rows.len() && clear(source.column, last_rows) {
            source.column
        } else if let Some(free) = (0..last_rows.len()).find(|&column| clear(column, last_rows)) {
            free
        } else {
            last_rows.push(row);
            last_rows.len() - 1
        };
        last_rows[rail] = row;
        rails.push(rail);
    }
    let column = rails.first().copied().unwrap_or_else(|| {
        if last_rows.is_empty() {
            last_rows.push(row);
        }
        last_rows[0] = row;
        0
    });
    Placement { column, rails }
}

/// [`place`] for the common case, which needs only a few columns: every rail is its source's own column, and a chat
/// with no source takes column 0. `known` holds the latest used row of the columns the answer can need, which are
/// the sources' columns and column 0, and nothing else; a column that is not in it does not exist. Returns the
/// placement exactly as `place` would, with `known` updated, or `None`, leaving `known` as it was, when the rule
/// would look at any other column: the caller then has to read every column and call `place`.
pub fn place_in_own_columns(
    known: &mut HashMap<usize, i64>,
    row: i64,
    sources: &[Spot],
) -> Option<Placement> {
    // Only the columns this chat uses change, so only they are held apart until the answer is known.
    let mut changed: HashMap<usize, i64> = HashMap::new();
    let mut rails = Vec::with_capacity(sources.len());
    for source in sources {
        let last = changed
            .get(&source.column)
            .or_else(|| known.get(&source.column));
        if last.is_none_or(|&last| last > source.row) {
            return None;
        }
        changed.insert(source.column, row);
        rails.push(source.column);
    }
    let column = rails.first().copied().unwrap_or(0);
    if sources.is_empty() {
        changed.insert(0, row);
    }
    known.extend(changed);
    Some(Placement { column, rails })
}

/// A point of an edge's route, in columns across and rows down; a chat's dot is at its row and column.
pub type Point = (f64, f64);

/// The route of an edge from `source` down `rail` to `chat`: out of the source a quarter row, across to the
/// rail, down it to a quarter row above the chat, then across into the chat. Pieces of no length are dropped
/// and so are corners on a straight run, so an edge in one column is a straight line.
pub fn route(source: Spot, rail: usize, chat: Spot) -> Vec<Point> {
    let (source_row, chat_row) = (source.row as f64, chat.row as f64);
    let corners = [
        (source.column as f64, source_row),
        (source.column as f64, source_row + 0.25),
        (rail as f64, source_row + 0.25),
        (rail as f64, chat_row - 0.25),
        (chat.column as f64, chat_row - 0.25),
        (chat.column as f64, chat_row),
    ];
    let mut route: Vec<Point> = Vec::new();
    for corner in corners {
        if route.last() == Some(&corner) {
            continue;
        }
        while route.len() >= 2 {
            let (a, b) = (route[route.len() - 2], route[route.len() - 1]);
            let straight = (a.0 == b.0 && b.0 == corner.0) || (a.1 == b.1 && b.1 == corner.1);
            if !straight {
                break;
            }
            route.pop();
        }
        route.push(corner);
    }
    route
}

/// How far apart columns and rows are drawn, in SVG units: sixteen to the `rem`.
pub const CELL_WIDTH: f64 = 16.0;
pub const CELL_HEIGHT: f64 = 24.0;
/// How far a junction port reaches along its line, where a horizontal piece meets a vertical one.
const PORT_LENGTH: f64 = 4.0;

/// Where a chat's dot is drawn, the middle of its cell.
pub fn dot_position(row: i64, column: i64) -> (f64, f64) {
    (
        column as f64 * CELL_WIDTH + CELL_WIDTH / 2.0,
        (row as f64 + 0.5) * CELL_HEIGHT,
    )
}

/// Which layer of the drawing a stroke is in. They are painted in this order: the vertical lines, then the
/// horizontal lines over halos of the background colour, so a line crossing another leaves a gap, then the ports
/// that restore a real junction the halo would cut, then the dots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    Vertical,
    Horizontal,
    Port,
}

/// One straight piece of an edge's line, as an SVG path.
#[derive(Clone, Debug, PartialEq)]
pub struct Stroke {
    pub layer: Layer,
    /// Identifies the piece, with the group it is drawn in, for as long as both stay as they are, so a page draws
    /// only the pieces that are new or changed, and a line whose group changed is drawn again in the new colour.
    pub key: String,
    pub path: String,
    pub group_id: i64,
}

/// The corners of the edge's route in SVG units.
fn pixel_route(source: Spot, rail: usize, chat: Spot) -> Vec<(f64, f64)> {
    route(source, rail, chat)
        .into_iter()
        .map(|(column, row)| {
            (
                column * CELL_WIDTH + CELL_WIDTH / 2.0,
                (row + 0.5) * CELL_HEIGHT,
            )
        })
        .collect()
}

/// The ports of the horizontal piece between corners `index` and `index + 1`: at each end, a short piece of the
/// vertical line that joins it, if one does, so the halo of the horizontal piece does not cut the junction. The
/// number says which end.
fn ports_of(points: &[(f64, f64)], index: usize) -> Vec<(usize, String)> {
    [(0, index.checked_sub(1)), (1, Some(index + 2))]
        .into_iter()
        .filter_map(|(end, neighbour)| {
            let corner = points[index + end];
            let neighbour = points.get(neighbour?)?;
            let toward = if neighbour.1 > corner.1 {
                PORT_LENGTH
            } else {
                -PORT_LENGTH
            };
            (neighbour.0 == corner.0).then(|| {
                (
                    end,
                    format!("M{} {}V{}", corner.0, corner.1, corner.1 + toward),
                )
            })
        })
        .collect()
}

/// The pieces of the edge from `source` down `rail` to `chat`, each with the group its line is drawn in. Positions
/// are in the world's own rows, not the window's, so a piece does not change when the window moves.
pub fn strokes(
    chat_id: i64,
    ordinal: i64,
    group_id: i64,
    source: Spot,
    rail: usize,
    chat: Spot,
) -> Vec<Stroke> {
    let points = pixel_route(source, rail, chat);
    let mut strokes = Vec::new();
    let mut piece = |layer: Layer, name: String, path: String| {
        strokes.push(Stroke {
            layer,
            key: format!("{chat_id}-{ordinal}-{name}-{group_id}"),
            path,
            group_id,
        });
    };
    for (index, pair) in points.windows(2).enumerate() {
        let ((x1, y1), (x2, y2)) = (pair[0], pair[1]);
        if x1 == x2 {
            piece(
                Layer::Vertical,
                format!("v{index}"),
                format!("M{x1} {y1}V{y2}"),
            );
            continue;
        }
        piece(
            Layer::Horizontal,
            format!("h{index}"),
            format!("M{x1} {y1}H{x2}"),
        );
        for (end, path) in ports_of(&points, index) {
            piece(Layer::Port, format!("p{index}{end}"), path);
        }
    }
    strokes
}

/// A chat's dot, in the world's own coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct Dot {
    pub chat_id: i64,
    pub x: f64,
    pub y: f64,
}

/// Everything the view draws for one window, in the world's own coordinates and with a key for each piece, so
/// moving the window keeps what is still in it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Drawing {
    /// The window's rows, as the part of the world's drawing to show.
    pub first_row: i64,
    pub end_row: i64,
    /// The world's width in columns, so the drawing keeps its width however much of it is in the window.
    pub width: i64,
    pub chats: Vec<WindowChat>,
    pub dots: Vec<Dot>,
    pub verticals: Vec<Stroke>,
    pub horizontals: Vec<Stroke>,
    pub ports: Vec<Stroke>,
}

impl Drawing {
    pub fn of(window: &ChatGraphWindow) -> Self {
        let mut drawing = Self {
            first_row: window.first_row,
            end_row: window.end_row,
            width: window.width,
            chats: window.chats.clone(),
            dots: window
                .chats
                .iter()
                .map(|chat| {
                    let (x, y) = dot_position(chat.row, chat.column);
                    Dot {
                        chat_id: chat.chat_id,
                        x,
                        y,
                    }
                })
                .collect(),
            ..Self::default()
        };
        for edge in &window.edges {
            let spot = |row: i64, column: i64| Spot {
                row,
                column: usize::try_from(column).expect("a graph column is not negative"),
            };
            let pieces = strokes(
                edge.chat_id,
                edge.ordinal,
                edge.group_id,
                spot(edge.source_row, edge.source_column),
                usize::try_from(edge.rail).expect("a graph column is not negative"),
                spot(edge.chat_row, edge.chat_column),
            );
            for piece in pieces {
                match piece.layer {
                    Layer::Vertical => drawing.verticals.push(piece),
                    Layer::Horizontal => drawing.horizontals.push(piece),
                    Layer::Port => drawing.ports.push(piece),
                }
            }
        }
        drawing
    }

    /// The SVG view box of the window: the world's rows from the first to the end, at the world's width.
    pub fn view_box(&self) -> String {
        format!(
            "0 {} {} {}",
            self.first_row as f64 * CELL_HEIGHT,
            self.width.max(1) as f64 * CELL_WIDTH,
            (self.end_row - self.first_row) as f64 * CELL_HEIGHT
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A graph placed in order: each chat's row, column, and the (source index, rail) of each edge.
    struct Placed {
        spots: Vec<Spot>,
        edges: Vec<(usize, usize, usize)>,
        width: usize,
    }

    fn build(chats: &[Vec<usize>]) -> Placed {
        let mut last_rows = Vec::new();
        let mut spots: Vec<Spot> = Vec::new();
        let mut edges = Vec::new();
        for (row, sources) in chats.iter().enumerate() {
            let at: Vec<Spot> = sources.iter().map(|&source| spots[source]).collect();
            let placement = place(&mut last_rows, row as i64, &at);
            for (source, rail) in sources.iter().zip(&placement.rails) {
                edges.push((*source, row, *rail));
            }
            spots.push(Spot {
                row: row as i64,
                column: placement.column,
            });
        }
        Placed {
            spots,
            edges,
            width: last_rows.len(),
        }
    }

    /// Checks a placement against the drawing rules without using `place`'s own bookkeeping: no rail runs
    /// through a chat's dot, no two rails share a stretch of a column, and each route joins its two chats.
    fn check(placed: &Placed) {
        let mut runs: Vec<(usize, i64, i64, usize)> = Vec::new();
        for (index, &(source, chat, rail)) in placed.edges.iter().enumerate() {
            let (from, to) = (placed.spots[source], placed.spots[chat]);
            let path = route(from, rail, to);
            assert_eq!(path.first(), Some(&(from.column as f64, from.row as f64)));
            assert_eq!(path.last(), Some(&(to.column as f64, to.row as f64)));
            for pair in path.windows(2) {
                assert!(
                    pair[0].0 == pair[1].0 || pair[0].1 == pair[1].1,
                    "only straight pieces"
                );
            }
            // The rail between the source's row and the chat's row: rows strictly between hold no dot of its column.
            for between in (from.row + 1)..to.row {
                let dot = placed.spots[between as usize];
                assert_ne!(
                    dot.column, rail,
                    "a rail passes through the dot of chat at row {between}"
                );
            }
            // However long, a connection adds at most this many pieces to a drawing: five straight pieces, and a port
            // where each end of a horizontal one joins a vertical one.
            let pieces = strokes(1, 0, 1, from, rail, to).len();
            assert!(pieces <= 9, "an edge is drawn with {pieces} pieces");
            runs.push((rail, from.row, to.row, index));
        }
        for (i, a) in runs.iter().enumerate() {
            for b in &runs[i + 1..] {
                if a.0 == b.0 {
                    let overlap = a.1.max(b.1) < a.2.min(b.2);
                    assert!(
                        !overlap,
                        "two rails share a stretch of column {}: {a:?} {b:?}",
                        a.0
                    );
                }
            }
        }
    }

    #[test]
    fn a_chain_stays_in_one_column() {
        let chats: Vec<Vec<usize>> = (0..50)
            .map(|i| if i == 0 { vec![] } else { vec![i - 1] })
            .collect();
        let placed = build(&chats);
        assert_eq!(placed.width, 1);
        assert!(placed.spots.iter().all(|spot| spot.column == 0));
        check(&placed);
    }

    #[test]
    fn a_split_takes_a_second_column_and_a_merge_gives_it_back() {
        // 0 splits into 1 and 2, which merge in 3, which then continues alone for ever.
        let mut chats = vec![vec![], vec![0], vec![0], vec![1, 2]];
        chats.extend((4..40).map(|i| vec![i - 1]));
        let placed = build(&chats);
        check(&placed);
        assert_eq!(placed.width, 2);
        assert_eq!(
            placed.spots[1].column, 0,
            "the first child continues the source's column"
        );
        assert_eq!(placed.spots[2].column, 1);
        assert_eq!(placed.spots[3].column, 0);
        assert!(placed.spots[4..].iter().all(|spot| spot.column == 0));
    }

    #[test]
    fn repeated_diamonds_reuse_two_columns() {
        let mut chats = vec![vec![]];
        for _ in 0..200 {
            let join = chats.len() + 2;
            let top = chats.len() - 1;
            chats.push(vec![top]);
            chats.push(vec![top]);
            chats.push(vec![join - 2, join - 1]);
        }
        let placed = build(&chats);
        check(&placed);
        assert_eq!(placed.width, 2);
    }

    #[test]
    fn a_merge_of_sixteen_uses_sixteen_columns() {
        let mut chats: Vec<Vec<usize>> = (0..16).map(|_| vec![]).collect();
        chats.push((0..16).collect());
        let placed = build(&chats);
        check(&placed);
        assert!(placed.width >= 16);
    }

    #[test]
    fn a_late_child_of_an_ancient_chat_takes_a_clear_column_and_moves_nothing() {
        let mut chats: Vec<Vec<usize>> = vec![vec![]];
        chats.extend((1..100).map(|i| vec![i - 1]));
        let before = build(&chats);
        chats.push(vec![0]);
        let after = build(&chats);
        check(&after);
        assert_eq!(
            &after.spots[..100],
            &before.spots[..],
            "no earlier chat moved"
        );
        assert_eq!(
            after.spots[100].column, 1,
            "its own column is used further down, so it takes the next"
        );
    }

    #[test]
    fn random_graphs_follow_the_drawing_rules_and_adding_chats_moves_nothing() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        let mut chats: Vec<Vec<usize>> = Vec::new();
        for row in 0..600 {
            let count = if row == 0 {
                0
            } else {
                [0, 1, 1, 1, 1, 2, 2, 3][next(8)].min(row)
            };
            let mut sources: Vec<usize> = Vec::new();
            while sources.len() < count {
                // Mostly recent chats, sometimes ancient ones.
                let source = if next(4) == 0 {
                    next(row)
                } else {
                    row - 1 - next(row.min(8))
                };
                if !sources.contains(&source) {
                    sources.push(source);
                }
            }
            chats.push(sources);
        }
        let full = build(&chats);
        check(&full);
        for length in [1, 17, 300] {
            let prefix = build(&chats[..length]);
            assert_eq!(
                &full.spots[..length],
                &prefix.spots[..],
                "a prefix is placed as the whole graph places it"
            );
        }
    }

    #[test]
    fn routes_leave_down_cross_over_and_come_in_from_above() {
        let source = Spot { row: 2, column: 0 };
        let chat = Spot { row: 9, column: 1 };
        assert_eq!(
            route(source, 1, chat),
            vec![(0.0, 2.0), (0.0, 2.25), (1.0, 2.25), (1.0, 9.0)]
        );
        assert_eq!(
            route(source, 0, chat),
            vec![(0.0, 2.0), (0.0, 8.75), (1.0, 8.75), (1.0, 9.0)]
        );
        assert_eq!(
            route(source, 0, Spot { row: 9, column: 0 }),
            vec![(0.0, 2.0), (0.0, 9.0)]
        );
    }

    #[test]
    fn an_edge_in_one_column_is_one_vertical_line_between_the_two_dots() {
        let pieces = strokes(
            9,
            0,
            3,
            Spot { row: 2, column: 1 },
            1,
            Spot { row: 6, column: 1 },
        );
        assert_eq!(pieces.len(), 1);
        let (x, top) = dot_position(2, 1);
        let (_, bottom) = dot_position(6, 1);
        assert_eq!(
            (pieces[0].layer, pieces[0].path.clone()),
            (Layer::Vertical, format!("M{x} {top}V{bottom}"))
        );
        assert_eq!(pieces[0].key, "9-0-v0-3");
    }

    #[test]
    fn a_fork_is_two_vertical_lines_and_a_horizontal_one_with_a_port_where_each_vertical_joins_it()
    {
        let pieces = strokes(
            9,
            1,
            3,
            Spot { row: 2, column: 0 },
            1,
            Spot { row: 9, column: 1 },
        );
        let layers: Vec<Layer> = pieces.iter().map(|piece| piece.layer).collect();
        assert_eq!(
            layers,
            [
                Layer::Vertical,
                Layer::Horizontal,
                Layer::Port,
                Layer::Port,
                Layer::Vertical
            ]
        );
        // The line is drawn without a gap: each piece starts where the one before ended.
        let (x0, y0) = dot_position(2, 0);
        let (x1, y9) = dot_position(9, 1);
        assert_eq!(
            pieces[0].path,
            format!("M{x0} {y0}V{}", y0 + CELL_HEIGHT / 4.0)
        );
        assert_eq!(
            pieces[1].path,
            format!("M{x0} {}H{x1}", y0 + CELL_HEIGHT / 4.0)
        );
        assert_eq!(
            pieces[4].path,
            format!("M{x1} {}V{y9}", y0 + CELL_HEIGHT / 4.0)
        );
        assert!(pieces.iter().all(|piece| piece.group_id == 3));
        let keys: std::collections::HashSet<&String> =
            pieces.iter().map(|piece| &piece.key).collect();
        assert_eq!(keys.len(), pieces.len(), "every piece has its own key");
    }

    #[test]
    fn pieces_do_not_depend_on_where_the_window_is() {
        // Positions are the world's own: the same edge always gives the same pieces.
        let edge = || {
            strokes(
                5,
                0,
                1,
                Spot {
                    row: 1_000_000,
                    column: 2,
                },
                3,
                Spot {
                    row: 1_000_040,
                    column: 3,
                },
            )
        };
        assert_eq!(edge(), edge());
        assert!(edge()[0].path.contains("24000"), "{:?}", edge()[0].path);
    }

    #[test]
    fn a_window_is_drawn_from_its_chats_and_every_edge_across_it() {
        use crate::inspection::{Participants, WindowEdge};
        let chat = |chat_id: i64, row: i64, column: i64| WindowChat {
            chat_id,
            row,
            column,
            interaction_group_id: 1,
            interaction_group_name: "g".into(),
            current: false,
            participants: Participants::default(),
        };
        let window = ChatGraphWindow {
            first_row: 10,
            end_row: 12,
            latest_row: Some(500),
            width: 2,
            missing_chat: None,
            chats: vec![chat(110, 10, 0), chat(111, 11, 0)],
            edges: vec![
                // Between the two chats of the window.
                WindowEdge {
                    chat_id: 111,
                    ordinal: 0,
                    source_chat_id: 110,
                    source_row: 10,
                    source_column: 0,
                    chat_row: 11,
                    chat_column: 0,
                    rail: 0,
                    group_id: 1,
                },
                // From far below to far above: neither end is in the window.
                WindowEdge {
                    chat_id: 400,
                    ordinal: 0,
                    source_chat_id: 5,
                    source_row: 1,
                    source_column: 0,
                    chat_row: 400,
                    chat_column: 1,
                    rail: 1,
                    group_id: 2,
                },
            ],
        };
        let drawing = Drawing::of(&window);
        assert_eq!(drawing.dots.len(), 2);
        assert_eq!(
            drawing.view_box(),
            format!(
                "0 {} {} {}",
                10.0 * CELL_HEIGHT,
                2.0 * CELL_WIDTH,
                2.0 * CELL_HEIGHT
            )
        );
        let (_, top) = dot_position(1, 1);
        let (_, bottom) = dot_position(400, 1);
        assert!(
            drawing
                .verticals
                .iter()
                .any(|piece| piece.key.starts_with("400-0-")
                    && piece.path.contains(&format!("V{bottom}"))),
            "the long edge is a vertical line from far above to far below the window, kept whole"
        );
        assert!(top < 10.0 * CELL_HEIGHT && bottom > 12.0 * CELL_HEIGHT);
    }

    #[test]
    fn a_line_that_changes_group_is_a_different_piece_so_the_page_draws_it_again_in_the_new_colour()
    {
        let source = Spot { row: 2, column: 0 };
        let chat = Spot { row: 5, column: 0 };
        let before = strokes(9, 0, 3, source, 0, chat);
        let after = strokes(9, 0, 4, source, 0, chat);
        assert_eq!(before.len(), after.len());
        assert!(
            before
                .iter()
                .zip(&after)
                .all(|(old, new)| old.key != new.key && old.path == new.path),
            "the same line, in another group, has other keys"
        );
    }

    /// The narrow rule answers exactly as the full rule does whenever it answers, and does answer for most chats of
    /// a graph that mostly continues single chats.
    #[test]
    fn placing_in_the_sources_own_columns_agrees_with_placing_among_all_columns() {
        let mut seed = 12345u64;
        let mut next = |bound: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) as usize) % bound
        };
        let mut last_rows: Vec<i64> = Vec::new();
        let mut spots: Vec<Spot> = Vec::new();
        let mut answered = 0;
        for row in 0..3000i64 {
            let count = if spots.is_empty() {
                0
            } else {
                [0, 1, 1, 1, 1, 2, 3][next(7)]
            };
            let at: Vec<Spot> = (0..count)
                .map(|_| {
                    // Mostly the newest chat, as a history mostly is; sometimes one of the last forty.
                    let back = if next(10) < 7 {
                        0
                    } else {
                        next(spots.len().min(40))
                    };
                    spots[spots.len() - 1 - back]
                })
                .collect();
            let mut known: HashMap<usize, i64> = at
                .iter()
                .map(|source| source.column)
                .chain([0])
                .filter_map(|column| last_rows.get(column).map(|&last| (column, last)))
                .collect();
            let before = known.clone();
            let narrow = place_in_own_columns(&mut known, row, &at);
            let full = place(&mut last_rows, row, &at);
            match narrow {
                Some(narrow) => {
                    answered += 1;
                    assert_eq!(narrow, full, "row {row}");
                    for (column, last) in &known {
                        assert_eq!(last_rows[*column], *last, "row {row} column {column}");
                    }
                }
                None => assert_eq!(
                    known, before,
                    "an answer of none leaves the columns as they were"
                ),
            }
            spots.push(Spot {
                row,
                column: full.column,
            });
        }
        assert!(
            answered > 1500,
            "the narrow rule answered {answered} of 3000"
        );
    }
}
