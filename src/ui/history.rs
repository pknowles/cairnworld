//! Developer Mode's chat history, in layers. `HistoryList` scrolls and loads rows in both directions and
//! knows nothing about what a row shows; the entry rows are shared. A player, NPC or role agent's chat is
//! one chat that never splits or merges, so `AgentHistoryView` shows its entries and nothing else. A GM's
//! chat runs on into other chats where its group split or merged, so `gm_history` shows that path with
//! crossing rows; nothing about crossings is here. The server says which a chat is when it opens it
//! (`HistoryWindow`), and each form has its own route for the pages that follow.

use std::rc::Rc;

use leptos::prelude::*;
use serde::{Serialize, de::DeserializeOwned};

use super::{
    AgentNames, CompactionCard, ContentBlock, EmptyResponse, InspectSelection, agent_info_label,
    fetch_json, learn_agents, message_label, refresh::ends_shown, sentinel::watch_sentinel,
};
use crate::inspection::{
    Direction, LinearPage, MessageContent, MessageOrigin, Page, RawHistoryEntry, Role,
};

/// The history of a player, NPC or role agent: one chat, so only entries.
#[component]
pub(super) fn AgentHistoryView(
    world_id: i64,
    chat_id: i64,
    page: LinearPage,
    agents: RwSignal<AgentNames>,
    selection: RwSignal<Option<InspectSelection>>,
    changed: RwSignal<u64>,
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-3">
            <ChatHeading chat_id agents/>
            <HistoryList
                world_id
                chat_id
                form="linear"
                page
                agents
                selection
                changed
                row=move |entry| view! { <EntryRow chat_id entry agents selection/> }
            />
        </div>
    }
}

/// The headline of a chat's history: its agent.
#[component]
pub(super) fn ChatHeading(chat_id: i64, agents: RwSignal<AgentNames>) -> impl IntoView {
    view! {
        <h3 class="text-sm font-semibold">
            {move || agents.with(|agents| format!(
                "{} chat history",
                agents.by_chat(chat_id).map_or_else(|| "Loading agent…".to_string(), agent_info_label),
            ))}
        </h3>
    }
}

/// What a list needs to know of its rows.
pub(super) trait HistoryItem: Clone + Send + Sync + 'static {
    /// What identifies the row as it is shown, so a row already shown is kept and not drawn again when
    /// pages are added around it, and a row that has changed is drawn again.
    fn key(&self) -> String;
    /// Where the history can be opened at to read from this row, if it can; `own_chat_id` is the list's
    /// chat, for rows that do not say which chat they are of.
    fn reopen_at(&self, own_chat_id: i64) -> Option<Reopen>;
}

/// A place a history can be opened at.
pub(super) struct Reopen {
    chat_id: i64,
    entry_id: i64,
    /// An inference that has not finished, so the row may change.
    running: bool,
}

/// The place for an entry of `chat_id`.
pub(super) fn reopen_of_entry(chat_id: i64, entry: &RawHistoryEntry) -> Reopen {
    let (entry_id, running) = match entry {
        RawHistoryEntry::Message { id, .. } | RawHistoryEntry::Summary { id, .. } => (*id, false),
        RawHistoryEntry::Inference {
            history_entry_id,
            running,
            ..
        } => (*history_entry_id, *running),
    };
    Reopen {
        chat_id,
        entry_id,
        running,
    }
}

/// The identity of an entry as it is shown.
pub(super) fn entry_key(entry: &RawHistoryEntry) -> String {
    match entry {
        RawHistoryEntry::Message { id, .. } => format!("message-{id}"),
        RawHistoryEntry::Summary { id, .. } => format!("summary-{id}"),
        RawHistoryEntry::Inference { id, running, .. } => format!("inference-{id}-{running}"),
    }
}

impl HistoryItem for RawHistoryEntry {
    fn key(&self) -> String {
        entry_key(self)
    }

    fn reopen_at(&self, own_chat_id: i64) -> Option<Reopen> {
        Some(reopen_of_entry(own_chat_id, self))
    }
}

