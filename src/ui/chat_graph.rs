//! Developer Mode's chat graph: the world's GM chats and how they continue one another, drawn like
//! `git log --graph` and paged as the developer scrolls (design.md's "Developer navigation").
//!
//! The browser keeps the loaded pages and one streaming layout (`ChatGraphLayout`), so nothing about
//! the drawing is stored on the server. Selecting a chat opens its history in the same pane.

use leptos::prelude::*;
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{IntersectionObserver, IntersectionObserverEntry};

use super::{InspectSelection, fetch_json};
use crate::{
    chat_graph_layout::{ChatGraphLayout, ChatGraphRow},
    inspection::{ChatGraphNode, ChatGraphPage, InteractionGroupLabel},
};

/// One drawn chat and the agent that opens its history.
#[derive(Clone)]
struct DrawnChat {
    row: ChatGraphRow,
    agent_id: i64,
}

/// What the row of a chat says about it, after the graph lines.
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
            <div class="font-mono text-xs leading-tight" data-chat-graph>
                {move || rows.get().into_iter().map(|drawn| view! { <ChatGraphRowView drawn selection/> }).collect_view()}
            </div>
            <div node_ref=sentinel class="h-px" aria-hidden="true"></div>
            {move || next_before.get().map(|_| view! {
                <button class="btn btn-outline btn-sm self-start" disabled=move || loading.get() on:click=move |_| load_older()>
                    "Load older chats"
                </button>
            })}
        </div>
    }
}

/// A chat's line, which opens its history, and the connector lines under it.
#[component]
fn ChatGraphRowView(
    drawn: DrawnChat,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let DrawnChat { row, agent_id } = drawn;
    let chat_id = row.chat_id;
    let chat_line = row.chat_line().to_string();
    let connectors = row
        .connector_lines()
        .map(|line| view! { <div class="whitespace-pre">{line.to_string()}</div> })
        .collect_view();
    view! {
        <div>
            <button
                class="block w-full whitespace-pre text-left hover:bg-base-200"
                data-chat=chat_id
                on:click=move |_| selection.set(Some(InspectSelection::AgentHistory {
                    agent_id,
                    chat_id: Some(chat_id),
                    entry_id: None,
                }))
            >
                {chat_line}
            </button>
            {connectors}
        </div>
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
