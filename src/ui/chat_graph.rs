//! Developer Mode's chat graph: the world's GM chats and how they continue one another, drawn as an SVG
//! next to each chat's label and paged as the developer scrolls (design.md's "Developer navigation").
//!
//! The browser keeps the loaded chats and their layout (`ChatGraphState`), so nothing about the drawing is
//! stored on the server. Chats made while the view is open are added above as they are made. Every cell of the drawing writes its joins onto its SVG group
//! (`data-joins`), so the lanes can be traced from the page itself. Selecting a chat opens its history
//! in the same pane.

use std::collections::HashMap;

use leptos::prelude::*;

use super::{
    InspectSelection, fetch_json, refresh::refresh_when_changed, sentinel::watch_sentinel,
};
use crate::{
    chat_graph_layout::{CELL_HEIGHT, CELL_WIDTH, ChatGraphRow, grid, group_bars},
    chat_graph_state::{ChatGraphState, DrawnChat, group_color},
    inspection::{ChatGraphPage, ChatGraphUpdate},
};

/// Ask for the chats made since the newest one held, and for the chats held that were current as they are now,
/// and merge the reply in; while more chats are newer, ask again. Rows added above what the developer has
/// scrolled to keep what is on screen where it is.
fn read_updates(
    world_id: i64,
    state: RwSignal<ChatGraphState, LocalStorage>,
    root: NodeRef<leptos::html::Div>,
    error: RwSignal<Option<String>>,
    busy: RwSignal<bool>,
) {
    let Some((after, current)) =
        state.try_with_untracked(|state| (state.newest(), state.current_ids()))
    else {
        return;
    };
    let current: Vec<String> = current.iter().map(i64::to_string).collect();
    fetch_json(
        format!(
            "/world/{world_id}/inspect/chats/updates?after={after}&current={}",
            current.join(",")
        ),
        "chat graph update",
        move |update: ChatGraphUpdate| {
            let more = update.more;
            if state.try_with_untracked(|state| state.is_news(&update)) == Some(true) {
                let pane = root
                    .try_get_untracked()
                    .flatten()
                    .and_then(|root| root.closest("aside").ok().flatten());
                let before = pane
                    .as_ref()
                    .map(|pane| (pane.scroll_top(), pane.scroll_height()));
                state.try_update(|state| state.apply_updates(update));
                if let (Some(pane), Some((top, height))) = (pane, before)
                    && top > 0
                {
                    // Once the new rows are laid out.
                    request_animation_frame(move || {
                        pane.set_scroll_top(top + pane.scroll_height() - height);
                    });
                }
            }
            if more {
                read_updates(world_id, state, root, error, busy);
            } else {
                busy.try_set(false);
            }
        },
        error,
    );
}

#[component]
pub(super) fn ChatGraphView(
    world_id: i64,
    initial: ChatGraphPage,
    selection: RwSignal<Option<InspectSelection>>,
    changed: RwSignal<u64>,
) -> impl IntoView {
    // The loaded chats, the older page on its way and the rule for which response belongs to the graph all
    // live in `ChatGraphState`. A reply can arrive after the pane shows another view;
    // `try_update` then gives `None` and the reply is dropped, because the state is gone with the view.
    let state = RwSignal::new_local(ChatGraphState::new(initial));
    let loading = Signal::derive(move || state.with(ChatGraphState::loading));
    let load_error = RwSignal::new(None::<String>);
    // A failed request ends the wait, so paging can ask again.
    Effect::new(move |_| {
        if load_error.get().is_some() {
            state.update(ChatGraphState::abandon_requests);
        }
    });

    let load_older = move || {
        let Some(request) = state.try_update(ChatGraphState::ask_older).flatten() else {
            return;
        };
        fetch_json(
            format!(
                "/world/{world_id}/inspect/chats?snapshot={}&before={}",
                request.snapshot, request.before
            ),
            "older chats",
            move |page: ChatGraphPage| {
                state.try_update(|state| state.add_older(request, page));
            },
            load_error,
        );
    };
    // Chats made since the view opened are added above as they are made.
    let root = NodeRef::<leptos::html::Div>::new();
    refresh_when_changed(changed, load_error, move |busy| {
        read_updates(world_id, state, root, load_error, busy);
    });

    // A chat to show: older pages are loaded one after another until it is drawn, then it is scrolled to. Stop,
    // or leaving the view, ends the search.
    let wanted = move || match selection.get() {
        Some(InspectSelection::Chats { chat }) => chat,
        _ => None,
    };
    let seeking = RwSignal::new(wanted().is_some());
    Effect::new(move |_| {
        let Some(chat_id) = wanted() else {
            return;
        };
        let (drawn, older, busy) = state.with(|state| {
            (
                state.draws(chat_id),
                state.next_before.is_some(),
                state.loading(),
            )
        });
        if !seeking.get() || busy {
            return;
        }
        if drawn {
            seeking.set(false);
            // Once the page has drawn it.
            request_animation_frame(move || {
                if let Ok(Some(label)) =
                    document().query_selector(&format!("[data-chat=\"{chat_id}\"]"))
                {
                    label.scroll_into_view();
                }
            });
        } else if older {
            load_older();
        } else {
            seeking.set(false);
        }
    });
    let not_found = move || {
        wanted().filter(|chat_id| {
            state.with(|state| {
                !state.draws(*chat_id) && state.next_before.is_none() && !state.loading()
            })
        })
    };
    let searching = move || {
        wanted()
            .filter(|chat_id| seeking.get() && state.with(|state| !state.draws(*chat_id)))
            .map(|chat_id| (chat_id, state.with(|state| state.rows.len())))
    };

    let more = move || state.with(|state| state.next_before);
    let sentinel = NodeRef::<leptos::html::Div>::new();
    watch_sentinel(
        sentinel,
        move || more().is_some(),
        loading,
        load_older,
        load_error,
        "older chats",
    );

    view! {
        <div node_ref=root class="flex flex-col gap-2 text-sm">
            <p class="font-semibold">"Chats"</p>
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
            {move || searching().map(|(chat_id, loaded)| view! {
                <p class="flex items-center gap-2" role="status">
                    {format!("Finding chat {chat_id}: {loaded} chats loaded so far")}
                    <button class="btn btn-outline btn-xs" on:click=move |_| seeking.set(false)>"Stop"</button>
                </p>
            })}
            {move || not_found().map(|chat_id| view! {
                <p class="text-error">{format!("Chat {chat_id} is not in the graph.")}</p>
            })}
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
    let row = drawn.row;
    let chat_id = row.chat_id;
    let blanks = (1..row.lines.len())
        .map(|_| view! { <div class="h-6"></div> })
        .collect_view();
    view! {
        <button
            class=move || format!(
                "block h-6 w-full truncate whitespace-pre text-left leading-6 hover:bg-base-200 {}",
                if matches!(selection.get(), Some(InspectSelection::Chats { chat: Some(chat) }) if chat == chat_id) {
                    "bg-primary/20 ring-2 ring-primary"
                } else {
                    ""
                },
            )
            data-chat=chat_id
            on:click=move |_| selection.set(Some(InspectSelection::History {
                chat_id,
                entry_id: None,
            }))
        >
            {row.label}
        </button>
        {blanks}
    }
}
