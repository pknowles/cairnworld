//! Developer Mode's chat graph: the world's GM chats and how they continue one another, drawn as an SVG next to each
//! chat's label (design.md's "Developer navigation"). The server fixed where each chat and line goes when the chat
//! was made, so the browser holds only a window of consecutive rows and draws what the server says; it does no
//! layout. Scrolling to either end reads a window with a page more at that end, a link to a chat reads the window
//! around it, and a change of game data reads the window again. The oldest chat is at the top and the newest at
//! the bottom, as in a chat. Selecting a chat opens its history in the same pane.

use leptos::prelude::*;

use super::{
    InspectSelection, fetch_json,
    refresh::{
        anchored, is_at_pane_bottom, keeping_view, refresh_when_changed, restore_reading,
        scroll_to_bottom,
    },
    sentinel::watch_sentinel,
};
use crate::{
    chat_graph_geometry::{CELL_HEIGHT, CELL_WIDTH, Drawing, Stroke},
    chat_graph_state::{Ask, ChatGraphState, GraphAnchor, chat_label, group_color},
    inspection::{ChatGraphWindow, WindowChat},
};

/// How a window that has been read is put on the page.
#[derive(Clone, Copy)]
enum How {
    /// The graph opened, or jumped: scroll to the linked chat, or to the newest at the bottom. A reader coming back
    /// to a place they were reading (`offset` is where its first chat was) is put back to it.
    Open {
        chat: Option<i64>,
        offset: Option<i32>,
    },
    /// Rows were added at an edge: what was on screen stays where it was.
    Extend,
    /// A change of game data: a pane at its bottom follows the newest chats, any other stays where it was. `following`
    /// is whether the reader was at the bottom when it was asked.
    Refresh { following: bool },
}

/// The graph's signals, which are all `Copy`, so a request's callback can carry them.
#[derive(Clone, Copy)]
struct Graph {
    world_id: i64,
    state: RwSignal<ChatGraphState, LocalStorage>,
    drawing: RwSignal<Drawing>,
    root: NodeRef<leptos::html::Div>,
    error: RwSignal<Option<String>>,
    /// A change arrived while a request was on its way: read again once it is answered.
    stale: RwSignal<bool>,
    /// The chat a link named that is not in the graph, which stays said until the link changes, however often the
    /// window is read again.
    missing: RwSignal<Option<i64>>,
    /// The scroll that follows opening, to the linked chat or to the newest, has been asked for and has not happened
    /// yet. An update that lands before it must not keep the pane where it is, which would undo it.
    opening: RwSignal<bool>,
}

impl Graph {
    /// Ask the server for a window. False, and nothing asked, while another request is on its way.
    fn read(self, ask: Ask, how: How) -> bool {
        let Some(id) = self.state.try_update(ChatGraphState::begin).flatten() else {
            return false;
        };
        fetch_json(
            format!("/world/{}/inspect/chats?{}", self.world_id, ask.query()),
            "chat graph",
            move |read: ChatGraphWindow| self.take(id, read, how),
            self.error,
        );
        true
    }

    /// Show the reply to request `id`; one that is not the request on its way is dropped.
    fn take(self, id: u64, read: ChatGraphWindow, how: How) {
        // A window read for a reader at the bottom slides to the newest rows. Taken after the reader scrolled up, it
        // would drop what they are reading, so it is dropped and the window is read again for where they are now.
        if matches!(how, How::Refresh { following: true })
            && self.opening.try_get_untracked() != Some(true)
            && !is_at_pane_bottom(self.root)
        {
            if self.state.try_update(|state| state.discard(id)) == Some(true) {
                self.refresh();
            }
            return;
        }
        let drawing = Drawing::of(&read);
        let missing = read.missing_chat;
        if self.state.try_update(|state| state.finish(id, read)) != Some(true) {
            return;
        }
        let set = || {
            self.drawing.try_set(drawing);
        };
        match how {
            How::Open { chat, offset } => {
                set();
                // A place the reader was reading that is gone is not an error: the newest chats are shown.
                self.missing.try_set(missing.filter(|_| offset.is_none()));
                self.show(chat, offset);
            }
            How::Extend => anchored(self.root, set),
            How::Refresh { .. } if self.opening.try_get_untracked() == Some(true) => set(),
            How::Refresh { .. } => keeping_view(self.root, set),
        }
        if self.stale.try_get_untracked() == Some(true) {
            self.stale.try_set(false);
            self.refresh();
        }
    }

