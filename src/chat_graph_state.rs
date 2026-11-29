//! What Developer Mode's chat graph has loaded: a window of consecutive rows of the world's graph (positions are
//! fixed on the server, so the same chat is in the same row and column in every window), the one request on its
//! way, and which request scrolling, a change, a resize or a link makes next. Plain data with no browser or reactive
//! types, so the rules can be tested on the host; `ui::chat_graph` only calls it. Every operation reads one window
//! whose size follows the height of the view ([`window_rows`]), so its work does not grow with the history or with
//! how far it was scrolled.

use crate::inspection::{ChatGraphWindow, ChatGraphWindowRequest, Participants, WindowChat};

/// Where a reader was reading: the first chat on screen and how far below the top of the view its row is, which
/// is negative while the row is partly above it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphAnchor {
    pub chat_id: i64,
    pub offset: i32,
}

/// How many rows scrolling to an edge adds.
pub const PAGE_ROWS: i64 = 50;
/// The height of a chat's row, in CSS pixels.
const ROW_PIXELS: i64 = 24;
/// The most rows a window holds, which is the most the server gives.
const MOST_ROWS: i64 = 1000;

/// How many rows the window holds in a view `view_height` pixels high: two pages more than are visible, and at least
/// twice as many as are visible, so that a window around the first chat on screen fills the view below it. A page
/// added at one edge of a full window drops as many at the other.
pub fn window_rows(view_height: i32) -> i64 {
    // One more for a row only partly visible.
    let visible = (i64::from(view_height.max(0)) + ROW_PIXELS - 1) / ROW_PIXELS + 1;
    (visible + 2 * PAGE_ROWS).max(2 * visible).min(MOST_ROWS)
}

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

/// The window the graph shows and the request on its way.
pub struct ChatGraphState {
    pub window: Option<ChatGraphWindow>,
    /// How many rows a window holds in the view as it is now.
    size: i64,
    /// The request on its way, by the number it was given.
    in_flight: Option<u64>,
    issued: u64,
}

impl Default for ChatGraphState {
    /// Nothing loaded, and sized for a view not yet measured.
    fn default() -> Self {
        Self {
            window: None,
            size: window_rows(0),
            in_flight: None,
            issued: 0,
        }
    }
}

impl ChatGraphState {
    /// Size the window for a view `view_height` pixels high; whether that changes how many rows it holds.
    pub fn fit(&mut self, view_height: i32) -> bool {
        let size = window_rows(view_height);
        std::mem::replace(&mut self.size, size) != size
    }

    /// The window around a chat, or of the newest chats: what the graph opens with, and what it reads to keep a chat
    /// drawn.
    pub fn ask_for(&self, chat_id: Option<i64>) -> Ask {
        Ask {
            request: chat_id.map_or(ChatGraphWindowRequest::Latest, |chat_id| {
                ChatGraphWindowRequest::Around { chat_id }
            }),
            limit: self.size,
        }
    }

    /// Start a request, which is then the only one whose reply is taken; none while one is on its way.
    pub fn begin(&mut self) -> Option<u64> {
        if self.in_flight.is_some() {
            return None;
        }
        self.issued += 1;
        self.in_flight = Some(self.issued);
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
        self.window = Some(window);
        true
    }

    /// The newest chat in the window.
    pub fn newest_drawn(&self) -> Option<i64> {
        let window = self.window.as_ref()?;
        window.chats.last().map(|chat| chat.chat_id)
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

    /// The window with a page more of the older rows, dropping the newest rows if it would pass its size.
    pub fn older_ask(&self) -> Option<Ask> {
        let window = self.window.as_ref().filter(|window| window.first_row > 0)?;
        let from = (window.first_row - PAGE_ROWS).max(0);
        Some(Ask {
            request: ChatGraphWindowRequest::From { row: from },
            limit: (window.end_row - from).min(self.size),
        })
    }

    /// The window with a page more of the newer rows, dropping the oldest rows if it would pass its size.
    pub fn newer_ask(&self) -> Option<Ask> {
        let window = self.window.as_ref().filter(|_| !self.at_newest())?;
        let end = (window.end_row + PAGE_ROWS).min(window.latest_row? + 1);
        let from = window.first_row.max(end - self.size);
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
            return self.ask_for(None);
        };
        let rows = (window.end_row - window.first_row).clamp(1, self.size);
        let from = ChatGraphWindowRequest::From {
            row: window.first_row,
        };
        match (self.at_newest(), rows >= self.size, following) {
            (true, true, true) => self.ask_for(None),
            (true, false, _) => Ask {
                request: from,
                limit: (rows + PAGE_ROWS).min(self.size),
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
    use std::collections::HashSet;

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

    /// A view whose window holds 150 rows: 50 are visible.
    const VIEW: i32 = 1176;

    fn open(first: i64, end: i64, rows: i64) -> ChatGraphState {
        let mut state = ChatGraphState::default();
        state.fit(VIEW);
        let id = state.begin().unwrap();
        assert!(state.finish(id, window(first, end, rows)));
        state
    }

    #[test]
    fn one_request_is_on_its_way_at_a_time_and_only_its_reply_is_taken() {
        let mut state = ChatGraphState::default();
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
        let mut state = ChatGraphState::default();
        assert!(state.fit(VIEW));
        assert_eq!(state.ask_for(None).query(), "limit=150");
        assert_eq!(state.ask_for(Some(7)).query(), "limit=150&around=7");
    }

    #[test]
    fn a_window_holds_two_pages_more_than_are_visible_or_twice_as_many_up_to_the_most() {
        // No height yet, a pane, a view of 50 rows, tall ones, and one taller than the most the server gives.
        let sizes = [0, 600, 1176, 2400, 4800, 100_000].map(window_rows);
        assert_eq!(sizes, [101, 126, 150, 202, 402, 1000]);
        let mut state = ChatGraphState::default();
        assert!(state.fit(600));
        assert!(!state.fit(599), "the same rows are visible");
        assert!(state.fit(2400));
    }

    /// The chats the window holds.
    fn rows(state: &ChatGraphState) -> HashSet<i64> {
        state
            .window
            .iter()
            .flat_map(|window| window.chats.iter().map(|chat| chat.chat_id))
            .collect()
    }

    #[test]
    fn scrolling_up_adds_a_page_until_the_window_is_full_then_slides_it() {
        let mut state = open(900, 950, 1000);
        let mut firsts = Vec::new();
        let (mut created, mut removed) = (0, 0);
        for _ in 0..4 {
            let ask = state.older_ask().unwrap();
            let ChatGraphWindowRequest::From { row } = ask.request else {
                panic!("a window from a row");
            };
            let end = (row + ask.limit).min(1000);
            let before = rows(&state);
            let id = state.begin().unwrap();
            assert!(state.finish(id, window(row, end, 1000)));
            let after = rows(&state);
            created += after.difference(&before).count();
            removed += before.difference(&after).count();
            let held = state.window.as_ref().unwrap();
            firsts.push((held.first_row, held.end_row));
        }
        assert_eq!(firsts, [(850, 950), (800, 950), (750, 900), (700, 850)]);
        assert_eq!(created, 4 * 50, "each page creates one page of rows");
        assert_eq!(
            removed, 100,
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
        assert_eq!(
            ChatGraphState::default().refresh_ask(true).query(),
            "limit=101"
        );
    }

    #[test]
    fn the_oldest_has_no_older_ask_and_the_first_window_of_a_new_world_ends_at_its_newest() {
        let state = open(0, 50, 50);
        assert!(state.older_ask().is_none() && !state.has_older() && state.at_newest());
        let mut empty = ChatGraphState::default();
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
