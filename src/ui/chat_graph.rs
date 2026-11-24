//! Developer Mode's chat graph: the world's GM chats and how they continue one another, drawn as an SVG
//! next to each chat's label and paged as the developer scrolls (design.md's "Developer navigation").
//!
//! The browser keeps the loaded chats and their layout (`ChatGraphState`), so nothing about the drawing is
//! stored on the server. The oldest chat is at the top and the newest at the bottom, as in a chat: the view opens
//! scrolled to the bottom, older chats load as the top is reached, and chats made while the view is open are
//! added at the bottom. Every cell of the drawing writes its joins onto its SVG group (`data-joins`), so the
//! lanes can be traced from the page itself. Selecting a chat opens its history in the same pane.

use std::collections::HashMap;

use leptos::prelude::*;

use super::{
    InspectSelection, fetch_json,
    refresh::{adding_above, following_bottom, refresh_when_changed, scroll_to_bottom},
    sentinel::watch_sentinel,
};
use crate::{
    chat_graph_layout::{CELL_HEIGHT, CELL_WIDTH, ChatGraphRow, grid, trace},
    chat_graph_state::{ChatGraphState, DrawnChat, edge_group, group_color},
    inspection::{ChatGraphPage, ChatGraphUpdate},
};

/// Ask for the chats made since the newest one held, and for the chats held that were current as they are now,
/// and merge the reply in; while more chats are newer, ask again. A pane at its bottom follows the new chats.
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
                following_bottom(root, || {
                    state.try_update(|state| state.apply_updates(update));
                });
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
    let root = NodeRef::<leptos::html::Div>::new();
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
                adding_above(root, || {
                    state.try_update(|state| state.add_older(request, page));
                });
            },
            load_error,
        );
    };
    // Chats made since the view opened are added below as they are made.
    scroll_to_bottom(root);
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
            <p class="font-semibold">"GM chats, oldest first"</p>
            <div node_ref=sentinel class="h-px" aria-hidden="true"></div>
            {move || more().map(|_| view! {
                <button class="btn btn-outline btn-sm self-start" disabled=move || loading.get() on:click=move |_| load_older()>
                    "Load older chats"
                </button>
            })}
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
        </div>
    }
}

/// How tall one line of the drawing is, and so of each label beside it, in `rem`. A cell is
/// [`CELL_WIDTH`] by [`CELL_HEIGHT`] drawing units, sixteen to the `rem`.
const LINE_REM: f32 = 1.5;

/// The colour of a chat's own dot: every chat the same, so the colours of the lines are the groups.
const CHAT_COLOR: &str = "gray";

/// The drawing of every loaded chat, with each chat's label beside it. The layout is made newest first; the
/// drawing is turned over so the oldest chat is at the top, and the labels follow it. Each line is in the
/// colour of the group that travels along it (`edge_group`), so a group can be followed down the drawing.
#[component]
fn ChatGraphDrawing(
    drawn: Vec<DrawnChat>,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let rows: Vec<ChatGraphRow> = drawn.iter().map(|drawn| drawn.row.clone()).collect();
    let traced = match trace(&rows) {
        Ok(traced) => traced,
        Err(error) => {
            return view! { <p class="text-error">{format!("The chat graph could not be drawn: {error}")}</p> }
                .into_any();
        }
    };
    let cells = grid(&rows);
    let columns = cells.iter().map(Vec::len).max().unwrap_or(0);
    let lines = cells.len();
    let group_of_chat: HashMap<i64, i64> = drawn
        .iter()
        .map(|drawn| (drawn.row.chat_id, drawn.group_id))
        .collect();
    // How many chats each chat continues, and how many continue it: a chat with several of either is a merge or a split.
    let sources_of: HashMap<i64, usize> = traced
        .sources
        .iter()
        .map(|(chat, sources)| (*chat, sources.len()))
        .collect();
    let mut successors_of: HashMap<i64, usize> = HashMap::new();
    for source in traced.sources.values().flatten() {
        *successors_of.entry(*source).or_default() += 1;
    }
    // The chat whose node is on each line.
    let mut chat_of_line = vec![None; lines];
    let mut line = 0;
    for drawn in &drawn {
        chat_of_line[line] = Some(drawn.row.chat_id);
        line += drawn.row.lines.len();
    }
    let drawing = cells
        .iter()
        .enumerate()
        .flat_map(|(y, line)| line.iter().enumerate().map(move |(x, cell)| (y, x, *cell)))
        .filter(|(_, _, cell)| cell.node || !cell.joins().is_empty())
        .map(|(y, x, cell)| {
            let chat = if cell.node { chat_of_line[y] } else { None };
            let dot = chat.map(|_| {
                view! { <circle cx=CELL_WIDTH / 2 cy=CELL_HEIGHT / 2 r="4.5" fill=CHAT_COLOR stroke="none"/> }
            });
            let segments = cell
                .svg_segments()
                .into_iter()
                .map(|(join, path)| {
                    let color = traced.edge.get(&(y, x, join)).map_or_else(
                        || CHAT_COLOR.to_string(),
                        |&(newer, older)| {
                            group_color(edge_group(
                                (group_of_chat[&newer], group_of_chat[&older]),
                                (sources_of[&newer], successors_of.get(&older).copied().unwrap_or(0)),
                            ))
                        },
                    );
                    view! { <path d=path stroke=color data-join=join/> }
                })
                .collect_view();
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
                    {segments}
                    {dot}
                </g>
            }
        })
        .collect_view();
    let labels = drawn
        .into_iter()
        .rev()
        .map(|drawn| view! { <ChatGraphLabel drawn selection/> })
        .collect_view();
    let width = columns as u32 * CELL_WIDTH;
    view! {
        <div class="flex font-mono text-xs" data-chat-graph>
            <svg
                class="shrink-0"
                viewBox=format!("0 0 {width} {}", lines as u32 * CELL_HEIGHT)
                style=format!("width: {}rem; height: {}rem", width as f32 / CELL_WIDTH as f32, lines as f32 * LINE_REM)
                fill="none"
                stroke-width="2"
                stroke-linecap="round"
            >
                <g transform=format!("translate(0 {}) scale(1 -1)", lines as u32 * CELL_HEIGHT)>
                    {drawing}
                </g>
            </svg>
            <div class="min-w-0 flex-1">{labels}</div>
        </div>
    }
    .into_any()
}

/// A chat's label, which opens its history, and a blank for each further line of its row so the labels
/// stay level with the drawing. The drawing is turned over, so a row's node is on its last line.
#[component]
fn ChatGraphLabel(
    drawn: DrawnChat,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let row = drawn.row;
    let chat_id = row.chat_id;
    let label = row.label.clone();
    let blanks = (1..row.lines.len())
        .map(|_| view! { <div class="h-6"></div> })
        .collect_view();
    view! {
        {blanks}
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
            title=label
            on:click=move |_| selection.set(Some(InspectSelection::History {
                chat_id,
                entry_id: None,
            }))
        >
            {row.label}
        </button>
    }
}
