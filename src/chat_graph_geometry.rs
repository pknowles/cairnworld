//! Where Developer Mode's chat graph puts each chat, fixed when the chat is made (design.md's "Developer
//! navigation"). A chat takes the next row, one row per chat, oldest at row 0, and a column chosen from what the
//! older rows already use, so adding a chat never moves another. Every edge from a source to the chat runs down a
//! rail, a column that nothing else uses between the source's row and the chat's row. Only the plain data lives
//! here: the database keeps the result and the browser draws it.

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
}