/// The rows of a history opened on `page`, each shown by `row`; `form` is the route that serves the
/// pages after it. Every page brings the agents of the chats it names, which are added to `agents`. Rows added above keep what is on screen where it is. When `changed` counts up, the world
/// changed: the rows from the earliest one that can still change to the end are read again, and the rows
/// before them are left alone.
#[component]
pub(super) fn HistoryList<Row, Cursor, V, R>(
    world_id: i64,
    chat_id: i64,
    form: &'static str,
    page: Page<Row, Cursor>,
    agents: RwSignal<AgentNames>,
    selection: RwSignal<Option<InspectSelection>>,
    changed: RwSignal<u64>,
    row: R,
) -> impl IntoView
where
    Row: HistoryItem + DeserializeOwned,
    Cursor: Serialize + DeserializeOwned + Clone + Send + Sync + 'static,
    R: Fn(Row) -> V + Send + Clone + 'static,
    V: IntoView + 'static,
{
    learn_agents(agents, page.agents);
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
        list.try_get_untracked()
            .flatten()
            .and_then(|list| list.closest("aside").ok().flatten())
    };
    // A reply can arrive after the pane shows another view, which drops this view's signals.
    let load = Rc::new(move |cursor: Cursor, direction: Direction| {
        loading.set(true);
        let query = serde_json::to_string(&cursor).expect("a history cursor serializes");
        let encoded = js_sys::encode_uri_component(&query);
        let height_before = pane().map(|pane| pane.scroll_height());
        fetch_json(
            format!("/world/{world_id}/inspect/history/{form}?after={encoded}"),
            "history page",
            move |page: Page<Row, Cursor>| {
                learn_agents(agents, page.agents);
                match direction {
                    Direction::Earlier => {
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
                    Direction::Later => {
                        rows.try_update(|rows| rows.extend(page.rows));
                        later.try_set(page.later);
                    }
                }
                finished(loading);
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

    // The page to load if the reader is at an end with more beyond it.
    let wanted = move || {
        let (top, bottom) = ends_shown(&pane()?);
        let at = |shown: bool, cursor: RwSignal<Option<Cursor>>| {
            shown.then(|| cursor.get_untracked()).flatten()
        };
        at(top, earlier)
            .map(|cursor| (cursor, Direction::Earlier))
            .or_else(|| at(bottom, later).map(|cursor| (cursor, Direction::Later)))
    };

    // A change in the world. Paging and this read both change the rows, so one waits for the other, and
    // a change that arrives meanwhile is read once this one has landed. A page the reader is asking for goes first:
    // while changes keep coming a read after one is always waiting, and scrolling would never load.
    let load_wanted = load.clone();
    let seen = RwSignal::new(changed.get_untracked());
    Effect::new(move |_| {
        let latest = changed.get();
        if loading.get() || latest == seen.get_untracked() {
            return;
        }
        if let Some((cursor, direction)) = wanted() {
            load_wanted(cursor, direction);
            return;
        }
        seen.set(latest);
        loading.set(true);
        let from = rows.with_untracked(|rows| refresh_point(rows, chat_id));
        let url = match &from {
            Some((_, at)) => format!(
                "/world/{world_id}/inspect/history/{form}?chat={}&entry={}",
                at.chat_id, at.entry_id
            ),
            None => format!("/world/{world_id}/inspect/history/{form}?chat={chat_id}"),
        };
        fetch_json(
            url,
            "history update",
            move |page: Page<Row, Cursor>| {
                learn_agents(agents, page.agents);
                rows.try_update(|rows| {
                    rows.truncate(from.as_ref().map_or(0, |(index, _)| *index));
                    rows.extend(page.rows);
                });
                later.try_set(page.later);
                if from.is_none() {
                    earlier.try_set(page.earlier);
                }
                finished(loading);
            },
            load_error,
        );
    });

    for (sentinel, cursor, direction) in [
        (top, earlier, Direction::Earlier),
        (bottom, later, Direction::Later),
    ] {
        let load = load.clone();
        watch_sentinel(
            sentinel,
            move || cursor.get().is_some(),
            loading.into(),
            move || {
                if let Some(cursor) = cursor.get_untracked() {
                    load(cursor, direction);
                }
            },
            load_error,
            "more chat history",
        );
    }

    view! {
        <div class="flex flex-col gap-2">
            <div node_ref=top class="h-px" aria-hidden="true"></div>
            {move || rows.with(Vec::is_empty).then(|| view! {
                <p class="text-sm text-base-content/60">"Nothing has been said or done in this chat yet."</p>
            })}
            <ul node_ref=list class="flex flex-col gap-1 text-sm">
                <For each=move || rows.get() key=|row: &Row| row.key() children=row/>
            </ul>
            <div node_ref=bottom class="h-px" aria-hidden="true"></div>
            // Always there, so a read does not change the height of what the reader is looking at.
            <div class=move || if loading.get() { "text-center text-xs text-base-content/60" } else { "invisible text-center text-xs" }>"Loading…"</div>
            {move || load_error.get().map(|message| view! {
                <div class="alert alert-error text-sm">{message}</div>
            })}
        </div>
    }
}

/// A read's rows have been given to the page: the list is loading until the frame after, when they are laid out and
/// the reader's place is back, so that what is asked next is asked from where the reader really is.
fn finished(loading: RwSignal<bool>) {
    request_animation_frame(move || {
        loading.try_set(false);
    });
}

/// Where a read after a change starts: the index of the row in `rows` and the place to open at; `None`
/// when no row can be opened at, which reads everything again. An inference that is still running may
/// finish, so the earliest of those, or else the last row there is a place to open at.
fn refresh_point<Row: HistoryItem>(rows: &[Row], own_chat_id: i64) -> Option<(usize, Reopen)> {
    let openable = || {
        rows.iter()
            .enumerate()
            .filter_map(|(index, row)| row.reopen_at(own_chat_id).map(|at| (index, at)))
    };
    openable()
        .find(|(_, at)| at.running)
        .or_else(|| openable().last())
}

/// An entry of a chat: its raw messages, with compaction summaries and inference failures where they
/// occurred. Every entry is addressable by its history entry, which a link can open the history at,
/// including those that show nothing: they keep an empty row at their place in the chat.
#[component]
pub(super) fn EntryRow(
    chat_id: i64,
    entry: RawHistoryEntry,
    agents: RwSignal<AgentNames>,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let entry_id = reopen_of_entry(chat_id, &entry).entry_id;
    let content = match entry {
        RawHistoryEntry::Message { id, role, origin, content, reasoning, source_inference_id, answers_tool_execution_id, output_rejected } => view! {
            <HistoryMessageRow id role origin content reasoning source_inference_id answers_tool_execution_id output_rejected chat_id agents selection/>
        }.into_any(),
        RawHistoryEntry::Summary { covered_ranges, inference_id, text, reason, retained_messages, cause_inference_id, .. } => view! {
            <div class=move || history_entry_class(entry_id, selection)>
                <CompactionCard inference_id cause_inference_id text covered_ranges selection reason retained_messages/>
            </div>
        }.into_any(),
        RawHistoryEntry::Inference { id, error, aside, running, .. } => view! {
            <HistoryInferenceRow id entry_id error aside running selection/>
        }.into_any(),
    };
    // An empty row adds no height; the negative margin takes back the gap the list puts before it.
    view! { <li id=format!("history-entry-{entry_id}") class="empty:-mt-1">{content}</li> }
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
    agents: RwSignal<AgentNames>,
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
        <div class=move || history_entry_class(id, selection)>
            <div class="flex flex-wrap items-center gap-2">
                <span class="badge badge-ghost badge-sm">{format!("message {id}")}</span>
                <span class="font-semibold">{move || agents.with(|agents| message_label(role.clone(), origin.clone(), agents.by_chat(chat_id)))}</span>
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
        </div>
    }.into_any()
}

/// An inference started in the chat: while it runs, a side inference whose reply never entered
/// the chat, or a failure. A finished one that did enter the chat shows nothing here.
#[component]
fn HistoryInferenceRow(
    id: i64,
    entry_id: i64,
    error: Option<String>,
    aside: Option<MessageContent>,
    running: bool,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    if running {
        return view! {
            <div class=move || format!("flex items-center gap-2 rounded text-sm text-base-content/60 {}", if history_entry_selected(entry_id, selection) { "ring-2 ring-primary" } else { "" }) role="status">
                <span class="loading loading-dots loading-sm" aria-hidden="true"></span>
                <button class="badge badge-outline badge-sm" on:click=move |_| selection.set(Some(InspectSelection::Inference(id)))>
                    "View inference"
                </button>
            </div>
        }.into_any();
    }
    if let Some(content) = aside {
        return view! {
            <div class=move || format!("rounded border border-dashed border-warning p-2 {}", if history_entry_selected(entry_id, selection) { "ring-2 ring-primary" } else { "" })>
                <div class="flex flex-wrap items-center gap-2">
                    <span class="badge badge-warning badge-sm" title="Not part of this agent's chat: the agent does not see it in later calls.">"Side inference - not in chat"</span>
                    <button class="badge badge-outline badge-sm" on:click=move |_| selection.set(Some(InspectSelection::Inference(id)))>
                        "View inference"
                    </button>
                </div>
                <ContentBlock content/>
            </div>
        }.into_any();
    }
    let Some(error) = error else {
        return ().into_any();
    };
    view! {
        <div class=move || format!("alert alert-error text-sm {}", if history_entry_selected(entry_id, selection) { "ring-2 ring-primary" } else { "" })>
            <button class="badge badge-outline badge-sm" on:click=move |_| selection.set(Some(InspectSelection::Inference(id)))>
                "View inference"
            </button>
            <span>{error}</span>
        </div>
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
