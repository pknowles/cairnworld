//! Developer Mode's chat history: one list of a chat's entries that scrolls and loads in both
//! directions along the server's history path (`/inspect/history`), with a deep link scrolled into view.
//!
//! The list shows the rows the server sends. A chat of a player, an NPC or a role agent is one chat with
//! no source or successor chats, so its rows are only entries; a GM chat's path can pass into another chat,
//! and the server then sends a crossing row, which names the groups and links the alternatives.

use std::rc::Rc;

use leptos::prelude::*;

use super::{
    CompactionCard, ContentBlock, EmptyResponse, InspectSelection, agent_by_chat, agent_info_label,
    fetch_json, message_label, sentinel::watch_sentinel,
};
use crate::{
    chat_graph_state::participants_label,
    inspection::{
        AgentInfo, ChatLink, ChatRelation, Crossing, HistoryCursor, HistoryPage, HistoryRow,
        MessageContent, MessageOrigin, PathWay, RawHistoryEntry, Role,
    },
};

/// A chat's history, opened on `page`. Rows added above keep what is on screen where it is.
#[component]
pub(super) fn HistoryView(
    world_id: i64,
    chat_id: i64,
    page: HistoryPage,
    agents: RwSignal<Vec<AgentInfo>>,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let rows = RwSignal::new(page.rows);
    let earlier = RwSignal::new(page.earlier);
    let later = RwSignal::new(page.later);
    let loading = RwSignal::new(false);
    let load_error = RwSignal::new(None::<String>);
    let list = NodeRef::<leptos::html::Ul>::new();
    let top = NodeRef::<leptos::html::Div>::new();
    let bottom = NodeRef::<leptos::html::Div>::new();
    // A failed request ends the wait.
    Effect::new(move |_| {
        if load_error.get().is_some() {
            loading.set(false);
        }
    });

    // The pane that scrolls this list, so rows added above can keep what is on screen where it is.
    let pane = move || {
        list.get_untracked()
            .and_then(|list| list.closest("aside").ok().flatten())
    };
    // A reply can arrive after the pane shows another view, which drops this view's signals.
    let load = Rc::new(move |cursor: HistoryCursor| {
        loading.set(true);
        let query = serde_json::to_string(&cursor).expect("a history cursor serializes");
        let encoded = js_sys::encode_uri_component(&query);
        let height_before = pane().map(|pane| pane.scroll_height());
        fetch_json(
            format!("/world/{world_id}/inspect/history?after={encoded}"),
            "history page",
            move |page: HistoryPage| {
                match cursor.way {
                    PathWay::Earlier => {
                        rows.try_update(|rows| {
                            rows.splice(0..0, page.rows);
                        });
                        earlier.try_set(page.earlier);
                        if let (Some(pane), Some(before)) = (pane(), height_before) {
                            // Once the new rows are laid out.
                            request_animation_frame(move || {
                                pane.set_scroll_top(
                                    pane.scroll_top() + pane.scroll_height() - before,
                                );
                            });
                        }
                    }
                    PathWay::Later { .. } => {
                        rows.try_update(|rows| rows.extend(page.rows));
                        later.try_set(page.later);
                    }
                }
                loading.try_set(false);
            },
            load_error,
        );
    });

    // Opened at an entry: bring it into view before anything above it loads.
    Effect::new(move |_| {
        if list.get().is_none() {
            return;
        }
        let Some(InspectSelection::History {
            entry_id: Some(entry_id),
            ..
        }) = selection.get_untracked()
        else {
            return;
        };
        if let Some(row) = document().get_element_by_id(&format!("history-entry-{entry_id}")) {
            row.scroll_into_view();
        }
    });

    for (sentinel, cursor) in [(top, earlier), (bottom, later)] {
        let load = load.clone();
        watch_sentinel(
            sentinel,
            move || cursor.get().is_some(),
            loading,
            move || {
                if let Some(cursor) = cursor.get_untracked() {
                    load(cursor);
                }
            },
            load_error,
            "more chat history",
        );
    }

    view! {
        <div class="flex flex-col gap-3">
            <h3 class="text-sm font-semibold">
                {move || agents.with(|agents| format!(
                    "{} chat history",
                    agent_by_chat(chat_id, agents).map_or_else(|| "Loading agent…".to_string(), agent_info_label),
                ))}
            </h3>
            <div class="flex flex-col gap-2">
                <div node_ref=top class="h-px" aria-hidden="true"></div>
                <ul node_ref=list class="flex flex-col gap-1 text-sm">
                    <For
                        each=move || rows.get()
                        key=row_key
                        children=move |row| view! { <HistoryRowView row agents selection/> }
                    />
                </ul>
                <div node_ref=bottom class="h-px" aria-hidden="true"></div>
                {move || loading.get().then(|| view! { <div class="text-center text-xs text-base-content/60">"Loading…"</div> })}
                {move || load_error.get().map(|message| view! {
                    <div class="alert alert-error text-sm">{message}</div>
                })}
            </div>
        </div>
    }
}

