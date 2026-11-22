//! What Developer Mode's chat graph has loaded: the pages drawn so far, the snapshot they belong to and
//! the rule for which responses still belong to them. Plain data with no browser or reactive types, so
//! the rules can be tested on the host; `ui::chat_graph` only calls it.

use crate::{
    chat_graph_layout::{ChatGraphLayout, ChatGraphRow},
    inspection::{ChatGraphNode, ChatGraphPage, InteractionGroupLabel, Participants},
};

/// One drawn chat and the group it belongs to.
#[derive(Clone)]
pub struct DrawnChat {
    pub row: ChatGraphRow,
    pub group_id: i64,
}

/// A group's colour, the same wherever the group appears: its dot, its container and its entry in the
/// list of groups. Spread by multiplying by a number coprime with 360, so neighbouring ids differ.
pub fn group_color(group_id: i64) -> String {
    format!("hsl({} 65% 55%)", (group_id * 47).rem_euclid(360))
}

/// Who was in a chat: "1 player, 3 characters".
pub fn participants_label(participants: &Participants) -> String {
    let players = if participants.players == 1 {
        "1 player".to_string()
    } else {
        format!("{} players", participants.players)
    };
    format!("{players}, {} characters", participants.total)
}

/// What the row of a chat says about it, beside the drawing.
pub fn chat_label(node: &ChatGraphNode) -> String {
    format!(
        "chat {}  group {}  {}{}",
        node.chat_id,
        node.interaction_group_id,
        participants_label(&node.participants),
        if node.current { "  (current)" } else { "" }
    )
}

/// The older page asked for: where it continues from, in the snapshot it was asked in. The refresh count
/// is part of what identifies it, so that after a refresh that found nothing new the page asked for before
/// it is still not the one the refreshed graph waits for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OlderRequest {
    pub snapshot: i64,
    pub before: i64,
    refresh: u64,
}

/// The graph as loaded so far, and the requests on their way to it. A response only belongs to the graph
/// if it is the request the graph is waiting for: otherwise it describes a graph that has been replaced,
/// and drawing it would mix two snapshots. While a refresh is on its way no older page is asked for.
pub struct ChatGraphState {
    layout: ChatGraphLayout,
    pub rows: Vec<DrawnChat>,
    pub groups: Vec<InteractionGroupLabel>,
    pub snapshot: i64,
    pub next_before: Option<i64>,
    /// The older page on its way.
    older: Option<OlderRequest>,
    /// Counts refreshes; a refresh remembers the count it was asked in, and is on its way until it lands.
    generation: u64,
    refreshing: bool,
}

impl ChatGraphState {
    pub fn new(first: ChatGraphPage) -> Self {
        let mut state = Self {
            layout: ChatGraphLayout::new(),
            rows: Vec::new(),
            groups: Vec::new(),
            snapshot: first.snapshot,
            next_before: None,
            older: None,
            generation: 0,
            refreshing: false,
        };
        state.add_page(first);
        state
    }

    /// Whether the chat is drawn, which is so once the page that holds it has been added.
    pub fn draws(&self, chat_id: i64) -> bool {
        self.rows.iter().any(|drawn| drawn.row.chat_id == chat_id)
    }

    /// Whether a request is on its way.
    pub fn loading(&self) -> bool {
        self.older.is_some() || self.refreshing
    }

    /// The older page to ask for now, which is then the one the graph waits for; `None` when there is no
    /// older page or a request is already on its way.
    pub fn ask_older(&mut self) -> Option<OlderRequest> {
        if self.loading() {
            return None;
        }
        let request = OlderRequest {
            snapshot: self.snapshot,
            before: self.next_before?,
            refresh: self.generation,
        };
        self.older = Some(request);
        Some(request)
    }

    /// Give up on whatever is on its way, after a request failed.
    pub fn abandon_requests(&mut self) {
        self.older = None;
        self.refreshing = false;
    }

    /// Draw a page after the pages already drawn: pages arrive newest first, each chat after every chat
    /// that continues it, which is the order the layout needs.
    fn add_page(&mut self, page: ChatGraphPage) {
        for node in &page.nodes {
            let sources: Vec<i64> = node.sources.iter().map(|source| source.chat_id).collect();
            let row = self.layout.push(node.chat_id, &sources, chat_label(node));
            self.rows.push(DrawnChat {
                row,
                group_id: node.interaction_group_id,
            });
        }
        for group in page.groups {
            if !self
                .groups
                .iter()
                .any(|known| known.interaction_group_id == group.interaction_group_id)
            {
                self.groups.push(group);
            }
        }
        self.groups.sort_by_key(|group| group.interaction_group_id);
        self.next_before = page.next_before;
    }

