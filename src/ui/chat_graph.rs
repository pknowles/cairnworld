//! Developer Mode's chat graph: the world's GM chats and how they continue one another, drawn as an SVG
//! next to each chat's label and paged as the developer scrolls (design.md's "Developer navigation").
//!
//! The browser keeps the loaded pages and one streaming layout (`ChatGraphLayout`), so nothing about
//! the drawing is stored on the server. Every cell of the drawing writes its joins onto its SVG group
//! (`data-joins`), so the lanes can be traced from the page itself. Selecting a chat opens its history
//! in the same pane.

use leptos::prelude::*;
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{IntersectionObserver, IntersectionObserverEntry};

use super::{InspectSelection, fetch_json};
use crate::{
    chat_graph_layout::{CELL_HEIGHT, CELL_WIDTH, ChatGraphLayout, ChatGraphRow, grid},
    inspection::{ChatGraphNode, ChatGraphPage, InteractionGroupLabel},
};

/// One drawn chat and the agent that opens its history.
#[derive(Clone)]
struct DrawnChat {
    row: ChatGraphRow,
    agent_id: i64,
}

/// What the row of a chat says about it, beside the drawing.
fn chat_label(node: &ChatGraphNode) -> String {
    let players = if node.participants.players == 1 {
        "1 player".to_string()
    } else {
        format!("{} players", node.participants.players)
    };
    format!(
        "chat {}  group {}  {players}, {} characters{}",
        node.chat_id,
        node.interaction_group_id,
        node.participants.total,
        if node.current { "  (current)" } else { "" }
    )
}