    /// Read the window again, after a change of game data.
    fn refresh(self) {
        // A reader who has not scrolled yet is about to be at the bottom, as a reader at it is.
        let following = self.opening.get_untracked() || is_at_pane_bottom(self.root);
        let Some(ask) = self
            .state
            .try_with_untracked(|state| state.refresh_ask(following))
        else {
            return;
        };
        if !self.read(ask, How::Refresh { following }) {
            self.stale.try_set(true);
        }
    }

    /// Scroll to a linked chat, or to the newest chats at the bottom; with an `offset`, to where the chat was.
    fn show(self, linked: Option<i64>, offset: Option<i32>) {
        self.opening.try_set(true);
        let opening = self.opening;
        let Some(chat_id) = linked else {
            scroll_to_bottom(self.root, move || {
                opening.try_set(false);
            });
            return;
        };
        // Once the page has drawn it.
        let root = self.root;
        request_animation_frame(move || {
            if let Ok(Some(label)) =
                document().query_selector(&format!("[data-chat=\"{chat_id}\"]"))
            {
                label.scroll_into_view();
            }
            if let Some(offset) = offset {
                restore_reading(root, GraphAnchor { chat_id, offset });
            }
            opening.try_set(false);
        });
    }
}

#[component]
pub(super) fn ChatGraphView(
    world_id: i64,
    selection: RwSignal<Option<InspectSelection>>,
    changed: RwSignal<u64>,
    restore: RwSignal<Option<GraphAnchor>>,
) -> impl IntoView {
    let graph = Graph {
        world_id,
        state: RwSignal::new_local(ChatGraphState::new()),
        drawing: RwSignal::new(Drawing::default()),
        root: NodeRef::new(),
        error: RwSignal::new(None),
        stale: RwSignal::new(false),
        missing: RwSignal::new(None),
        opening: RwSignal::new(false),
    };
    let Graph {
        state,
        drawing,
        root,
        error,
        ..
    } = graph;
    let loading = Signal::derive(move || state.with(ChatGraphState::loading));
    // A failed request ends the wait, so scrolling can ask again.
    Effect::new(move |_| {
        if error.get().is_some() {
            state.update(ChatGraphState::abandon);
        }
    });

    // The first read, and a chat to show: the chats around it, in one request however far back it is.
    let wanted = move || match selection.get() {
        Some(InspectSelection::Chats { chat }) => chat,
        _ => None,
    };
    let asked_for = RwSignal::new(None::<Option<i64>>);
    Effect::new(move |_| {
        let linked = wanted();
        if loading.get() || asked_for.get_untracked() == Some(linked) {
            return;
        }
        asked_for.set(Some(linked));
        // Coming back to a place that was being read takes the reader to it, whichever chat is linked.
        let place = restore.get_untracked();
        restore.set(None);
        let target = place.map(|place| place.chat_id).or(linked);
        let offset = place.map(|place| place.offset);
        if target.is_some_and(|chat_id| state.with_untracked(|state| state.draws(chat_id))) {
            graph.show(target, offset);
        } else {
            graph.read(
                ChatGraphState::first_ask(target),
                How::Open {
                    chat: target,
                    offset,
                },
            );
        }
    });
    refresh_when_changed(changed, error, move |busy| {
        graph.refresh();
        busy.set(false);
    });

    let load_older = move || {
        if let Some(ask) = state.with_untracked(ChatGraphState::older_ask) {
            graph.read(ask, How::Extend);
        }
    };
    let load_newer = move || {
        if let Some(ask) = state.with_untracked(ChatGraphState::newer_ask) {
            graph.read(ask, How::Extend);
        }
    };
    let older_sentinel = NodeRef::<leptos::html::Div>::new();
    watch_sentinel(
        older_sentinel,
        move || state.with(ChatGraphState::has_older),
        loading,
        load_older,
        error,
        "older chats",
    );
    let newer_sentinel = NodeRef::<leptos::html::Div>::new();
    watch_sentinel(
        newer_sentinel,
        move || state.with(|state| state.newer_ask().is_some()),
        loading,
        load_newer,
        error,
        "newer chats",
    );

    view! {
        <div node_ref=root class="flex flex-col gap-2 text-sm">
            <p class="font-semibold">"GM chats, oldest first"</p>
            <div node_ref=older_sentinel class="h-px" aria-hidden="true"></div>
            {move || error.get().map(|message| view! { <p class="text-error">{message}</p> })}
            // Always there, so that its coming and going moves nothing below it.
            <p role="status" class="h-5">{move || loading.get().then_some("Loading chats")}</p>
            {move || graph.missing.get().map(|chat_id| view! { <p class="text-error">{format!("Chat {chat_id} is not in the graph.")}</p> })}
            <ChatGraphDrawing drawing selection/>
            <div node_ref=newer_sentinel class="h-px" aria-hidden="true"></div>
        </div>
    }
}

