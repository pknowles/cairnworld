//! Developer Mode's chat graph: the world's GM chats and how they continue one another, drawn as an SVG
//! next to each chat's label and paged as the developer scrolls (design.md's "Developer navigation").
//!
//! The browser keeps the loaded pages and one streaming layout (`ChatGraphState`), so nothing about
//! the drawing is stored on the server. Every cell of the drawing writes its joins onto its SVG group
//! (`data-joins`), so the lanes can be traced from the page itself. Selecting a chat opens its history
//! in the same pane.

use std::collections::HashMap;

use leptos::prelude::*;
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{IntersectionObserver, IntersectionObserverEntry};

use super::{InspectSelection, fetch_json};
use crate::{
    chat_graph_layout::{CELL_HEIGHT, CELL_WIDTH, ChatGraphRow, grid, group_bars},
    chat_graph_state::{ChatGraphState, DrawnChat, group_color},
    inspection::ChatGraphPage,
};

#[component]
pub(super) fn ChatGraphView(
    world_id: i64,
    initial: ChatGraphPage,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    // The loaded pages and the rule for which responses still belong to them live in `ChatGraphState`.
    // A reply can arrive after the pane shows another view; `try_update` then gives `None` and the reply
    // is dropped, because the state is gone with the view.
    let state = RwSignal::new_local(ChatGraphState::new(initial));
    let loading = RwSignal::new(false);
    let load_error = RwSignal::new(None::<String>);
    // A failed request ends the wait, so the button can ask again.
    Effect::new(move |_| {
        if load_error.get().is_some() {
            loading.set(false);
        }
    });

    let load_older = move || {
        let Some((before, snapshot, asked_in)) = state.with_untracked(|state| {
            state
                .next_before
                .map(|before| (before, state.snapshot, state.generation()))
        }) else {
            return;
        };
        if loading.get_untracked() {
            return;
        }
        loading.set(true);
        fetch_json(
            format!("/world/{world_id}/inspect/chats?snapshot={snapshot}&before={before}"),
            "older chats",
            move |page: ChatGraphPage| {
                if state.try_update(|state| state.add_older(asked_in, page)) == Some(true) {
                    loading.set(false);
                }
            },
            load_error,
        );
    };
    // Chats made since the view opened are not in its pages: refreshing starts a new snapshot rather
    // than inserting them above a layout that is partly drawn.
    let refresh = move |_| {
        let asked_in = state.try_update(ChatGraphState::begin_refresh);
        loading.set(false);
        fetch_json(
            format!("/world/{world_id}/inspect/chats"),
            "chat graph",
            move |page: ChatGraphPage| {
                if let Some(asked_in) = asked_in {
                    state.try_update(|state| state.finish_refresh(asked_in, page));
                }
            },
            load_error,
        );
    };

    let more = move || state.with(|state| state.next_before);
    let sentinel = NodeRef::<leptos::html::Div>::new();
    watch_sentinel(sentinel, more, loading, load_older, load_error);

    view! {
        <div class="flex flex-col gap-2 text-sm">
            <div class="flex items-center gap-2">
                <p class="font-semibold">"Chats"</p>
                <button class="btn btn-outline btn-xs" on:click=refresh>"Refresh"</button>
            </div>
            <ul class="text-xs text-base-content/70">
                {move || state.with(|state| state.groups.clone()).into_iter().map(|group| view! {
                    <li class="flex items-center gap-1">
                        <span
                            class="inline-block h-2 w-2 rounded-sm"
                            data-group-swatch=group.interaction_group_id
                            style=format!("background: {}", group_color(group.interaction_group_id))
                        ></span>
                        {format!("group {}: {}", group.interaction_group_id, group.interaction_group_name)}
                    </li>
                }).collect_view()}
            </ul>
            {move || load_error.get().map(|error| view! { <p class="text-error">{error}</p> })}
            {move || view! { <ChatGraphDrawing drawn=state.with(|state| state.rows.clone()) selection/> }}
            <div node_ref=sentinel class="h-px" aria-hidden="true"></div>
            {move || more().map(|_| view! {
                <button class="btn btn-outline btn-sm self-start" disabled=move || loading.get() on:click=move |_| load_older()>
                    "Load older chats"
                </button>
            })}
        </div>
    }
}

/// How tall one line of the drawing is, and so of each label beside it, in `rem`. A cell is
/// [`CELL_WIDTH`] by [`CELL_HEIGHT`] drawing units, sixteen to the `rem`.
const LINE_REM: f32 = 1.5;

/// The width of one track of group containers, in drawing units, and how far a bar is inset from the
/// edges of its lines.
const TRACK_WIDTH: u32 = 8;
const BAR_WIDTH: u32 = 4;
const BAR_INSET: u32 = 4;