#[component]
pub(super) fn ChatGraphView(
    world_id: i64,
    initial: ChatGraphPage,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let layout = StoredValue::new_local(ChatGraphLayout::new());
    let rows = RwSignal::new(Vec::<DrawnChat>::new());
    let groups = RwSignal::new(Vec::<InteractionGroupLabel>::new());
    let snapshot = RwSignal::new(initial.snapshot);
    let next_before = RwSignal::new(None::<i64>);
    let loading = RwSignal::new(false);
    let load_error = RwSignal::new(None::<String>);
    // A failed request ends the wait, so the button can ask again.
    Effect::new(move |_| {
        if load_error.get().is_some() {
            loading.set(false);
        }
    });

    // Draw a page after the pages already drawn: pages arrive newest first, each chat after every chat
    // that continues it, which is the order the layout needs.
    let add_page = move |page: ChatGraphPage| {
        let drawn = page
            .nodes
            .iter()
            .map(|node| {
                let sources: Vec<i64> = node.sources.iter().map(|source| source.chat_id).collect();
                let row = layout
                    .try_update_value(|layout| {
                        layout.push(node.chat_id, &sources, chat_label(node))
                    })
                    .expect("the graph layout lives as long as the view");
                DrawnChat {
                    row,
                    agent_id: node.agent_id,
                }
            })
            .collect::<Vec<_>>();
        rows.update(|rows| rows.extend(drawn));
        groups.update(|known| {
            for group in page.groups {
                if !known
                    .iter()
                    .any(|other| other.interaction_group_id == group.interaction_group_id)
                {
                    known.push(group);
                }
            }
            known.sort_by_key(|group| group.interaction_group_id);
        });
        next_before.set(page.next_before);
    };
    add_page(initial);

    let load_older = move || {
        let Some(before) = next_before.get_untracked() else {
            return;
        };
        if loading.get_untracked() {
            return;
        }
        loading.set(true);
        fetch_json(
            format!(
                "/world/{world_id}/inspect/chats?snapshot={}&before={before}",
                snapshot.get_untracked()
            ),
            "older chats",
            move |page: ChatGraphPage| {
                add_page(page);
                loading.set(false);
            },
            load_error,
        );
    };
    // Chats made since the view opened are not in its pages: refreshing starts a new snapshot rather
    // than inserting them above a layout that is partly drawn.
    let refresh = move |_| {
        fetch_json(
            format!("/world/{world_id}/inspect/chats"),
            "chat graph",
            move |page: ChatGraphPage| {
                layout.set_value(ChatGraphLayout::new());
                rows.set(Vec::new());
                groups.set(Vec::new());
                snapshot.set(page.snapshot);
                add_page(page);
            },
            load_error,
        );
    };

    let sentinel = NodeRef::<leptos::html::Div>::new();
    watch_sentinel(sentinel, next_before, loading, load_older, load_error);

    view! {
        <div class="flex flex-col gap-2 text-sm">
            <div class="flex items-center gap-2">
                <p class="font-semibold">"Chats"</p>
                <button class="btn btn-outline btn-xs" on:click=refresh>"Refresh"</button>
            </div>
            <ul class="text-xs text-base-content/70">
                {move || groups.get().into_iter().map(|group| view! {
                    <li>{format!("group {}: {}", group.interaction_group_id, group.interaction_group_name)}</li>
                }).collect_view()}
            </ul>
            {move || load_error.get().map(|error| view! { <p class="text-error">{error}</p> })}
            {move || view! { <ChatGraphDrawing drawn=rows.get() selection/> }}
            <div node_ref=sentinel class="h-px" aria-hidden="true"></div>
            {move || next_before.get().map(|_| view! {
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

/// The drawing of every loaded chat, with each chat's label beside it.
#[component]
fn ChatGraphDrawing(
    drawn: Vec<DrawnChat>,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let rows: Vec<ChatGraphRow> = drawn.iter().map(|drawn| drawn.row.clone()).collect();
    let cells = grid(&rows);
    let columns = cells.iter().map(Vec::len).max().unwrap_or(0);
    let lines = cells.len();
    // The chat whose node is on each line.
    let mut chat_of_line = vec![None; lines];
    let mut line = 0;
    for row in &rows {
        chat_of_line[line] = Some(row.chat_id);
        line += row.lines.len();
    }
    let drawing = cells
        .iter()
        .enumerate()
        .flat_map(|(y, line)| line.iter().enumerate().map(move |(x, cell)| (y, x, *cell)))
        .filter(|(_, _, cell)| cell.node || !cell.joins().is_empty())
        .map(|(y, x, cell)| {
            let chat = if cell.node { chat_of_line[y] } else { None };
            let dot = cell.node.then(|| {
                view! { <circle cx=CELL_WIDTH / 2 cy=CELL_HEIGHT / 2 r="4.5" fill="currentColor" stroke="none"/> }
            });
            view! {
                <g
                    transform=format!("translate({} {})", x as u32 * CELL_WIDTH, y as u32 * CELL_HEIGHT)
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
    view! {
        <div class="flex font-mono text-xs" data-chat-graph>
            <svg
                class="shrink-0 text-base-content"
                viewBox=format!("0 0 {} {}", columns as u32 * CELL_WIDTH, lines as u32 * CELL_HEIGHT)
                style=format!("width: {columns}rem; height: {}rem", lines as f32 * LINE_REM)
                fill="none"
                stroke="currentColor"
                stroke-width="2"
                stroke-linecap="round"
            >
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
    let DrawnChat { row, agent_id } = drawn;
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

/// Load the next page whenever `sentinel` is on screen. The observer is made again after each page, so a
/// sentinel that is still on screen asks for the page after it.
fn watch_sentinel(
    sentinel: NodeRef<leptos::html::Div>,
    more: RwSignal<Option<i64>>,
    loading: RwSignal<bool>,
    load: impl Fn() + Clone + 'static,
    error: RwSignal<Option<String>>,
) {
    let observer: std::rc::Rc<std::cell::RefCell<Option<IntersectionObserver>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    Effect::new(move |_| {
        let (Some(element), Some(_)) = (sentinel.get(), more.get()) else {
            return;
        };
        if let Some(old) = observer.borrow_mut().take() {
            old.disconnect();
        }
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
                *observer.borrow_mut() = Some(created);
            }
            Err(failure) => error.set(Some(format!(
                "Could not watch for older chats: {failure:?}"
            ))),
        }
    });
}