/// What identifies a row, so a row already shown is kept and not drawn again when pages are added around it.
fn row_key(row: &HistoryRow) -> String {
    match row {
        HistoryRow::Entry { chat_id, entry } => match entry {
            RawHistoryEntry::Message { id, .. } => format!("message-{chat_id}-{id}"),
            RawHistoryEntry::Summary { id, .. } => format!("summary-{chat_id}-{id}"),
            RawHistoryEntry::Inference { id, .. } => format!("inference-{chat_id}-{id}"),
        },
        HistoryRow::Crossing(crossing) => {
            format!(
                "crossing-{}-{}",
                crossing.earlier_chat_id, crossing.later_chat_id
            )
        }
    }
}

#[component]
fn HistoryRowView(
    row: HistoryRow,
    agents: RwSignal<Vec<AgentInfo>>,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    match row {
        HistoryRow::Entry { chat_id, entry } => {
            view! { <EntryRow chat_id entry agents selection/> }.into_any()
        }
        HistoryRow::Crossing(crossing) => {
            view! { <CrossingRow crossing agents selection/> }.into_any()
        }
    }
}

/// Where the path passes from one chat into the next: the two chats' groups, and a link to every other
/// chat around the crossing, which opens that chat's history.
#[component]
fn CrossingRow(
    crossing: Crossing,
    agents: RwSignal<Vec<AgentInfo>>,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let Crossing {
        earlier_chat_id,
        later_chat_id,
        alternatives,
    } = crossing;
    let name = move |chat_id| agents.with(|agents| chat_name(chat_id, agents));
    view! {
        <li
            class="flex flex-col gap-1 rounded border border-dashed border-info p-2 text-xs"
            data-crossing=format!("{earlier_chat_id}-{later_chat_id}")
        >
            <span class="font-semibold">
                {move || format!("{} continues as {}", name(earlier_chat_id), name(later_chat_id))}
            </span>
            {alternatives.into_iter().map(|link| {
                let ChatLink { chat_id, relation, participants, .. } = link;
                let how = match relation {
                    ChatRelation::Source => "Also merged from",
                    ChatRelation::Successor => "Also split off into",
                };
                view! {
                    <button
                        class="btn btn-outline btn-xs justify-start"
                        data-alternative-chat=chat_id
                        on:click=move |_| selection.set(Some(InspectSelection::History { chat_id, entry_id: None }))
                    >
                        {move || format!("{how} {}, {}", name(chat_id), participants_label(&participants))}
                    </button>
                }
            }).collect_view()}
        </li>
    }
}

/// A chat by number, with the group it is the chat of when it has one.
fn chat_name(chat_id: i64, agents: &[AgentInfo]) -> String {
    match agent_by_chat(chat_id, agents).and_then(|agent| agent.interaction_group_name.as_ref()) {
        Some(group) => format!("chat {chat_id} (group {group})"),
        None => format!("chat {chat_id}"),
    }
}

/// An entry of a chat: its raw messages, with compaction summaries and inference failures where they
/// occurred.
#[component]
fn EntryRow(
    chat_id: i64,
    entry: RawHistoryEntry,
    agents: RwSignal<Vec<AgentInfo>>,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    match entry {
        RawHistoryEntry::Message { id, role, origin, content, reasoning, source_inference_id, answers_tool_execution_id, output_rejected } => view! {
            <HistoryMessageRow id role origin content reasoning source_inference_id answers_tool_execution_id output_rejected chat_id agents selection/>
        }.into_any(),
        RawHistoryEntry::Summary { id, covered_ranges, inference_id, text, reason, retained_messages, cause_inference_id } => view! {
            <li id=format!("history-entry-{id}") class=move || history_entry_class(id, selection)>
                <CompactionCard inference_id cause_inference_id text covered_ranges selection reason retained_messages/>
            </li>
        }.into_any(),
        RawHistoryEntry::Inference { id, history_entry_id, error, aside, running } => view! {
            <HistoryInferenceRow id history_entry_id error aside running selection/>
        }.into_any(),
    }
}

