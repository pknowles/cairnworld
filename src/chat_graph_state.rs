//! What Developer Mode's chat graph has loaded: a window of consecutive rows of the world's graph (positions are
//! fixed on the server, so the same chat is in the same row and column in every window), the one request on its
//! way, and which request scrolling, a change or a link makes next. Plain data with no browser or reactive types,
//! so the rules can be tested on the host; `ui::chat_graph` only calls it. Every operation reads one window of at
//! most [`WINDOW_ROWS`] rows, so its work does not grow with the history or with how far it was scrolled.

use std::collections::HashSet;

use crate::inspection::{ChatGraphWindow, ChatGraphWindowRequest, Participants, WindowChat};

/// How many rows scrolling to an edge adds, and how many the graph opens with.
pub const PAGE_ROWS: i64 = 50;
/// The most rows held: the viewport and two pages each side. A page added at one edge drops as many at the other.
pub const WINDOW_ROWS: i64 = 150;

/// A group's colour, the same wherever the group appears: its lines and its junction blocks. Spread by multiplying by a number coprime with 360, so neighbouring ids differ.
pub fn group_color(group_id: i64) -> String {
    format!("hsl({} 65% 55%)", (group_id * 47).rem_euclid(360))
}

/// The group a line between a chat and the older chat it continues is drawn in: the group that travels along
/// it. After a split that is the newer chat's group (the older chat has several successors), into a merge it is
/// the older chat's (the newer chat has several sources), and between two chats of one group it is that group.
/// `groups` are the newer and older chat's; `counts` are how many chats the newer one continues and how many
/// continue the older one.
pub fn edge_group(groups: (i64, i64), counts: (usize, usize)) -> i64 {
    let (newer, older) = groups;
    let (sources_of_newer, successors_of_older) = counts;
    if successors_of_older <= 1 && sources_of_newer > 1 {
        older
    } else {
        newer
    }
}

/// Who was in a chat. Player characters and NPCs are both characters: "3 characters: 2 PCs, 1 NPC".
pub fn participants_label(participants: &Participants) -> String {
    let count = |n: i64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    format!(
        "{}: {}, {}",
        count(participants.total, "character", "characters"),
        count(participants.players, "PC", "PCs"),
        count(participants.total - participants.players, "NPC", "NPCs"),
    )
}

/// What the row of a chat says about it, beside the drawing: its group by the name the group had then.
pub fn chat_label(chat: &WindowChat) -> String {
    format!(
        "chat {}  {} (group {})  {}{}",
        chat.chat_id,
        chat.interaction_group_name,
        chat.interaction_group_id,
        participants_label(&chat.participants),
        if chat.current { "  (current)" } else { "" }
    )
}

/// One read of a window: what to ask the server for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ask {
    pub request: ChatGraphWindowRequest,
    pub limit: i64,
}

impl Ask {
    /// The query string of the window route.
    pub fn query(&self) -> String {
        let place = match self.request {
            ChatGraphWindowRequest::Latest => String::new(),
            ChatGraphWindowRequest::Around { chat_id } => format!("&around={chat_id}"),
            ChatGraphWindowRequest::From { row } => format!("&from={row}"),
        };
        format!("limit={}{place}", self.limit)
    }
}

/// What a window changed on the page: the chats and edges it drew that the window before did not have, and the
/// ones it no longer has. A page that keeps what it can draws only the first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Work {
    pub requests: usize,
    pub chats_received: usize,
    pub edges_received: usize,
    pub chats_created: usize,
    pub chats_removed: usize,
    pub edges_created: usize,
    pub edges_removed: usize,
}