/// The drawing of the window and each chat's label beside it. Every piece is keyed, so a window with a page more
/// at one end makes only that page's pieces.
#[component]
fn ChatGraphDrawing(
    drawing: RwSignal<Drawing>,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let verticals = Signal::derive(move || drawing.with(|drawing| drawing.verticals.clone()));
    let horizontals = Signal::derive(move || drawing.with(|drawing| drawing.horizontals.clone()));
    let ports = Signal::derive(move || drawing.with(|drawing| drawing.ports.clone()));
    let dots = Signal::derive(move || drawing.with(|drawing| drawing.dots.clone()));
    let chats = Signal::derive(move || drawing.with(|drawing| drawing.chats.clone()));
    let view_box = move || drawing.with(Drawing::view_box);
    let style = move || {
        drawing.with(|drawing| {
            format!(
                "width: {}rem; height: {}rem",
                drawing.width.max(1) as f64,
                (drawing.end_row - drawing.first_row) as f64 * CELL_HEIGHT / CELL_WIDTH
            )
        })
    };
    view! {
        <div class="flex font-mono text-xs" data-chat-graph>
            // A graph wider than the pane scrolls sideways inside its own box, so the labels keep room to be read.
            <div class="max-w-[60%] shrink-0 overflow-x-auto" data-chat-graph-lanes>
            <svg class="block shrink-0" viewBox=view_box style=style fill="none" stroke-width="2" stroke-linecap="round">
                <For each=move || verticals.get() key=|stroke| stroke.key.clone() let:stroke>
                    <StrokePath stroke layer="vertical"/>
                </For>
                <For each=move || horizontals.get() key=|stroke| stroke.key.clone() let:stroke>
                    <path d=stroke.path.clone() stroke="var(--color-base-100)" stroke-width="6" stroke-linecap="butt"/>
                    <StrokePath stroke layer="horizontal"/>
                </For>
                <For each=move || ports.get() key=|stroke| stroke.key.clone() let:stroke>
                    <StrokePath stroke layer="port"/>
                </For>
                <For each=move || dots.get() key=|dot| dot.chat_id let:dot>
                    <circle cx=dot.x cy=dot.y r="4.5" fill="gray" stroke="none" data-node-chat=dot.chat_id/>
                </For>
            </svg>
            </div>
            <div class="min-w-0 flex-1">
                <For each=move || chats.get() key=|chat| (chat.chat_id, chat_label(chat)) let:chat>
                    <ChatGraphLabel chat selection/>
                </For>
            </div>
        </div>
    }
}

/// One straight piece of a line, in its group's colour.
#[component]
fn StrokePath(stroke: Stroke, layer: &'static str) -> impl IntoView {
    view! { <path d=stroke.path stroke=group_color(stroke.group_id) stroke-linecap="butt" data-edge-piece=stroke.key data-layer=layer data-group=stroke.group_id/> }
}

/// A chat's label, which opens its history.
#[component]
fn ChatGraphLabel(
    chat: WindowChat,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let chat_id = chat.chat_id;
    let label = chat_label(&chat);
    let title = label.clone();
    view! {
        <button
            class=move || format!(
                "block h-6 w-full cursor-pointer truncate whitespace-pre text-left leading-6 hover:bg-primary/20 hover:underline focus-visible:ring-2 focus-visible:ring-primary {}",
                if matches!(selection.get(), Some(InspectSelection::Chats { chat: Some(chat) }) if chat == chat_id) {
                    "bg-primary/20 ring-2 ring-primary"
                } else {
                    ""
                },
            )
            data-chat=chat_id
            title=title
            on:click=move |_| selection.set(Some(InspectSelection::History {
                chat_id,
                entry_id: None,
            }))
        >
            {label}
        </button>
    }
}
