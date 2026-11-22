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
    chat_graph_state::participants_label,
    inspection::{AgentInfo, ChatLink, ChatRelation, Crossing, HistoryPage, HistoryRow},
};

impl HistoryItem for HistoryRow {
    fn key(&self) -> String {
        match self {
            HistoryRow::Entry { chat_id, entry } => format!("{chat_id}-{}", entry_key(entry)),
            HistoryRow::Crossing(crossing) => {
                let others: Vec<i64> = crossing
                    .alternatives
                    .iter()
                    .map(|link| link.chat_id)
                    .collect();
                format!(
                    "crossing-{}-{}-{others:?}",
                    crossing.earlier_chat_id, crossing.later_chat_id
                )
            }
        }
    }

    fn reopen_at(&self, _own_chat_id: i64) -> Option<Reopen> {
        match self {
            HistoryRow::Entry { chat_id, entry } => Some(reopen_of_entry(*chat_id, entry)),
            HistoryRow::Crossing(_) => None,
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
                }
            />
        </div>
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