/// The drawing of every loaded chat, with each chat's label beside it. A strip of group containers runs
/// down the left: one bar for each group, from its newest loaded chat to its oldest, in the group's colour.
#[component]
fn ChatGraphDrawing(
    drawn: Vec<DrawnChat>,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let rows: Vec<ChatGraphRow> = drawn.iter().map(|drawn| drawn.row.clone()).collect();
    let cells = grid(&rows);
    let columns = cells.iter().map(Vec::len).max().unwrap_or(0);
    let lines = cells.len();
    // The chat whose node is on each line, and each chat's group and node line for the containers.
    let mut chat_of_line = vec![None; lines];
    let mut group_of_chat = HashMap::new();
    let mut chat_lines = Vec::new();
    let mut line = 0;
    for drawn in &drawn {
        chat_of_line[line] = Some(drawn.row.chat_id);
        group_of_chat.insert(drawn.row.chat_id, drawn.group_id);
        chat_lines.push((drawn.group_id, line));
        line += drawn.row.lines.len();
    }
    let bars = group_bars(&chat_lines);
    let tracks = bars
        .iter()
        .map(|bar| bar.track as u32 + 1)
        .max()
        .unwrap_or(0);
    let lanes_x = tracks * TRACK_WIDTH;
    let containers = bars
        .iter()
        .map(|bar| {
            view! {
                <rect
                    data-group-bar=bar.group
                    data-from-line=bar.from_line
                    data-to-line=bar.to_line
                    x=bar.track as u32 * TRACK_WIDTH + (TRACK_WIDTH - BAR_WIDTH) / 2
                    y=bar.from_line as u32 * CELL_HEIGHT + BAR_INSET
                    width=BAR_WIDTH
                    height=(bar.to_line - bar.from_line + 1) as u32 * CELL_HEIGHT - 2 * BAR_INSET
                    rx="2"
                    fill=group_color(bar.group)
                    stroke="none"
                />
            }
        })
        .collect_view();
    let drawing = cells
        .iter()
        .enumerate()
        .flat_map(|(y, line)| line.iter().enumerate().map(move |(x, cell)| (y, x, *cell)))
        .filter(|(_, _, cell)| cell.node || !cell.joins().is_empty())
        .map(|(y, x, cell)| {
            let chat = if cell.node { chat_of_line[y] } else { None };
            let dot = chat.map(|chat| {
                let color = group_color(group_of_chat[&chat]);
                view! { <circle cx=CELL_WIDTH / 2 cy=CELL_HEIGHT / 2 r="4.5" fill=color stroke="none"/> }
            });
            view! {
                <g
                    transform=format!("translate({} {})", lanes_x + x as u32 * CELL_WIDTH, y as u32 * CELL_HEIGHT)
                    data-x=x
                    data-y=y
                    data-joins=cell.joins().join(" ")
                    data-node-chat=chat
                    data-stub-up=cell.node.then(|| cell.stub_up.to_string())
                    data-stub-down=cell.node.then(|| cell.stub_down.to_string())
                >
                    <path d=cell.svg_path()/>
                    {dot}
                </g>
            }
        })
        .collect_view();
    let labels = drawn
        .into_iter()
        .map(|drawn| view! { <ChatGraphLabel drawn selection/> })
        .collect_view();
    let width = lanes_x + columns as u32 * CELL_WIDTH;
    view! {
        <div class="flex font-mono text-xs" data-chat-graph>
            <svg
                class="shrink-0 text-base-content"
                viewBox=format!("0 0 {width} {}", lines as u32 * CELL_HEIGHT)
                style=format!("width: {}rem; height: {}rem", width as f32 / CELL_WIDTH as f32, lines as f32 * LINE_REM)
                fill="none"
                stroke="currentColor"
                stroke-width="2"
                stroke-linecap="round"
            >
                {containers}
                {drawing}
            </svg>
            <div class="min-w-0 flex-1">{labels}</div>
        </div>
    }
}

/// A chat's label, which opens its history, and a blank for each further line of its row so the labels
/// stay level with the drawing.
#[component]
fn ChatGraphLabel(
    drawn: DrawnChat,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let DrawnChat { row, agent_id, .. } = drawn;
    let chat_id = row.chat_id;
    let blanks = (1..row.lines.len())
        .map(|_| view! { <div class="h-6"></div> })
        .collect_view();
    view! {
        <button
            class="block h-6 w-full truncate whitespace-pre text-left leading-6 hover:bg-base-200"
            data-chat=chat_id
            on:click=move |_| selection.set(Some(InspectSelection::AgentHistory {
                agent_id,
                chat_id: Some(chat_id),
                entry_id: None,
            }))
        >
            {row.label}
        </button>
        {blanks}
    }
}

/// Load the next page whenever `sentinel` is on screen. The observer is made again after each page or
/// refresh, so a sentinel that is still on screen asks for the page after it; `more` must therefore read
/// the whole state, not a deduplicated value such as a memo, which stays quiet when a refresh leaves the
/// next page unchanged.
fn watch_sentinel(
    sentinel: NodeRef<leptos::html::Div>,
    more: impl Fn() -> Option<i64> + 'static,
    loading: RwSignal<bool>,
    load: impl Fn() + Clone + 'static,
    error: RwSignal<Option<String>>,
) {
    // The browser keeps an observer and its callback alive until it is disconnected, so a view that is
    // gone must disconnect it: an intersection afterwards would read signals that no longer exist.
    let observer = StoredValue::new_local(None::<IntersectionObserver>);
    let disconnect = move || {
        observer.try_update_value(|observer| {
            if let Some(observer) = observer.take() {
                observer.disconnect();
            }
        });
    };
    on_cleanup(disconnect);
    Effect::new(move |_| {
        let (Some(element), Some(_)) = (sentinel.get(), more()) else {
            return;
        };
        disconnect();
        let load = load.clone();
        let callback = Closure::<dyn FnMut(js_sys::Array, IntersectionObserver)>::new(
            move |hits: js_sys::Array, _: IntersectionObserver| {
                if hits
                    .iter()
                    .filter_map(|hit| hit.dyn_into::<IntersectionObserverEntry>().ok())
                    .any(|hit| hit.is_intersecting())
                    && !loading.get_untracked()
                {
                    load();
                }
            },
        );
        match IntersectionObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(created) => {
                created.observe(&element);
                callback.forget();
                observer.set_value(Some(created));
            }
            Err(failure) => error.set(Some(format!(
                "Could not watch for older chats: {failure:?}"
            ))),
        }
    });
}
