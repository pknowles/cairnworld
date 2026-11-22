//! What Developer Mode's chat graph has loaded: the chats held so far, drawn newest first, the older page
//! asked for, and how chats made since are merged in. Plain data with no browser or reactive types, so the
//! rules can be tested on the host; `ui::chat_graph` only calls it.

use std::cmp::Reverse;

use crate::{
    chat_graph_layout::{ChatGraphLayout, ChatGraphRow},
    inspection::{
        ChatGraphNode, ChatGraphPage, ChatGraphUpdate, InteractionGroupLabel, Participants,
    },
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

/// The older page asked for: where it continues from, in the snapshot it was asked in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OlderRequest {
    pub snapshot: i64,
    pub before: i64,
}

/// The graph as loaded so far. Chats are held newest first, and the drawing is made from them: an older page
/// adds rows at the end, and chats made since are merged in above, which draws every row again from the chats
/// held, since each row's lanes depend on the rows above it.
pub struct ChatGraphState {
    layout: ChatGraphLayout,
    nodes: Vec<ChatGraphNode>,
    pub rows: Vec<DrawnChat>,
    pub groups: Vec<InteractionGroupLabel>,
    pub snapshot: i64,
    pub next_before: Option<i64>,
    /// The older page on its way.
    older: Option<OlderRequest>,
}

impl ChatGraphState {
    pub fn new(first: ChatGraphPage) -> Self {
        let mut state = Self {
            layout: ChatGraphLayout::new(),
            nodes: Vec::new(),
            rows: Vec::new(),
            groups: Vec::new(),
            snapshot: first.snapshot,
            next_before: None,
            older: None,
        };
        state.add_page(first);
        state
    }

    /// Whether the chat is drawn, which is so once the page that holds it has been added.
    pub fn draws(&self, chat_id: i64) -> bool {
        self.rows.iter().any(|drawn| drawn.row.chat_id == chat_id)
    }

    /// Whether an older page is on its way.
    pub fn loading(&self) -> bool {
        self.older.is_some()
    }

    /// The older page to ask for now, which is then the one the graph waits for; `None` when there is no
    /// older page or one is already on its way.
    pub fn ask_older(&mut self) -> Option<OlderRequest> {
        if self.loading() {
            return None;
        }
        let request = OlderRequest {
            snapshot: self.snapshot,
            before: self.next_before?,
        };
        self.older = Some(request);
        Some(request)
    }

    /// Give up on the older page on its way, after its request failed.
    pub fn abandon_requests(&mut self) {
        self.older = None;
    }

    /// Draw a page after the pages already drawn: pages arrive newest first, each chat after every chat
    /// that continues it, which is the order the layout needs.
    fn add_page(&mut self, page: ChatGraphPage) {
        for node in page.nodes {
            let drawn = self.draw(&node);
            self.rows.push(drawn);
            self.nodes.push(node);
        }
        self.add_groups(page.groups);
        self.next_before = page.next_before;
    }

    fn draw(&mut self, node: &ChatGraphNode) -> DrawnChat {
        let sources: Vec<i64> = node.sources.iter().map(|source| source.chat_id).collect();
        DrawnChat {
            row: self.layout.push(node.chat_id, &sources, chat_label(node)),
            group_id: node.interaction_group_id,
        }
    }

    fn add_groups(&mut self, groups: Vec<InteractionGroupLabel>) {
        for group in groups {
            if !self
                .groups
                .iter()
                .any(|known| known.interaction_group_id == group.interaction_group_id)
            {
                self.groups.push(group);
            }
        }
        self.groups.sort_by_key(|group| group.interaction_group_id);
    }

    /// Add the older page that answers `request`; false, and nothing drawn, if it is not the request the
    /// graph is waiting for.
    pub fn add_older(&mut self, request: OlderRequest, page: ChatGraphPage) -> bool {
        if self.older != Some(request) {
            return false;
        }
        self.older = None;
        self.add_page(page);
        true
    }