    /// Add the older page that answers `request`; false, and nothing drawn, if it is not the request the
    /// graph is waiting for, because a refresh replaced the graph it was for.
    pub fn add_older(&mut self, request: OlderRequest, page: ChatGraphPage) -> bool {
        if self.older != Some(request) {
            return false;
        }
        self.older = None;
        self.add_page(page);
        true
    }

    /// Start a refresh: every response still on its way, including an earlier refresh's, becomes stale.
    /// Returns the generation the refresh's own response must carry.
    pub fn begin_refresh(&mut self) -> u64 {
        self.generation += 1;
        self.refreshing = true;
        self.older = None;
        self.generation
    }

    /// Replace the whole graph with the refreshed first page; false, and nothing changed, if a later
    /// refresh superseded this one.
    pub fn finish_refresh(&mut self, asked_in: u64, page: ChatGraphPage) -> bool {
        if asked_in != self.generation {
            return false;
        }
        self.layout = ChatGraphLayout::new();
        self.rows.clear();
        self.groups.clear();
        self.snapshot = page.snapshot;
        self.add_page(page);
        self.refreshing = false;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspection::{ChatSource, Participants};

    fn node(chat_id: i64, group: i64, sources: &[i64]) -> ChatGraphNode {
        ChatGraphNode {
            chat_id,
            interaction_group_id: group,
            current: false,
            sources: sources
                .iter()
                .map(|&chat_id| ChatSource {
                    chat_id,
                    through_position: 0,
                })
                .collect(),
            participants: Participants {
                players: 1,
                total: 2,
            },
        }
    }

    fn page(snapshot: i64, nodes: Vec<ChatGraphNode>, next_before: Option<i64>) -> ChatGraphPage {
        let groups = nodes
            .iter()
            .map(|node| InteractionGroupLabel {
                interaction_group_id: node.interaction_group_id,
                interaction_group_name: format!("group {}", node.interaction_group_id),
            })
            .collect();
        ChatGraphPage {
            snapshot,
            nodes,
            groups,
            next_before,
        }
    }

    fn chat_ids(state: &ChatGraphState) -> Vec<i64> {
        state.rows.iter().map(|drawn| drawn.row.chat_id).collect()
    }

    #[test]
    fn older_pages_are_drawn_after_the_pages_already_drawn() {
        let mut state = ChatGraphState::new(page(9, vec![node(9, 1, &[5])], Some(9)));
        assert_eq!(state.next_before, Some(9));
        let request = state.ask_older().unwrap();
        assert!(state.loading());
        assert!(
            state.ask_older().is_none(),
            "one older page at a time is asked for"
        );
        assert!(state.add_older(request, page(9, vec![node(5, 1, &[])], None)));
        assert!(!state.loading());
        assert_eq!(chat_ids(&state), [9, 5]);
        assert_eq!(state.next_before, None);
        assert!(
            state.ask_older().is_none(),
            "nothing is older than the oldest"
        );
    }

    #[test]
    fn a_group_is_listed_once_in_order_however_many_pages_mention_it() {
        let mut state = ChatGraphState::new(page(9, vec![node(9, 3, &[5])], Some(9)));
        let request = state.ask_older().unwrap();
        state.add_older(
            request,
            page(9, vec![node(5, 3, &[2]), node(2, 1, &[])], None),
        );
        let ids: Vec<i64> = state
            .groups
            .iter()
            .map(|g| g.interaction_group_id)
            .collect();
        assert_eq!(ids, [1, 3]);
    }

    #[test]
    fn an_older_page_asked_before_a_refresh_is_not_drawn() {
        let mut state = ChatGraphState::new(page(9, vec![node(9, 1, &[5])], Some(9)));
        let request = state.ask_older().unwrap();
        let refresh = state.begin_refresh();
        assert!(!state.add_older(request, page(9, vec![node(5, 1, &[])], None)));
        assert_eq!(chat_ids(&state), [9]);
        assert!(state.finish_refresh(refresh, page(12, vec![node(12, 1, &[9])], Some(12))));
        assert_eq!(chat_ids(&state), [12]);
        assert_eq!(state.snapshot, 12);
    }

    #[test]
    fn an_older_page_asked_during_a_refresh_is_not_drawn_into_the_refreshed_graph() {
        let mut state = ChatGraphState::new(page(100, vec![node(100, 1, &[99])], Some(100)));
        let refresh = state.begin_refresh();
        // The developer scrolls while the refresh is on its way: nothing is asked of the old snapshot.
        assert!(state.ask_older().is_none());
        assert!(state.finish_refresh(refresh, page(101, vec![node(101, 1, &[100])], Some(101))));
        let request = state.ask_older().unwrap();
        assert_eq!((request.snapshot, request.before), (101, 101));
        assert!(state.add_older(request, page(101, vec![node(100, 1, &[99])], Some(100))));
        assert_eq!(chat_ids(&state), [101, 100], "no chat is skipped");
    }

    #[test]
    fn an_older_page_asked_before_a_refresh_that_found_nothing_new_is_still_not_drawn() {
        let mut state = ChatGraphState::new(page(9, vec![node(9, 1, &[5])], Some(9)));
        let before_refresh = state.ask_older().unwrap();
        let refresh = state.begin_refresh();
        assert!(state.finish_refresh(refresh, page(9, vec![node(9, 1, &[5])], Some(9))));
        let after_refresh = state.ask_older().unwrap();
        assert!(
            !state.add_older(before_refresh, page(9, vec![node(5, 1, &[])], None)),
            "the same page is asked for again, but this is not the request the graph is waiting for"
        );
        assert!(state.add_older(after_refresh, page(9, vec![node(5, 1, &[])], None)));
        assert_eq!(chat_ids(&state), [9, 5]);
    }

    #[test]
    fn a_refresh_replaces_rows_groups_and_the_layout() {
        let mut state = ChatGraphState::new(page(9, vec![node(9, 1, &[5])], Some(9)));
        let request = state.ask_older().unwrap();
        state.add_older(request, page(9, vec![node(5, 2, &[])], None));
        let refresh = state.begin_refresh();
        assert!(state.finish_refresh(refresh, page(12, vec![node(12, 7, &[])], None)));
        assert_eq!(chat_ids(&state), [12]);
        let ids: Vec<i64> = state
            .groups
            .iter()
            .map(|g| g.interaction_group_id)
            .collect();
        assert_eq!(ids, [7]);
        // A fresh layout starts in lane zero, not beside the lanes the old graph left open.
        assert_eq!(state.rows[0].row.lines.len(), 1);
        assert_eq!(state.next_before, None);
    }

    #[test]
    fn a_second_refresh_supersedes_the_first() {
        let mut state = ChatGraphState::new(page(9, vec![node(9, 1, &[])], None));
        let first = state.begin_refresh();
        let second = state.begin_refresh();
        assert!(!state.finish_refresh(first, page(10, vec![node(10, 1, &[])], None)));
        assert_eq!(chat_ids(&state), [9]);
        assert!(state.finish_refresh(second, page(11, vec![node(11, 1, &[])], None)));
        assert_eq!(chat_ids(&state), [11]);
    }

    #[test]
    fn a_chat_is_drawn_once_the_page_that_holds_it_is_added() {
        let mut state = ChatGraphState::new(page(9, vec![node(9, 1, &[5])], Some(9)));
        assert!(state.draws(9) && !state.draws(5));
        let request = state.ask_older().unwrap();
        state.add_older(request, page(9, vec![node(5, 1, &[])], None));
        assert!(state.draws(5));
        assert!(
            !state.draws(4),
            "a chat that is not in the graph is never drawn"
        );
    }

    #[test]
    fn a_failed_request_ends_the_wait_so_paging_can_ask_again() {
        let mut state = ChatGraphState::new(page(9, vec![node(9, 1, &[5])], Some(9)));
        state.ask_older().unwrap();
        state.abandon_requests();
        assert!(!state.loading());
        assert!(state.ask_older().is_some());
        state.abandon_requests();
        state.begin_refresh();
        assert!(state.loading() && state.ask_older().is_none());
        state.abandon_requests();
        assert!(
            state.ask_older().is_some(),
            "a refresh that failed leaves the graph pageable"
        );
    }

    #[test]
    fn labels_say_the_group_the_players_and_whether_current() {
        let mut one = node(4, 2, &[]);
        one.current = true;
        assert_eq!(
            chat_label(&one),
            "chat 4  group 2  1 player, 2 characters  (current)"
        );
        one.current = false;
        one.participants.players = 3;
        assert_eq!(chat_label(&one), "chat 4  group 2  3 players, 2 characters");
    }

    #[test]
    fn neighbouring_groups_get_different_colours() {
        assert_ne!(group_color(1), group_color(2));
        assert_eq!(group_color(1), group_color(1));
        assert!(group_color(-1).starts_with("hsl("));
    }
}
