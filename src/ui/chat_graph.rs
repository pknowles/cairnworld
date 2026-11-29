//! Developer Mode's chat graph: the world's GM chats and how they continue one another, drawn as an SVG next to each
//! chat's label (design.md's "Developer navigation"). The server fixed where each chat and line goes when the chat
//! was made, so the browser holds only a window of consecutive rows and draws what the server says; it does no
//! layout. Scrolling to either end reads a window with a page more at that end, a link to a chat reads the window
//! around it, and a change of game data reads the window again. The oldest chat is at the top and the newest at
//! the bottom, as in a chat. Selecting a chat opens its history in the same pane.

use leptos::prelude::*;
use wasm_bindgen::{JsCast, closure::Closure};

use super::{
    InspectSelection, fetch_json,
    refresh::{
        anchored, ends_shown, is_at_pane_bottom, keep_at_bottom, keeping_view, pane_of,
        reading_position, refresh_when_changed, restore_reading, scroll_to_bottom,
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
    /// The view changed height while a request was on its way: fit the window to it once it is answered. A read
    /// again after a change would not do: it grows the window by a page at most.
    refit: RwSignal<bool>,
    /// A window has been given to the page and the frame that puts the reader's place back in it has not come.
    /// Until then where the reader is cannot be told, so no read follows.
    placing: RwSignal<bool>,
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

    /// The chat being read that `read` would take off the page. A reader may scroll while a window is on its way,
    /// so a window asked for to follow the newest chats, or to add a page at the other end, may no longer hold what
    /// they are reading. A reader still following the newest chats goes where the newest chats are.
    fn dropped_from(self, read: &ChatGraphWindow, how: How) -> Option<i64> {
        let following =
            matches!(how, How::Refresh { following: true }) && is_at_pane_bottom(self.root);
        if matches!(how, How::Open { .. })
            || following
            || self.opening.try_get_untracked() == Some(true)
        {
            return None;
        }
        let reading = reading_position(&pane_of(self.root)?)?.chat_id;
        (!read.chats.iter().any(|chat| chat.chat_id == reading)).then_some(reading)
    }

    /// Show the reply to request `id`; one that is not the request on its way is dropped.
    fn take(self, id: u64, read: ChatGraphWindow, how: How) {
        // A window without what is being read is dropped, and one around it is read instead.
        if let Some(reading) = self.dropped_from(&read, how) {
            if self.state.try_update(|state| state.discard(id)) == Some(true) {
                self.read_around(reading);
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
        // After the frame asked for above, which puts the reader's place back.
        self.placing.try_set(true);
        request_animation_frame(move || self.placed());
    }

    /// The window is on the page and the reader's place in it: make the read that was waiting, if one was.
    fn placed(self) {
        self.placing.try_set(false);
        // Either reads the window as it is now; a resize also gives it its new size.
        let stale = self.stale.try_update(std::mem::take) == Some(true);
        if self.refit.try_update(std::mem::take) == Some(true) {
            self.resize();
        } else if stale {
            self.refresh();
        }
    }

    /// Read the window around a chat on screen, which stays where it is.
    fn read_around(self, chat_id: i64) {
        if let Some(ask) = self
            .state
            .try_with_untracked(|state| state.ask_for(Some(chat_id)))
        {
            self.read(ask, How::Extend);
        }
    }

    /// Fit the window to a view that changed height: a reader following the newest chats gets more or fewer of them,
    /// and any other a window around what they are reading.
    fn resize(self) {
        if self.busy() {
            self.refit.try_set(true);
            return;
        }
        // A view that grew is scrolled to the end of what is loaded, which is following only at the newest chats.
        let following = self.state.try_with_untracked(ChatGraphState::at_newest) == Some(true)
            && is_at_pane_bottom(self.root);
        match pane_of(self.root).and_then(|pane| reading_position(&pane)) {
            Some(reading) if !following => self.read_around(reading.chat_id),
            _ => {
                if let Some(ask) = self.state.try_with_untracked(|state| state.ask_for(None)) {
                    self.read(ask, How::Refresh { following });
                }
            }
        }
    }

    /// Whether a read must wait: one is on its way, or its window is not yet in place.
    fn busy(self) -> bool {
        self.placing.try_get_untracked() != Some(false)
            || self.state.try_with_untracked(ChatGraphState::loading) != Some(false)
    }

    /// The page to read if the reader is at an end of the window with more beyond it.
    fn page_wanted(self) -> Option<Ask> {
        // A graph still opening has not been scrolled to where it opens.
        if self.opening.try_get_untracked() != Some(false) {
            return None;
        }
        let pane = pane_of(self.root)?;
        let (older, newer) = ends_shown(&pane);
        self.state.try_with_untracked(|state| {
            let older = older.then(|| state.older_ask()).flatten();
            older.or_else(|| newer.then(|| state.newer_ask()).flatten())
        })?
    }

    /// Read the window again, after a change of game data.
    fn refresh(self) {
        if self.busy() {
            self.stale.try_set(true);
            return;
        }
        // A reader at an end with more beyond it is asking for that page, which is as new as a read again would be.
        // It goes first: while changes keep coming, a read again is always waiting, and scrolling would never load.
        if let Some(ask) = self.page_wanted() {
            self.read(ask, How::Extend);
            return;
        }
        // A reader who has not scrolled yet is about to be at the bottom, as a reader at it is.
        let following =
            self.opening.try_get_untracked() == Some(true) || is_at_pane_bottom(self.root);
        let Some(ask) = self
            .state
            .try_with_untracked(|state| state.refresh_ask(following))
        else {
            return;
        };
        self.read(ask, How::Refresh { following });
    }

    /// Scroll to a linked chat, or to the newest chats at the bottom; with an `offset`, to where the chat was.
    fn show(self, linked: Option<i64>, offset: Option<i32>) {
        self.opening.try_set(true);
        let opening = self.opening;
        let root = self.root;
        let Some(chat_id) = linked else {
            let newest = self.state.try_with_untracked(ChatGraphState::newest_drawn);
            scroll_to_bottom(root, move || {
                if let (Some(scroller), Some(Some(newest))) = (pane_of(root), newest) {
                    reveal_dot(&scroller, newest);
                }
                opening.try_set(false);
            });
            return;
        };
        // Once the page has drawn it.
        request_animation_frame(move || {
            if let Ok(Some(label)) =
                document().query_selector(&format!("[data-chat=\"{chat_id}\"]"))
            {
                label.scroll_into_view();
            }
            if let Some(offset) = offset {
                restore_reading(root, GraphAnchor { chat_id, offset });
            }
            if let Some(scroller) = pane_of(root) {
                reveal_dot(&scroller, chat_id);
            }
            opening.try_set(false);
        });
    }
}

/// Scrolls the graph sideways, if it must, so that a chat's dot is in view and not under the labels pinned over a
/// wide drawing. Only opening the graph at a chat does this: it never moves a reader sideways afterwards.
fn reveal_dot(scroller: &web_sys::Element, chat_id: i64) {
    let find = |selector: &str| scroller.query_selector(selector).ok().flatten();
    let (Some(dot), Some(labels)) = (
        find(&format!("[data-node-chat=\"{chat_id}\"]")),
        find("[data-chat-graph-labels]"),
    ) else {
        return;
    };
    let dot = dot.get_bounding_client_rect();
    let from = scroller.get_bounding_client_rect().left();
    let to = labels.get_bounding_client_rect().left();
    if dot.left() < from || dot.right() > to {
        let aside = (dot.left() + dot.right() - from - to) / 2.0;
        scroller.set_scroll_left(scroller.scroll_left() + aside as i32);
    }
}

#[component]
pub(super) fn ChatGraphView(
    world_id: i64,
    selection: RwSignal<Option<InspectSelection>>,
    changed: RwSignal<u64>,
    restore: RwSignal<Option<GraphAnchor>>,
    /// Told the graph's scroll area when scrolling it ends, so that what is being read can be remembered.
    scrolled: Callback<web_sys::Element>,
) -> impl IntoView {
    let graph = Graph {
        world_id,
        state: RwSignal::new_local(ChatGraphState::default()),
        drawing: RwSignal::new(Drawing::default()),
        root: NodeRef::new(),
        error: RwSignal::new(None),
        stale: RwSignal::new(false),
        refit: RwSignal::new(false),
        placing: RwSignal::new(false),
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
    // Whether the view has been measured, which says how many rows a window holds.
    let sized = RwSignal::new(false);
    watch_height(root, error, move |height, previous| {
        if let Some(previous) = previous {
            keep_at_bottom(root, previous);
        }
        let changed = state.try_update(|state| state.fit(height)) == Some(true);
        if sized.try_get_untracked() == Some(false) {
            sized.try_set(true);
        } else if changed {
            graph.resize();
        }
    });
    Effect::new(move |_| {
        let linked = wanted();
        if !sized.get() || loading.get() || asked_for.get_untracked() == Some(linked) {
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
                state.with_untracked(|state| state.ask_for(target)),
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
        // Fills the pane below its controls.
        <div class="flex min-h-48 flex-1 flex-col gap-2 text-sm">
            <p class="font-semibold">"GM chats, oldest first"</p>
            {move || error.get().map(|message| view! { <p class="text-error">{message}</p> })}
            // Always there, so that its coming and going moves nothing below it.
            <p role="status" class="h-5">{move || loading.get().then_some("Loading chats")}</p>
            {move || graph.missing.get().map(|chat_id| view! { <p class="text-error">{format!("Chat {chat_id} is not in the graph.")}</p> })}
            // The graph's one scroll area, both ways, so its scrollbars are on screen wherever in it the reader is.
            <div
                node_ref=root
                class="min-h-0 flex-1 overflow-auto [container-type:inline-size]"
                data-scrollport
                data-chat-graph-scroll
                on:scrollend=move |_| {
                    if let Some(scroller) = pane_of(root) {
                        scrolled.run(scroller);
                    }
                }
            >
                // Stuck to the left, so that scrolling sideways does not take a sentinel out of view.
                <div node_ref=older_sentinel class="sticky left-0 h-px" aria-hidden="true"></div>
                <ChatGraphDrawing drawing selection/>
                <div node_ref=newer_sentinel class="sticky left-0 h-px" aria-hidden="true"></div>
            </div>
        </div>
    }
}

/// Calls `changed` with the height of `element` once it is laid out, and whenever that changes, while it has one (a
/// hidden view has none), along with the height it had before.
fn watch_height(
    element: NodeRef<leptos::html::Div>,
    error: RwSignal<Option<String>>,
    changed: impl Fn(i32, Option<i32>) + Clone + 'static,
) {
    // The observer and its callback live and die together, as in `watch_sentinel`.
    type Watching = (web_sys::ResizeObserver, Closure<dyn FnMut()>);
    let watching = StoredValue::new_local(None::<Watching>);
    on_cleanup(move || {
        watching.try_update_value(|watching| {
            if let Some((observer, _callback)) = watching.take() {
                observer.disconnect();
            }
        });
    });
    Effect::new(move |_| {
        let Some(element) = element.get() else {
            return;
        };
        let changed = changed.clone();
        let watched: web_sys::Element = element.clone().into();
        let mut previous = None;
        let callback = Closure::<dyn FnMut()>::new(move || {
            let height = watched.client_height();
            if height > 0 {
                changed(height, previous.replace(height));
            }
        });
        match web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(observer) => {
                observer.observe(&element);
                watching.set_value(Some((observer, callback)));
            }
            Err(failure) => error.set(Some(format!(
                "Could not watch the graph's size: {failure:?}"
            ))),
        }
    });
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
        // One row, as wide as the drawing and the labels together and never narrower than the scroll area.
        <div class="flex w-max min-w-full font-mono text-xs" data-chat-graph>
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
            // Wide enough to read (16rem, or half a narrow scroll area), or all the drawing leaves, and stuck to the
            // right edge: over the far side of a drawing wider than the rest, which scrolling sideways brings out.
            <div class="sticky right-0 w-[min(16rem,50cqw)] shrink-0 grow bg-base-100" data-chat-graph-labels>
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