    /// The newest chat held, which the chats made since are asked for after; 0 when none is held.
    pub fn newest(&self) -> i64 {
        self.nodes.first().map_or(0, |node| node.chat_id)
    }

    /// The chats held that were current: the ones that can have stopped being so.
    pub fn current_ids(&self) -> Vec<i64> {
        self.nodes
            .iter()
            .filter(|node| node.current)
            .map(|node| node.chat_id)
            .collect()
    }

    fn holds(&self, chat_id: i64) -> bool {
        self.nodes.iter().any(|node| node.chat_id == chat_id)
    }

    /// Whether `update` has anything the graph does not show, so that a reply with nothing new draws nothing.
    pub fn is_news(&self, update: &ChatGraphUpdate) -> bool {
        update.newer.iter().any(|node| !self.holds(node.chat_id))
            || update.current.iter().any(|fresh| {
                self.nodes
                    .iter()
                    .find(|held| held.chat_id == fresh.chat_id)
                    .is_some_and(|held| held != fresh)
            })
    }

    /// Merge in the chats made since and the new state of the chats held, drawing every row again from the
    /// chats held. A chat held already is not added twice.
    pub fn apply_updates(&mut self, update: ChatGraphUpdate) {
        for fresh in update.current {
            if let Some(held) = self
                .nodes
                .iter_mut()
                .find(|held| held.chat_id == fresh.chat_id)
            {
                *held = fresh;
            }
        }
        let mut newer: Vec<ChatGraphNode> = update
            .newer
            .into_iter()
            .filter(|node| !self.holds(node.chat_id))
            .collect();
        newer.sort_by_key(|node| Reverse(node.chat_id));
        self.nodes.splice(0..0, newer);
        self.add_groups(update.groups);

        self.layout = ChatGraphLayout::new();
        let nodes = std::mem::take(&mut self.nodes);
        self.rows = nodes.iter().map(|node| self.draw(node)).collect();
        self.nodes = nodes;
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

    fn update(newer: Vec<ChatGraphNode>, current: Vec<ChatGraphNode>) -> ChatGraphUpdate {
        let groups = newer
            .iter()
            .map(|node| InteractionGroupLabel {
                interaction_group_id: node.interaction_group_id,
                interaction_group_name: format!("group {}", node.interaction_group_id),
            })
            .collect();
        ChatGraphUpdate {
            newer,
            more: false,
            current,
            groups,
        }
    }

    fn chat_ids(state: &ChatGraphState) -> Vec<i64> {
        state.rows.iter().map(|drawn| drawn.row.chat_id).collect()
    }

    /// The column of each chat's node in the drawing.
    fn columns(state: &ChatGraphState) -> Vec<(i64, usize)> {
        state
            .rows
            .iter()
            .map(|drawn| {
                let column = drawn.row.lines[0].iter().position(|cell| cell.node);
                (drawn.row.chat_id, column.expect("a row has its node"))
            })
            .collect()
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
    fn only_the_older_page_asked_for_is_drawn() {
        let mut state = ChatGraphState::new(page(9, vec![node(9, 1, &[5])], Some(9)));
        let request = state.ask_older().unwrap();
        let other = OlderRequest {
            before: 4,
            ..request
        };
        assert!(!state.add_older(other, page(9, vec![node(3, 1, &[])], None)));
        assert_eq!(chat_ids(&state), [9]);
    }

    #[test]
    fn a_failed_request_ends_the_wait_so_paging_can_ask_again() {
        let mut state = ChatGraphState::new(page(9, vec![node(9, 1, &[5])], Some(9)));
        state.ask_older().unwrap();
        state.abandon_requests();
        assert!(!state.loading());
        assert!(state.ask_older().is_some());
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
    fn chats_made_since_are_drawn_above_and_the_chats_held_keep_their_lanes() {
        // A chain, and a branch: 9 continues 5, and 8 also continues 5 in another lane.
        let held = vec![node(9, 1, &[5]), node(8, 2, &[5]), node(5, 1, &[])];
        let mut state = ChatGraphState::new(page(9, held, None));
        let before = columns(&state);

        // Two chats made since arrive oldest first: 10 continues 9, and 11 continues 10.
        state.apply_updates(update(
            vec![node(10, 1, &[9]), node(11, 1, &[10])],
            Vec::new(),
        ));
        assert_eq!(chat_ids(&state), [11, 10, 9, 8, 5], "newest first");
        assert_eq!(state.newest(), 11);
        let after: Vec<(i64, usize)> = columns(&state)
            .into_iter()
            .filter(|(chat, _)| before.iter().any(|(held, _)| held == chat))
            .collect();
        assert_eq!(after, before, "no chat already drawn moved to another lane");
        assert_eq!(
            state
                .groups
                .iter()
                .map(|g| g.interaction_group_id)
                .collect::<Vec<_>>(),
            [1, 2]
        );
    }

    #[test]
    fn a_chat_that_merges_two_branches_held_moves_no_chat_already_drawn() {
        // Two long branches from one chat, side by side, then a chat that continues both.
        let held = vec![
            node(9, 1, &[7]),
            node(8, 2, &[6]),
            node(7, 1, &[5]),
            node(6, 2, &[5]),
            node(5, 1, &[]),
        ];
        let mut state = ChatGraphState::new(page(9, held, None));
        let before = columns(&state);
        state.apply_updates(update(vec![node(10, 3, &[9, 8])], Vec::new()));
        let after: Vec<(i64, usize)> = columns(&state)
            .into_iter()
            .filter(|(chat, _)| *chat != 10)
            .collect();
        assert_eq!(
            after, before,
            "the merge is drawn above without moving what is below it"
        );
    }

    #[test]
    fn a_chat_held_already_is_not_added_twice_and_a_reply_with_nothing_new_is_not_news() {
        let mut state = ChatGraphState::new(page(9, vec![node(9, 1, &[5]), node(5, 1, &[])], None));
        let nothing = update(vec![node(9, 1, &[5])], vec![node(5, 1, &[])]);
        assert!(!state.is_news(&nothing), "what is held, as it is held");
        state.apply_updates(nothing);
        assert_eq!(chat_ids(&state), [9, 5]);
        assert!(!state.is_news(&update(Vec::new(), Vec::new())));
        assert!(state.is_news(&update(vec![node(10, 1, &[9])], Vec::new())));
    }

    #[test]
    fn a_chat_that_stops_being_current_is_drawn_so() {
        let mut head = node(9, 1, &[]);
        head.current = true;
        let mut state = ChatGraphState::new(page(9, vec![head.clone()], None));
        assert_eq!(state.current_ids(), [9]);
        assert!(state.rows[0].row.label.contains("(current)"));

        let mut closed = head;
        closed.current = false;
        closed.participants = Participants {
            players: 0,
            total: 3,
        };
        let replaced = update(Vec::new(), vec![closed]);
        assert!(state.is_news(&replaced));
        state.apply_updates(replaced);
        assert!(!state.rows[0].row.label.contains("(current)"));
        assert!(state.rows[0].row.label.contains("0 players, 3 characters"));
        assert!(state.current_ids().is_empty());
    }

    #[test]
    fn an_older_page_asked_for_is_still_drawn_after_chats_made_since_were_added() {
        let mut state = ChatGraphState::new(page(9, vec![node(9, 1, &[5])], Some(9)));
        let request = state.ask_older().unwrap();
        state.apply_updates(update(vec![node(10, 1, &[9])], Vec::new()));
        assert!(state.add_older(request, page(9, vec![node(5, 1, &[])], None)));
        assert_eq!(chat_ids(&state), [10, 9, 5]);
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