/// A message of the chat. A tool result with nothing in it shows nothing.
#[component]
fn HistoryMessageRow(
    id: i64,
    role: Role,
    origin: MessageOrigin,
    content: MessageContent,
    reasoning: String,
    source_inference_id: Option<i64>,
    answers_tool_execution_id: Option<i64>,
    output_rejected: bool,
    chat_id: i64,
    agents: RwSignal<Vec<AgentInfo>>,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let silent_assistant_response = role == Role::Assistant
        && matches!(&content, MessageContent::Text(text) if text.is_empty());
    let empty_tool_result =
        matches!(&content, MessageContent::ToolResult { content, .. } if content.is_empty());
    if empty_tool_result {
        return ().into_any();
    }
    view! {
        <li id=format!("history-entry-{id}") class=move || history_entry_class(id, selection)>
            <div class="flex flex-wrap items-center gap-2">
                <span class="badge badge-ghost badge-sm">{format!("message {id}")}</span>
                <span class="font-semibold">{move || agents.with(|agents| message_label(role.clone(), origin.clone(), agent_by_chat(chat_id, agents)))}</span>
                {output_rejected.then(|| view! { <span class="badge badge-error badge-sm">"Invalid output rejected - investigate"</span> })}
                {source_inference_id.filter(|_| answers_tool_execution_id.is_none()).map(|inference_id| view! {
                    <button class="badge badge-outline badge-sm" on:click=move |_| selection.set(Some(InspectSelection::Inference(inference_id)))>
                        "View inference"
                    </button>
                })}
            </div>
            {if silent_assistant_response {
                view! { <EmptyResponse/> }.into_any()
            } else {
                view! { <ContentBlock content/> }.into_any()
            }}
            {(!reasoning.is_empty()).then(|| view! {
                <details class="text-base-content/60">
                    <summary class="cursor-pointer select-none">"Model working text (not sent to the player)"</summary>
                    <p class="mt-1 whitespace-pre-wrap">{reasoning}</p>
                </details>
            })}
        </li>
    }.into_any()
}

/// An inference started in the chat: while it runs, a side inference whose reply never entered
/// the chat, or a failure. A finished one that did enter the chat shows nothing here.
#[component]
fn HistoryInferenceRow(
    id: i64,
    history_entry_id: i64,
    error: Option<String>,
    aside: Option<MessageContent>,
    running: bool,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    if running {
        return view! {
            <li class="flex items-center gap-2 text-sm text-base-content/60" role="status">
                <span class="loading loading-dots loading-sm" aria-hidden="true"></span>
                <button class="badge badge-outline badge-sm" on:click=move |_| selection.set(Some(InspectSelection::Inference(id)))>
                    "View inference"
                </button>
            </li>
        }.into_any();
    }
    if let Some(content) = aside {
        return view! {
            <li class=move || format!("rounded border border-dashed border-warning p-2 {}", if history_entry_selected(history_entry_id, selection) { "ring-2 ring-primary" } else { "" })>
                <div class="flex flex-wrap items-center gap-2">
                    <span class="badge badge-warning badge-sm" title="Not part of this agent's chat: the agent does not see it in later calls.">"Side inference - not in chat"</span>
                    <button class="badge badge-outline badge-sm" on:click=move |_| selection.set(Some(InspectSelection::Inference(id)))>
                        "View inference"
                    </button>
                </div>
                <ContentBlock content/>
            </li>
        }.into_any();
    }
    let Some(error) = error else {
        return ().into_any();
    };
    view! {
        <li class=move || format!("alert alert-error text-sm {}", if history_entry_selected(history_entry_id, selection) { "ring-2 ring-primary" } else { "" })>
            <button class="badge badge-outline badge-sm" on:click=move |_| selection.set(Some(InspectSelection::Inference(id)))>
                "View inference"
            </button>
            <span>{error}</span>
        </li>
    }.into_any()
}

fn history_entry_selected(id: i64, selection: RwSignal<Option<InspectSelection>>) -> bool {
    matches!(selection.get(), Some(InspectSelection::History { entry_id: Some(entry_id), .. }) if entry_id == id)
}

fn history_entry_class(id: i64, selection: RwSignal<Option<InspectSelection>>) -> String {
    format!(
        "rounded p-2 {}",
        if history_entry_selected(id, selection) {
            "bg-primary/20 ring-2 ring-primary"
        } else {
            "bg-base-200"
        },
    )
}