impl Work {
    /// What was done since `before`, an earlier reading of the same counts.
    pub fn since(self, before: Work) -> Work {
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

/// The window the graph shows and the request on its way.
#[derive(Default)]
pub struct ChatGraphState {
    pub window: Option<ChatGraphWindow>,
    /// The request on its way, by the number it was given.
    in_flight: Option<u64>,
    issued: u64,
    work: Work,
}

impl ChatGraphState {
    pub fn new() -> Self {
        Self::default()
    }

    /// What to ask for when the graph opens: the chats around a linked chat, or the newest.
    pub fn first_ask(linked_chat: Option<i64>) -> Ask {
        Ask {
            request: linked_chat.map_or(ChatGraphWindowRequest::Latest, |chat_id| {
                ChatGraphWindowRequest::Around { chat_id }
            }),
            limit: PAGE_ROWS,
        }
    }

    /// Start a request, which is then the only one whose reply is taken; none while one is on its way.
    pub fn begin(&mut self) -> Option<u64> {
        if self.in_flight.is_some() {
            return None;
        }
        self.issued += 1;
        self.in_flight = Some(self.issued);
        self.work.requests += 1;
        Some(self.issued)
    }

    /// Whether a request is on its way.
    pub fn loading(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Give up on the request on its way, after it failed.
    pub fn abandon(&mut self) {
        self.in_flight = None;
    }

    /// Drop the reply to request `id` unread, so another read can follow; false if it is not the request on its way.
    pub fn discard(&mut self, id: u64) -> bool {
        let current = self.in_flight == Some(id);
        if current {
            self.in_flight = None;
        }
        current
    }

    /// Take the reply to request `id` as the window; false, and nothing taken, if it is not the request on its way.
    pub fn finish(&mut self, id: u64, window: ChatGraphWindow) -> bool {
        if self.in_flight != Some(id) {
            return false;
        }
        self.in_flight = None;
        self.work.chats_received += window.chats.len();
        self.work.edges_received += window.edges.len();
        let (before_chats, before_edges) = self.keys();
        let chats: HashSet<i64> = window.chats.iter().map(|chat| chat.chat_id).collect();
        let edges: HashSet<(i64, i64)> = window
            .edges
            .iter()
            .map(|edge| (edge.chat_id, edge.ordinal))
            .collect();
        self.work.chats_created += chats.difference(&before_chats).count();
        self.work.chats_removed += before_chats.difference(&chats).count();
        self.work.edges_created += edges.difference(&before_edges).count();
        self.work.edges_removed += before_edges.difference(&edges).count();
        self.window = Some(window);
        true
    }

    fn keys(&self) -> (HashSet<i64>, HashSet<(i64, i64)>) {
        match &self.window {
            Some(window) => (
                window.chats.iter().map(|chat| chat.chat_id).collect(),
                window
                    .edges
                    .iter()
                    .map(|edge| (edge.chat_id, edge.ordinal))
                    .collect(),
            ),
            None => Default::default(),
        }
    }

    /// What the graph has done so far.
    pub fn work(&self) -> Work {
        self.work
    }

    /// Whether the chat is in the window.
    pub fn draws(&self, chat_id: i64) -> bool {
        self.window
            .as_ref()
            .is_some_and(|window| window.chats.iter().any(|chat| chat.chat_id == chat_id))
    }

    /// Whether the window ends at the world's newest chat, so chats made from now on are the next rows.
    pub fn at_newest(&self) -> bool {
        self.window.as_ref().is_some_and(|window| {
            window
                .latest_row
                .is_none_or(|latest| window.end_row > latest)
        })
    }

    /// Whether older rows exist.
    pub fn has_older(&self) -> bool {
        self.window
            .as_ref()
            .is_some_and(|window| window.first_row > 0)
    }

    /// The window with a page more of the older rows, dropping the newest rows if it would pass [`WINDOW_ROWS`].
    pub fn older_ask(&self) -> Option<Ask> {
        let window = self.window.as_ref().filter(|window| window.first_row > 0)?;
        let from = (window.first_row - PAGE_ROWS).max(0);
        Some(Ask {
            request: ChatGraphWindowRequest::From { row: from },
            limit: (window.end_row - from).min(WINDOW_ROWS),
        })
    }

    /// The window with a page more of the newer rows, dropping the oldest rows if it would pass [`WINDOW_ROWS`].
    pub fn newer_ask(&self) -> Option<Ask> {
        let window = self.window.as_ref().filter(|_| !self.at_newest())?;
        let end = (window.end_row + PAGE_ROWS).min(window.latest_row? + 1);
        let from = window.first_row.max(end - WINDOW_ROWS);
        Some(Ask {
            request: ChatGraphWindowRequest::From { row: from },
            limit: end - from,
        })
    }

    /// The window read again after a change. One that does not end at the newest chat is read as it was. One that
    /// does grows by up to a page, so the chats made since are added at the end. Once it is full it slides to the
    /// newest rows, so the oldest drop off the start, but only for a reader at the bottom: one reading older chats
    /// would lose the rows they are looking at, so their window is read as it was, and the chats made since are
    /// loaded when they scroll down to them.
    pub fn refresh_ask(&self, following: bool) -> Ask {
        let Some(window) = &self.window else {
            return Self::first_ask(None);
        };
        let rows = (window.end_row - window.first_row).clamp(1, WINDOW_ROWS);
        let from = ChatGraphWindowRequest::From {
            row: window.first_row,
        };
        match (self.at_newest(), rows >= WINDOW_ROWS, following) {
            (true, true, true) => Ask {
                request: ChatGraphWindowRequest::Latest,
                limit: WINDOW_ROWS,
            },
            (true, false, _) => Ask {
                request: from,
                limit: (rows + PAGE_ROWS).min(WINDOW_ROWS),
            },
            _ => Ask {
                request: from,
                limit: rows,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspection::{WindowChat, WindowEdge};

    fn chat(chat_id: i64, row: i64) -> WindowChat {
        WindowChat {
            chat_id,
            row,
            column: 0,
            interaction_group_id: 1,
            interaction_group_name: "player side".to_string(),
            current: false,
            participants: Participants {
                players: 1,
                total: 2,
            },
        }
    }

    /// A world of `rows` chats in a chain; the window of rows `first..end` of it.
    fn window(first: i64, end: i64, rows: i64) -> ChatGraphWindow {
        ChatGraphWindow {
            first_row: first,
            end_row: end,
            latest_row: Some(rows - 1),
            width: 1,
            missing_chat: None,
            chats: (first..end).map(|row| chat(100 + row, row)).collect(),
            edges: (first.max(1)..end)
                .map(|row| WindowEdge {
                    chat_id: 100 + row,
                    ordinal: 0,
                    source_chat_id: 99 + row,
                    source_row: row - 1,
                    source_column: 0,
                    chat_row: row,
                    chat_column: 0,
                    rail: 0,
                    group_id: 1,
                })
                .collect(),
        }
    }

    fn open(first: i64, end: i64, rows: i64) -> ChatGraphState {
        let mut state = ChatGraphState::new();
        let id = state.begin().unwrap();
        assert!(state.finish(id, window(first, end, rows)));
        state
    }

    #[test]
    fn one_request_is_on_its_way_at_a_time_and_only_its_reply_is_taken() {
        let mut state = ChatGraphState::new();
        let id = state.begin().unwrap();
        assert!(state.loading() && state.begin().is_none());
        assert!(
            !state.finish(id + 1, window(0, 10, 100)),
            "a reply to a request that was not made"
        );
        assert!(state.window.is_none());
        assert!(state.finish(id, window(0, 10, 100)));
        assert!(
            !state.finish(id, window(0, 20, 100)),
            "a reply to a request already answered"
        );
        assert_eq!(state.window.as_ref().unwrap().end_row, 10);
        let id = state.begin().unwrap();
        state.abandon();
        assert!(
            !state.loading() && !state.finish(id, window(0, 20, 100)),
            "a failed request's late reply is dropped"
        );
        assert!(state.begin().is_some(), "and the next can be asked for");
        state.abandon();
        let id = state.begin().unwrap();
        assert!(
            !state.discard(id + 1),
            "a reply that is not the one on its way is not discarded"
        );
        assert!(state.loading(), "and the request on its way is left alone");
        assert!(
            state.discard(id) && !state.loading(),
            "the reply on its way is dropped, so the next read can start"
        );
    }

    #[test]
    fn the_graph_opens_at_the_newest_or_around_a_linked_chat() {
        assert_eq!(ChatGraphState::first_ask(None).query(), "limit=50");
        assert_eq!(
            ChatGraphState::first_ask(Some(7)).query(),
            "limit=50&around=7"
        );
    }

    #[test]
    fn scrolling_up_adds_a_page_until_the_window_is_full_then_slides_it() {
        let mut state = open(900, 950, 1000);
        let mut firsts = Vec::new();
        for _ in 0..4 {
            let ask = state.older_ask().unwrap();
            let ChatGraphWindowRequest::From { row } = ask.request else {
                panic!("a window from a row");
            };
            let end = (row + ask.limit).min(1000);
            let id = state.begin().unwrap();
            assert!(state.finish(id, window(row, end, 1000)));
            let held = state.window.as_ref().unwrap();
            firsts.push((held.first_row, held.end_row));
        }
        assert_eq!(firsts, [(850, 950), (800, 950), (750, 900), (700, 850)]);
        let work = state.work();
        assert_eq!(
            work.chats_created - 50,
            4 * 50,
            "each page creates one page of rows"
        );
        assert_eq!(
            work.chats_removed, 100,
            "and once full drops one page at the other end"
        );
    }

    #[test]
    fn scrolling_down_from_a_jump_slides_the_other_way_and_the_last_page_ends_at_the_newest() {
        let mut state = open(400, 450, 460);
        let ask = state.newer_ask().unwrap();
        assert_eq!(ask.request, ChatGraphWindowRequest::From { row: 400 });
        assert_eq!(ask.limit, 60, "a page more, up to the newest row");
        assert!(!state.at_newest());
        let id = state.begin().unwrap();
        state.finish(id, window(400, 460, 460));
        assert!(state.at_newest() && state.newer_ask().is_none());
        // A window already full slides: its oldest rows drop.
        let state = open(100, 250, 1000);
        let ask = state.newer_ask().unwrap();
        assert_eq!(
            (ask.request, ask.limit),
            (ChatGraphWindowRequest::From { row: 150 }, 150)
        );
    }

    #[test]
    fn a_change_reads_the_same_rows_or_grows_and_then_slides_at_the_newest_for_a_reader_at_the_bottom()
     {
        let from = |row, limit| Ask {
            request: ChatGraphWindowRequest::From { row },
            limit,
        };
        let state = open(0, 50, 1000);
        assert_eq!(state.refresh_ask(true), from(0, 50));
        let state = open(950, 1000, 1000);
        assert_eq!(
            state.refresh_ask(false),
            from(950, 100),
            "a window at the newest chat grows by a page to add what was made"
        );
        assert_eq!(state.refresh_ask(true), from(950, 100));
        let state = open(850, 1000, 1000);
        assert_eq!(
            state.refresh_ask(true),
            Ask {
                request: ChatGraphWindowRequest::Latest,
                limit: 150
            },
            "a full window slides to the newest for a reader following the bottom"
        );
        assert_eq!(
            state.refresh_ask(false),
            from(850, 150),
            "and is read as it was for a reader of older chats, whose rows would be dropped by a slide"
        );
        assert_eq!(ChatGraphState::new().refresh_ask(true).query(), "limit=50");
    }

    #[test]
    fn the_oldest_has_no_older_ask_and_the_first_window_of_a_new_world_ends_at_its_newest() {
        let state = open(0, 50, 50);
        assert!(state.older_ask().is_none() && !state.has_older() && state.at_newest());
        let mut empty = ChatGraphState::new();
        let id = empty.begin().unwrap();
        empty.finish(
            id,
            ChatGraphWindow {
                first_row: 0,
                end_row: 0,
                latest_row: None,
                width: 0,
                missing_chat: None,
                chats: Vec::new(),
                edges: Vec::new(),
            },
        );
        assert!(empty.at_newest() && empty.older_ask().is_none() && empty.newer_ask().is_none());
    }

    #[test]
    fn labels_say_the_group_the_players_and_whether_current() {
        let mut one = chat(4, 0);
        one.current = true;
        assert_eq!(
            chat_label(&one),
            "chat 4  player side (group 1)  2 characters: 1 PC, 1 NPC  (current)"
        );
        one.current = false;
        one.participants.players = 2;
        assert_eq!(
            chat_label(&one),
            "chat 4  player side (group 1)  2 characters: 2 PCs, 0 NPCs"
        );
    }

    #[test]
    fn a_line_is_in_the_colour_of_the_group_that_travels_along_it() {
        // Between two chats of one group.
        assert_eq!(edge_group((4, 4), (1, 1)), 4);
        // After a split: the older chat has two successors; each line is the group it leads to.
        assert_eq!(edge_group((4, 9), (1, 2)), 4);
        assert_eq!(edge_group((7, 9), (1, 2)), 7);
        // Into a merge: the newer chat has two sources; the line from the other group is that group's.
        assert_eq!(edge_group((4, 4), (2, 1)), 4);
        assert_eq!(edge_group((4, 7), (2, 1)), 7);
        // Both at once: the split decides.
        assert_eq!(edge_group((4, 9), (2, 2)), 4);
        // A chat that moves its whole group to a new one: the group it ends up in.
        assert_eq!(edge_group((8, 9), (1, 1)), 8);
    }

    #[test]
    fn neighbouring_groups_get_different_colours() {
        assert_ne!(group_color(1), group_color(2));
        assert_eq!(group_color(1), group_color(1));
        assert!(group_color(-1).starts_with("hsl("));
    }
}
