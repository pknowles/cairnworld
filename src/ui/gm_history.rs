//! A GM chat's history. Its path can pass into another chat where the group split or merged, so beside
//! the entries it shows crossing rows: the two chats' groups, and a button for each chat the path did not
//! follow. The scrolling and the entries are `history`'s.

use leptos::prelude::*;

use super::{
    InspectSelection, agent_by_chat,
    history::{
        ChatHeading, EntryRow, HistoryItem, HistoryList, Reopen, entry_key, reopen_of_entry,
    },
};
use crate::{
    chat_graph_state::group_color,
    inspection::{AgentInfo, ChatLink, ChatRelation, ChatSide, Crossing, HistoryPage, HistoryRow},
};

impl HistoryItem for HistoryRow {
    fn key(&self) -> String {
        match self {
            HistoryRow::Entry { chat_id, entry } => format!("{chat_id}-{}", entry_key(entry)),
            HistoryRow::Crossing(crossing) => {
                let others: Vec<i64> = crossing
                    .alternatives
                    .iter()
                    .map(|link| link.chat.chat_id)
                    .collect();
                format!(
                    "crossing-{}-{}-{others:?}",
                    crossing.earlier.chat_id, crossing.later.chat_id
                )
            }
            HistoryRow::Start(side) => format!("start-{}", side.chat_id),
        }
    }

    fn reopen_at(&self, _own_chat_id: i64) -> Option<Reopen> {
        match self {
            HistoryRow::Entry { chat_id, entry } => Some(reopen_of_entry(*chat_id, entry)),
            HistoryRow::Crossing(_) | HistoryRow::Start(_) => None,
        }
    }
}

#[component]
pub(super) fn GmHistoryView(
    world_id: i64,
    chat_id: i64,
    page: HistoryPage,
    agents: RwSignal<Vec<AgentInfo>>,
    selection: RwSignal<Option<InspectSelection>>,
    changed: RwSignal<u64>,
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-3">
            <div class="flex flex-wrap items-center gap-2">
                <ChatHeading chat_id agents/>
                <button
                    class="btn btn-outline btn-xs"
                    on:click=move |_| selection.set(Some(InspectSelection::Chats { chat: Some(chat_id) }))
                >
                    "Show in graph"
                </button>
            </div>
            <HistoryList
                world_id
                chat_id
                form="path"
                page
                agents
                selection
                changed
                row=move |row| match row {
                    HistoryRow::Entry { chat_id, entry } => view! { <EntryRow chat_id entry agents selection/> }.into_any(),
                    HistoryRow::Crossing(crossing) => view! { <CrossingRow crossing agents selection/> }.into_any(),
                    HistoryRow::Start(side) => view! { <StartRow side agents/> }.into_any(),
                }
            />
        </div>
    }
}

/// A chat in a junction, in its group's colour, with the characters who were in it.
#[component]
fn ChatBlock(
    side: ChatSide,
    heading: &'static str,
    agents: RwSignal<Vec<AgentInfo>>,
) -> impl IntoView {
    let ChatSide {
        chat_id,
        interaction_group_id,
        members,
    } = side;
    let color = interaction_group_id.map_or_else(|| "gray".to_string(), group_color);
    view! {
        <div class="flex flex-col gap-0.5 border-l-4 pl-2" style=format!("border-color: {color}")>
            <span class="font-semibold">
                {move || format!("{heading} {}", agents.with(|agents| chat_name(chat_id, agents)))}
            </span>
            <span>{members_text(&members)}</span>
        </div>
    }
}

/// Where the path passes from one chat into the next, drawn as the barrier it is: the chat before it above,
/// the chat after it below, and across the middle an arrow for every group that leaves to the right (a split)
/// or arrives from the right (a merge), with the characters who go or come. Each arrow opens that other chat
/// at its own side of the barrier.
#[component]
fn CrossingRow(
    crossing: Crossing,
    agents: RwSignal<Vec<AgentInfo>>,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    let Crossing {
        earlier,
        later,
        alternatives,
    } = crossing;
    let data = format!("{}-{}", earlier.chat_id, later.chat_id);
    let name = move |chat_id| agents.with(|agents| chat_name(chat_id, agents));
    let arrows = alternatives
        .into_iter()
        .map(|link| {
            let ChatLink {
                chat,
                relation,
                boundary_entry_id,
            } = link;
            let chat_id = chat.chat_id;
            // Those who leave were in the chat before the barrier; those who arrive are in the chat after it.
            let stays_with = match relation {
                ChatRelation::Successor => &earlier.members,
                ChatRelation::Source => &later.members,
            };
            let moving: Vec<String> = chat
                .members
                .iter()
                .filter(|member| stays_with.contains(member))
                .cloned()
                .collect();
            let color = chat.interaction_group_id.map_or_else(|| "gray".to_string(), group_color);
            let arrow = match relation {
                ChatRelation::Successor => "\u{2500}\u{2500}\u{25B6}",
                ChatRelation::Source => "\u{25C0}\u{2500}\u{2500}",
            };
            let sentence = move || {
                let other = name(chat_id);
                match (relation, moving.len()) {
                    // A group that lost all its characters still gets a chat, with nobody in it.
                    (_, 0) => format!("{other} has no characters"),
                    (ChatRelation::Successor, 1) => format!("{} goes to {other}", members_text(&moving)),
                    (ChatRelation::Successor, _) => format!("{} go to {other}", members_text(&moving)),
                    (ChatRelation::Source, 1) => format!("{} comes from {other}", members_text(&moving)),
                    (ChatRelation::Source, _) => format!("{} come from {other}", members_text(&moving)),
                }
            };
            view! {
                <button
                    class="flex items-center justify-end gap-2 rounded px-2 py-1 text-left"
                    style=format!("color: {color}")
                    data-alternative-chat=chat_id
                    on:click=move |_| selection.set(Some(InspectSelection::History { chat_id, entry_id: boundary_entry_id }))
                >
                    <span class="font-mono">{arrow}</span>
                    <span class="text-base-content">{sentence}</span>
                </button>
            }
        })
        .collect_view();
    view! {
        <li class="flex flex-col gap-1 py-2 text-xs" data-crossing=data>
            <ChatBlock side=earlier heading="\u{25B2} End of" agents/>
            <div class="flex flex-col border-y-2 border-dashed border-base-content/40 py-1">{arrows}</div>
            <ChatBlock side=later heading="\u{25BC} Start of" agents/>
        </li>
    }
}

/// The start of the first chat of a history: who was there.
#[component]
fn StartRow(side: ChatSide, agents: RwSignal<Vec<AgentInfo>>) -> impl IntoView {
    let data = side.chat_id;
    view! {
        <li class="py-2 text-xs" data-start=data>
            <ChatBlock side heading="\u{25BC} Start of" agents/>
        </li>
    }
}

/// Names in a list, or that there are none.
fn members_text(members: &[String]) -> String {
    if members.is_empty() {
        "no characters".to_string()
    } else {
        members.join(", ")
    }
}

/// A chat by number, with the group it is the chat of when it has one.
fn chat_name(chat_id: i64, agents: &[AgentInfo]) -> String {
    match agent_by_chat(chat_id, agents).and_then(|agent| agent.interaction_group_name.as_ref()) {
        Some(group) => format!("chat {chat_id} (group {group})"),
        None => format!("chat {chat_id}"),
    }
}
