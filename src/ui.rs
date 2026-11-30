use leptos::prelude::*;
use serde::{Deserialize, Serialize};

use crate::chat_graph_state::GraphAnchor;
use crate::inspection::{DevEvent, ObjectType};

#[cfg(feature = "hydrate")]
mod chat_graph;
#[cfg(feature = "hydrate")]
mod gm_history;
#[cfg(feature = "hydrate")]
mod history;
#[cfg(feature = "hydrate")]
mod refresh;
#[cfg(feature = "hydrate")]
mod sentinel;
mod world_page;
pub use world_page::{InvitationLive, LandingWorlds, WorldPageLive};

#[cfg(feature = "hydrate")]
use {
    crate::inspection::{
        AgentInfo, ChatTurnInspection, ChatTurnNode, Content, GameObject, HistoryWindow,
        InferenceInspection, MessageContent, MessageOrigin, RecordedAction, RecordedInference,
        RecordedOutcome, Request, Response, Role, ToolCall, WorldObjects,
    },
    std::{cell::RefCell, rc::Rc},
    wasm_bindgen::{JsCast, JsValue, closure::Closure},
    wasm_bindgen_futures::{JsFuture, spawn_local},
    web_sys::{Event, HtmlElement, MessageEvent, Response as WebResponse, WebSocket},
};

/// Messages accepted from the browser's player-chat transport.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientEvent {
    Message {
        text: String,
    },
    /// Raise a hand: NPC replies in the character's interaction group wait for the player.
    Interrupt,
    /// Lower this player's own hand; does nothing without one.
    NeverMind,
}

/// Player-visible events emitted by the server's player-chat transport.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    Entry {
        role: ChatRole,
        text: String,
        /// Who said it, for speech whose authored text does not carry attribution.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        speaker: Option<String>,
        /// Speech by this player's own character.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mine: bool,
        /// Speech only some of the interaction group heard.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        whispered: bool,
        /// The stored message and its Developer Mode chat turn, when this
        /// entry comes from a durable row. `None` for text streamed before
        /// its row is known to exist; a later resync fills it in, so a live
        /// entry does not have to block on an extra store round trip.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chat_turn_id: Option<i64>,
    },
    Activity {
        activity: ChatActivity,
    },
    CanAct {
        value: bool,
    },
    /// Whether this player's hand is raised (they pressed Interrupt and have
    /// not yet sent or said Never mind).
    Control {
        hand_raised: bool,
    },
    Error {
        message: String,
    },
    /// How far the world being made has got (the world page's live progress).
    Progress(crate::inspection::GenerationProgress),
    /// The server is shutting down and is about to close this connection.
    Stopping,
    /// The player missed too many response deadlines in a row: this connection
    /// ends and the world page says why.
    Away,
}

/// Work the server is currently performing for a connected player.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatActivity {
    /// The model is still loading, so the game cannot answer yet.
    StartingGame,
    WorldBeingCreated,
    PreparingOpening,
    Responding,
}

/// The source of a player-visible chat entry.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    User,
    Assistant,
    Narration,
    /// A character's words, attributed in the text.
    Speech,
    Notice,
}

/// A stored or live entry rendered in the player's chat transcript.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ChatEntry {
    pub role: ChatRole,
    pub text: String,
    /// Who said it, for speech whose authored text does not carry attribution.
    #[serde(default)]
    pub speaker: Option<String>,
    /// Speech by this player's own character.
    #[serde(default)]
    pub mine: bool,
    /// Speech only some of the interaction group heard.
    #[serde(default)]
    pub whispered: bool,
    /// See `ServerEvent::Entry`: `None` until this entry's durable row (and,
    /// for Developer Mode, its chat turn) is known.
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub chat_turn_id: Option<i64>,
}

/// What the Developer Mode inspect pane is currently showing. Selecting a
/// different view never navigates or reopens the chat socket - the pane just
/// re-fetches and re-renders in place. Matches user_declarations.md's four
/// views: the turn (chat turn) view, the inference view, the chat
/// history view, and the world object/agent navigator.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InspectSelection {
    ChatTurn {
        id: i64,
        entry_id: Option<i64>,
    },
    Inference(i64),
    /// A chat's history, opened at one of its entries if given.
    History {
        chat_id: i64,
        entry_id: Option<i64>,
    },
    Agents,
    /// The world-wide graph of GM chats; selecting a chat in it opens `History`. Given a chat, the graph loads
    /// older pages until that chat is drawn, then scrolls to it and highlights it.
    Chats {
        chat: Option<i64>,
    },
    Objects {
        object_type: Option<ObjectType>,
        id: Option<i64>,
    },
}

/// The parameters of an inspect URL, read for the view it names. Each view's parameters are read by one
/// method, so a new view adds one small method and no branches to a larger one.
#[cfg(feature = "hydrate")]
struct InspectParams<'a> {
    kind: &'a str,
    query: &'a web_sys::UrlSearchParams,
}

#[cfg(feature = "hydrate")]
impl InspectParams<'_> {
    fn required(&self, name: &str) -> Result<i64, String> {
        self.query
            .get(name)
            .ok_or_else(|| format!("inspect={} needs {name}", self.kind))?
            .parse::<i64>()
            .map_err(|_| format!("inspect={} has an invalid {name}", self.kind))
    }

    fn optional(&self, name: &str) -> Result<Option<i64>, String> {
        self.query
            .get(name)
            .map(|value| value.parse())
            .transpose()
            .map_err(|_| format!("inspect={} has an invalid {name}", self.kind))
    }

    fn chat_turn(&self) -> Result<InspectSelection, String> {
        Ok(InspectSelection::ChatTurn {
            id: self.required("id")?,
            entry_id: self.optional("entry")?,
        })
    }

    fn inference(&self) -> Result<InspectSelection, String> {
        Ok(InspectSelection::Inference(self.required("id")?))
    }

    fn history(&self) -> Result<InspectSelection, String> {
        Ok(InspectSelection::History {
            chat_id: self.required("chat")?,
            entry_id: self.optional("entry")?,
        })
    }

    fn chats(&self) -> Result<InspectSelection, String> {
        Ok(InspectSelection::Chats {
            chat: self.optional("chat")?,
        })
    }

    fn objects(&self) -> Result<InspectSelection, String> {
        let object_type = self
            .query
            .get("type")
            .map(|value| {
                ObjectType::parse(&value)
                    .ok_or_else(|| format!("inspect=objects has an invalid type {value:?}"))
            })
            .transpose()?;
        Ok(InspectSelection::Objects {
            object_type,
            id: self.optional("id")?,
        })
    }
}

/// The inspect part of the existing game-page URL. It is deliberately a
/// small conversion beside the selection data, not a second client router:
/// PlayerChat stays mounted while the inspected record changes.
#[cfg(feature = "hydrate")]
impl InspectSelection {
    fn from_location() -> Result<Option<Self>, String> {
        let window = web_sys::window().ok_or("no browser window is available")?;
        Self::from_query(&Self::location_query(&window)?)
    }

    /// The parameters of the page URL.
    fn location_query(window: &web_sys::Window) -> Result<web_sys::UrlSearchParams, String> {
        let search = window
            .location()
            .search()
            .map_err(|error| format!("could not read the page URL: {error:?}"))?;
        web_sys::UrlSearchParams::new_with_str(&search)
            .map_err(|error| format!("could not read inspect URL parameters: {error:?}"))
    }

    /// The selection the parameters name, if any.
    fn from_query(query: &web_sys::UrlSearchParams) -> Result<Option<Self>, String> {
        let Some(kind) = query.get("inspect") else {
            return Ok(None);
        };
        let params = InspectParams { kind: &kind, query };
        match kind.as_str() {
            "chat_turn" => params.chat_turn(),
            "inference" => params.inference(),
            "history" => params.history(),
            "agents" => Ok(Self::Agents),
            "chats" => params.chats(),
            "objects" => params.objects(),
            _ => Err(format!("unknown inspect view {kind:?}")),
        }
        .map(Some)
    }

    fn write_to_location(selection: Option<Self>) -> Result<(), String> {
        let window = web_sys::window().ok_or("no browser window is available")?;
        let query = Self::location_query(&window)?;
        if selection.is_some() && Self::from_location()? == selection {
            return Ok(());
        }
        if selection.is_none() && query.get("inspect").is_none() {
            return Ok(());
        }
        for name in ["inspect", "id", "chat", "entry", "type"] {
            query.delete(name);
        }
        if let Some(selection) = selection {
            selection.set_query(&query);
        }
        Self::push_url(&window, &query)
    }

    /// Put the selection into the parameters.
    fn set_query(self, query: &web_sys::UrlSearchParams) {
        match self {
            Self::ChatTurn { id, entry_id } => {
                query.set("inspect", "chat_turn");
                query.set("id", &id.to_string());
                if let Some(entry_id) = entry_id {
                    query.set("entry", &entry_id.to_string());
                }
            }
            Self::Inference(id) => {
                query.set("inspect", "inference");
                query.set("id", &id.to_string());
            }
            Self::History { chat_id, entry_id } => {
                query.set("inspect", "history");
                query.set("chat", &chat_id.to_string());
                if let Some(entry_id) = entry_id {
                    query.set("entry", &entry_id.to_string());
                }
            }
            Self::Agents => query.set("inspect", "agents"),
            Self::Chats { chat } => {
                query.set("inspect", "chats");
                if let Some(chat) = chat {
                    query.set("chat", &chat.to_string());
                }
            }
            Self::Objects { object_type, id } => {
                query.set("inspect", "objects");
                if let Some(object_type) = object_type {
                    query.set("type", object_type.as_str());
                }
                if let Some(id) = id {
                    query.set("id", &id.to_string());
                }
            }
        }
    }

    /// Make the page URL carry the parameters, as a new history entry.
    fn push_url(window: &web_sys::Window, query: &web_sys::UrlSearchParams) -> Result<(), String> {
        let location = window.location();
        let query = query
            .to_string()
            .as_string()
            .ok_or("could not serialize inspect URL parameters")?;
        let path = location
            .pathname()
            .map_err(|error| format!("could not read the page path: {error:?}"))?;
        let hash = location
            .hash()
            .map_err(|error| format!("could not read the page fragment: {error:?}"))?;
        let url = format!(
            "{path}{}{hash}",
            if query.is_empty() {
                String::new()
            } else {
                format!("?{query}")
            }
        );
        window
            .history()
            .map_err(|error| format!("could not access browser history: {error:?}"))?
            .push_state_with_url(&JsValue::NULL, "", Some(&url))
            .map_err(|error| format!("could not update inspect URL: {error:?}"))
    }

    /// One number of the history entry's state: `{scroll, chat, offset}` is what the pane was showing when the
    /// entry was left, where `chat` and `offset` are the graph's reading position.
    fn state_number(name: &str) -> Option<f64> {
        let state = web_sys::window()?.history().ok()?.state().ok()?;
        js_sys::Reflect::get(&state, &JsValue::from_str(name))
            .ok()?
            .as_f64()
    }

    fn scroll_position() -> Option<i32> {
        Self::state_number("scroll").and_then(|value| i32::try_from(value as i64).ok())
    }

    /// Where the graph was being read when the entry was left.
    fn graph_anchor() -> Option<GraphAnchor> {
        Some(GraphAnchor {
            chat_id: Self::state_number("chat")? as i64,
            offset: Self::state_number("offset")? as i32,
        })
    }

    fn remember_scroll(scroll_top: i32, reading: Option<GraphAnchor>) -> Result<(), String> {
        let window = web_sys::window().ok_or("no browser window is available")?;
        let location = window.location();
        let path = location
            .pathname()
            .map_err(|error| format!("could not read the page path: {error:?}"))?;
        let search = location
            .search()
            .map_err(|error| format!("could not read the page URL: {error:?}"))?;
        let hash = location
            .hash()
            .map_err(|error| format!("could not read the page fragment: {error:?}"))?;
        let state = js_sys::Object::new();
        let set = |name: &str, value: f64| {
            js_sys::Reflect::set(&state, &JsValue::from_str(name), &JsValue::from_f64(value))
                .map_err(|error| format!("could not build the saved position: {error:?}"))
        };
        set("scroll", f64::from(scroll_top))?;
        if let Some(reading) = reading {
            set("chat", reading.chat_id as f64)?;
            set("offset", f64::from(reading.offset))?;
        }
        window
            .history()
            .map_err(|error| format!("could not access browser history: {error:?}"))?
            .replace_state_with_url(&state, "", Some(&format!("{path}{search}{hash}")))
            .map_err(|error| format!("could not save inspect scroll position: {error:?}"))
    }
}

/// Whichever view is currently loaded in the pane, keyed by `InspectSelection`.
#[cfg(feature = "hydrate")]
#[derive(Clone, Debug)]
enum InspectData {
    ChatTurn {
        id: i64,
        trigger: String,
        caused_by: Vec<i64>,
        nodes: Vec<ChatTurnNode>,
    },
    Inference(RecordedInference),
    History {
        chat_id: i64,
        window: HistoryWindow,
    },
    /// The agents the Agents tab lists; the tab reads it again itself when game data changes.
    Agents(Vec<AgentInfo>),
    /// The chat graph reads its own windows, and needs no agent list.
    Chats,
    Objects(WorldObjects),
}

/// Mutable state shared by inspection fetches. Keeping it together makes a
/// fetch operate on one coherent pane generation rather than passing several
/// unrelated signals through every recursive refresh path.
#[cfg(feature = "hydrate")]
#[derive(Clone, Copy)]
struct FetchState {
    generation: RwSignal<u64>,
    agents: RwSignal<AgentNames>,
    data: RwSignal<Option<InspectData>>,
    error: RwSignal<Option<String>>,
    invalidated_during_fetch: RwSignal<bool>,
    in_flight: RwSignal<bool>,
}

/// The inspection pane's navigation, visibility and retained scroll position.
#[derive(Clone, Copy)]
struct PaneState {
    selection: RwSignal<Option<InspectSelection>>,
    open: RwSignal<bool>,
    last_selection: RwSignal<Option<InspectSelection>>,
    scroll: NodeRef<leptos::html::Aside>,
    restore_scroll: RwSignal<Option<i32>>,
    /// The graph's reading position, saved with the history entry when the pane leaves it ...
    reading: RwSignal<Option<GraphAnchor>>,
    /// ... and given back to the graph when Back or Forward returns to the entry.
    restore_anchor: RwSignal<Option<GraphAnchor>>,
    /// The width in pixels the developer has dragged the pane to on a wide screen, kept across its views.
    width: RwSignal<Option<i32>>,
}

/// Everything the Inspect panel needs, created once per page so the chat page
/// and the world page share one inspector.
#[derive(Clone, Copy)]
struct Inspector {
    world_id: i64,
    pane: PaneState,
    narrow: RwSignal<bool>,
    developer_mode: RwSignal<bool>,
    events: RwSignal<Option<DevEvent>>,
    error: RwSignal<Option<String>>,
    reconnect_nonce: RwSignal<u32>,
}

impl Inspector {
    /// `default_selection` is what the panel shows when the address names none.
    /// It is the page's own starting view, so it never writes the address.
    fn new(
        world_id: i64,
        developer_mode: bool,
        default_selection: Option<InspectSelection>,
    ) -> Self {
        let error = RwSignal::new(None::<String>);
        #[cfg(feature = "hydrate")]
        let initial_selection = match InspectSelection::from_location() {
            Ok(selection) => selection.or(default_selection),
            Err(failure) => {
                error.set(Some(format!("Invalid inspect URL: {failure}")));
                None
            }
        };
        #[cfg(not(feature = "hydrate"))]
        let initial_selection = default_selection;
        let selection = RwSignal::new(initial_selection);
        let restore_scroll = RwSignal::new(None::<i32>);
        let reading = RwSignal::new(None::<GraphAnchor>);
        let restore_anchor = RwSignal::new(None::<GraphAnchor>);
        // Hydrate the same closed layout the server rendered; the selection
        // effect opens it afterward, including when restoring an inspect URL.
        let open = RwSignal::new(false);
        let last_selection = RwSignal::new(initial_selection);
        // Narrow screens show one of the already-mounted panes. This is distinct
        // from `open`: Close still collapses Inspect to its edge strip, whereas
        // the chat page's tabs only choose which pane CSS makes visible below `sm`.
        let narrow = RwSignal::new(false);
        // A signal, not the plain prop: an owner may toggle Developer Mode while
        // this page stays open, and every active member's page must reflect it
        // immediately (user_declarations.md), not only on reload.
        let developer_mode = RwSignal::new(developer_mode);
        // The most recent live event from /inspect/events, for the currently
        // open inspect pane to patch itself with instead of a network re-fetch.
        let events = RwSignal::new(None::<DevEvent>);
        let reconnect_nonce = RwSignal::new(0u32);
        let scroll = NodeRef::<leptos::html::Aside>::new();

        #[cfg(feature = "hydrate")]
        connect_dev_events(world_id, developer_mode, events, error, reconnect_nonce);

        #[cfg(feature = "hydrate")]
        {
            // A normal selection writes one browser-history entry. A popstate
            // selection skips that write, so Back/Forward changes only the pane
            // and never makes another entry to bounce through.
            let applying_popstate = RwSignal::new(false);
            Effect::new(move |_| {
                let selected = selection.get();
                if applying_popstate.get_untracked() {
                    applying_popstate.set(false);
                    return;
                }
                if let Some(inspect) = scroll.get() {
                    let inspect: HtmlElement = inspect.unchecked_into();
                    if let Err(failure) = InspectSelection::remember_scroll(
                        inspect.scroll_top(),
                        reading.get_untracked(),
                    ) {
                        error.set(Some(failure));
                        return;
                    }
                    reading.set(None);
                }
                if selected == default_selection
                    && matches!(InspectSelection::from_location(), Ok(None))
                {
                    return;
                }
                if let Err(failure) = InspectSelection::write_to_location(selected) {
                    error.set(Some(failure));
                }
            });
            Effect::new(move |_| {
                if let Some(selected) = selection.get() {
                    last_selection.set(Some(selected));
                    open.set(true);
                    narrow.set(true);
                }
            });
            Effect::new(move |_| {
                if error.get().is_some() {
                    open.set(true);
                }
            });
            Effect::new(move |_| {
                if !developer_mode.get() {
                    open.set(false);
                    selection.set(None);
                }
            });
            let on_popstate = Closure::<dyn Fn(Event)>::new(move |_| {
                applying_popstate.set(true);
                // A graph that was being read is put back to where it was, not to a scroll offset of another window.
                let place = InspectSelection::graph_anchor();
                restore_anchor.set(place);
                restore_scroll.set(if place.is_some() {
                    None
                } else {
                    InspectSelection::scroll_position()
                });
                match InspectSelection::from_location() {
                    Ok(chosen) => {
                        error.set(None);
                        selection.set(chosen);
                    }
                    Err(failure) => {
                        error.set(Some(format!("Invalid inspect URL: {failure}")));
                        selection.set(None);
                    }
                }
            });
            if let Some(window) = web_sys::window() {
                match window.add_event_listener_with_callback(
                    "popstate",
                    on_popstate.as_ref().unchecked_ref(),
                ) {
                    Ok(()) => on_popstate.forget(),
                    Err(failure) => error.set(Some(format!(
                        "Could not listen for browser history changes: {failure:?}"
                    ))),
                }
            } else {
                error.set(Some(
                    "Could not listen for browser history changes: no browser window is available."
                        .into(),
                ));
            }
        }

        Self {
            world_id,
            pane: PaneState {
                selection,
                open,
                last_selection,
                scroll,
                restore_scroll,
                reading,
                restore_anchor,
                width: RwSignal::new(None),
            },
            narrow,
            developer_mode,
            events,
            error,
            reconnect_nonce,
        }
    }

    /// The side panel, present while Developer Mode is on.
    fn panel(self) -> impl IntoView {
        move || {
            self.developer_mode.get().then(|| {
                inspect_pane(
                    self.world_id,
                    self.pane,
                    self.narrow,
                    self.events,
                    self.developer_mode,
                    self.error,
                    self.reconnect_nonce,
                )
            })
        }
    }
}

/// Fetches the view for `selected`, tagging the request with `generation`
/// so a response arriving after the pane has moved to a different
/// selection is silently dropped instead of overwriting newer state.
#[cfg(feature = "hydrate")]
fn fetch_selection(
    world_id: i64,
    selected: InspectSelection,
    for_generation: u64,
    state: FetchState,
) {
    state.invalidated_during_fetch.set(false);
    state.in_flight.set(true);
    let request = ViewRequest {
        world_id,
        selected,
        for_generation,
        state,
    };
    match selected {
        InspectSelection::ChatTurn {
            id: chat_turn_id, ..
        } => request.read(
            format!("/world/{world_id}/inspect/chat_turns/{chat_turn_id}"),
            "turn view",
            move |inspection: ChatTurnInspection| {
                let data = InspectData::ChatTurn {
                    id: chat_turn_id,
                    trigger: inspection.trigger,
                    caused_by: inspection.caused_by,
                    nodes: inspection.nodes,
                };
                (data, inspection.agents)
            },
        ),
        InspectSelection::Inference(inference_id) => request.read(
            format!("/world/{world_id}/inspect/inferences/{inference_id}"),
            "inference view",
            |inspection: InferenceInspection| {
                (
                    InspectData::Inference(inspection.inference),
                    inspection.agents,
                )
            },
        ),
        InspectSelection::History { chat_id, entry_id } => request.read(
            format!(
                "/world/{world_id}/inspect/history?chat={chat_id}{}",
                entry_id
                    .map(|entry| format!("&entry={entry}"))
                    .unwrap_or_default()
            ),
            "chat history",
            move |window| (InspectData::History { chat_id, window }, Vec::new()),
        ),
        InspectSelection::Agents => request.read(
            format!("/world/{world_id}/inspect/agents"),
            "agent list",
            |items| (InspectData::Agents(items), Vec::new()),
        ),
        InspectSelection::Chats { .. } => request.show(InspectData::Chats, Vec::new()),
        InspectSelection::Objects { object_type, id } => request.read(
            format!(
                "/world/{world_id}/inspect/objects{}",
                objects_query(object_type, id)
            ),
            "world objects",
            |objects| (InspectData::Objects(objects), Vec::new()),
        ),
    }
}

/// One request for the view of a selection, which the pane may have left by the time it is answered.
#[cfg(feature = "hydrate")]
#[derive(Clone, Copy)]
struct ViewRequest {
    world_id: i64,
    selected: InspectSelection,
    for_generation: u64,
    state: FetchState,
}

#[cfg(feature = "hydrate")]
impl ViewRequest {
    /// Read `url` and show what `view` makes of the reply: the view, and the agents it names. A reply that is no
    /// longer wanted changes nothing, a failure and the pane's error message included.
    fn read<T: serde::de::DeserializeOwned + 'static>(
        self,
        url: String,
        label: &'static str,
        view: impl FnOnce(T) -> (InspectData, Vec<AgentInfo>) + 'static,
    ) {
        spawn_local(async move {
            let reply = read_json::<T>(url, label).await;
            if !self.wanted() {
                return;
            }
            match reply {
                Ok(reply) => {
                    self.state.error.set(None);
                    let (data, named) = view(reply);
                    self.show(data, named);
                }
                Err(failure) => {
                    self.state.in_flight.set(false);
                    self.state.error.set(Some(failure));
                }
            }
        });
    }

    /// Whether the pane still shows the selection asked for. It does not once it has moved to a different one or to
    /// none, or is gone (Developer Mode switched off) and its signals with it, which reads as `None`.
    fn wanted(self) -> bool {
        self.state.generation.try_get_untracked() == Some(self.for_generation)
    }

    /// Put the view on the pane; `named` are the agents it names, which belong to it only while it is current.
    fn show(self, data: InspectData, named: Vec<AgentInfo>) {
        self.state.in_flight.set(false);
        learn_agents(self.state.agents, named);
        self.state.data.set(Some(data));
        // A Changed event for this exact target arrived while this
        // fetch was in flight - the snapshot that just landed may
        // already be behind it, so reload once more.
        if self.state.invalidated_during_fetch.get_untracked() {
            fetch_selection(
                self.world_id,
                self.selected,
                self.for_generation,
                self.state,
            );
        }
    }
}

/// Whether an already-loaded `data` targets the same durable record a
/// `Changed` event names, so an unrelated turn/inference completing
/// elsewhere in the world does not trigger a refetch here.
#[cfg(feature = "hydrate")]
fn changed_matches(
    data: &InspectData,
    chat_turn_id: Option<i64>,
    inference_id: Option<i64>,
) -> bool {
    match data {
        InspectData::ChatTurn { nodes, .. } => {
            chat_turn_id.is_some_and(|id| {
                nodes
                    .iter()
                    .any(|node| node.inference.chat_turn_id == Some(id))
            }) || inference_id.is_some_and(|id| nodes.iter().any(|node| node.inference.id == id))
        }
        InspectData::Inference(inference) => inference_id == Some(inference.id),
        // These read what is new themselves when game data changes (DevEvent::DataChanged).
        InspectData::History { .. } | InspectData::Agents(_) | InspectData::Chats => false,
        InspectData::Objects(_) => false,
    }
}

/// What a live event does to the open inspector view.
#[cfg(feature = "hydrate")]
#[derive(Clone, Copy)]
struct LiveInspector {
    world_id: i64,
    selection: RwSignal<Option<InspectSelection>>,
    live_tokens: RwSignal<std::collections::HashMap<i64, String>>,
    resync_notice: RwSignal<Option<String>>,
    /// Counts the changes of game data a view is to read what is new for; see `refresh::refresh_when_changed`.
    data_changes: RwSignal<u64>,
    fetch: FetchState,
}

#[cfg(feature = "hydrate")]
impl LiveInspector {
    fn handle(self, event: DevEvent) {
        match event {
            DevEvent::Token {
                inference_id,
                offset,
                text,
            } => self.on_token(inference_id, offset, &text),
            DevEvent::InferenceStarted {
                inference_id,
                agent_id,
                chat_turn_id,
                parent_inference_id,
            } => {
                self.on_inference_started(inference_id, agent_id, chat_turn_id, parent_inference_id)
            }
            DevEvent::InferenceCompleted { inference_id, .. } => {
                self.on_inference_completed(inference_id)
            }
            DevEvent::Changed {
                chat_turn_id,
                inference_id,
            } => self.on_changed(chat_turn_id, inference_id),
            DevEvent::ResyncRequired { skipped } => self.on_resync(skipped),
            DevEvent::DeveloperModeChanged { enabled } => self.on_developer_mode(enabled),
            DevEvent::DataChanged => self.data_changes.update(|changes| *changes += 1),
            DevEvent::AccessChanged => {}
        }
    }

    /// Fetch `selected` again for the current generation. An open history or chat graph is not fetched
    /// again: it keeps what the developer has scrolled through and reads what changed itself.
    fn refetch(self, selected: InspectSelection) {
        if matches!(
            selected,
            InspectSelection::History { .. } | InspectSelection::Chats { .. }
        ) {
            self.data_changes.update(|changes| *changes += 1);
            return;
        }
        let for_generation = self.fetch.generation.get_untracked();
        fetch_selection(self.world_id, selected, for_generation, self.fetch);
    }

    fn on_token(self, inference_id: i64, offset: usize, text: &str) {
        self.live_tokens.update(|tokens| {
            let accumulated = tokens.entry(inference_id).or_default();
            // A gap between what this viewer has accumulated and the
            // server's offset means earlier chunks were dropped
            // (broadcast lag): mark the loss visibly instead of
            // silently rendering a short prefix as if it were whole.
            if accumulated.len() < offset && !accumulated.ends_with("…missing…") {
                accumulated.push_str("…missing…");
            }
            accumulated.push_str(text);
        });
    }

    fn on_inference_started(
        self,
        inference_id: i64,
        agent_id: i64,
        chat_turn_id: Option<i64>,
        parent_inference_id: Option<i64>,
    ) {
        let Some(InspectSelection::ChatTurn {
            id: open_chat_turn_id,
            ..
        }) = self.selection.get_untracked()
        else {
            return;
        };
        if chat_turn_id != Some(open_chat_turn_id) {
            return;
        }
        self.fetch.data.update(|data| {
            if let Some(InspectData::ChatTurn { nodes, .. }) = data
                && !nodes.iter().any(|node| node.inference.id == inference_id)
            {
                nodes.push(running_chat_turn_node(
                    inference_id,
                    agent_id,
                    chat_turn_id,
                    parent_inference_id,
                ));
            }
        });
        // Its record is written before this event, so reading the turn again names an agent not seen before.
        self.refetch_when_idle(InspectSelection::ChatTurn {
            id: open_chat_turn_id,
            entry_id: None,
        });
    }

    fn on_inference_completed(self, inference_id: i64) {
        self.live_tokens.update(|tokens| {
            tokens.remove(&inference_id);
        });
        // The recorded outcome (exact text, reasoning, usage) only
        // exists once finish_inference's write commits; re-fetch
        // this node's real data rather than guessing it from tokens.
        // Completion also refreshes a standalone inference view
        // opened on this same inference (design.md: "Inference
        // completion refreshes either a selected turn or that
        // standalone inference").
        match self.selection.get_untracked() {
            Some(InspectSelection::ChatTurn {
                id: chat_turn_id, ..
            }) => self.refetch(InspectSelection::ChatTurn {
                id: chat_turn_id,
                entry_id: None,
            }),
            Some(InspectSelection::Inference(selected_id)) if selected_id == inference_id => {
                self.refetch(InspectSelection::Inference(inference_id));
            }
            _ => {}
        }
    }

    fn on_changed(self, chat_turn_id: Option<i64>, inference_id: Option<i64>) {
        let Some(selected) = self.selection.get_untracked() else {
            return;
        };
        let matches = self.fetch.data.with_untracked(|data| {
            data.as_ref()
                .is_some_and(|data| changed_matches(data, chat_turn_id, inference_id))
        });
        if !matches {
            return;
        }
        self.refetch_when_idle(selected);
    }

    /// Fetch `selected` again. A fetch for the current generation that is already in flight records the
    /// invalidation instead, so `fetch_selection` refetches once more after that response lands, rather than
    /// racing a second concurrent fetch against the first.
    fn refetch_when_idle(self, selected: InspectSelection) {
        if self.fetch.in_flight.get_untracked() {
            self.fetch.invalidated_during_fetch.set(true);
        } else {
            self.refetch(selected);
        }
    }

    fn on_resync(self, skipped: u64) {
        self.resync_notice.set(Some(format!(
            "{skipped} earlier live update{} were missed; reloaded the current view.",
            if skipped == 1 { "" } else { "s" },
        )));
        self.live_tokens.set(std::collections::HashMap::new());
        if let Some(selected) = self.selection.get_untracked() {
            self.refetch(selected);
        }
    }

    fn on_developer_mode(self, enabled: bool) {
        // A disabled mode must clear all private pane data
        // client-side, not just hide it - the pane is about to
        // disappear (developer_mode gates its mount in PlayerChat),
        // but stale data must not linger for a later re-enable.
        if !enabled {
            self.fetch.data.set(None);
            self.fetch.error.set(None);
            self.resync_notice.set(None);
            self.live_tokens.set(std::collections::HashMap::new());
            self.selection.set(None);
        }
    }
}

/// A turn's node for an inference that has started and has no record yet.
#[cfg(feature = "hydrate")]
fn running_chat_turn_node(
    inference_id: i64,
    agent_id: i64,
    chat_turn_id: Option<i64>,
    parent_inference_id: Option<i64>,
) -> ChatTurnNode {
    ChatTurnNode {
        inference: RecordedInference {
            id: inference_id,
            agent_id,
            chat_id: 0,
            history_entry_id: 0,
            chat_turn_id,
            parent_inference_id,
            cause_inference_id: None,
            prompt_parts: Vec::new(),
            request: Request {
                messages: Vec::new(),
                tools: Vec::new(),
                sampling: Default::default(),
            },
            model_prompt: None,
            prompt_evidence: None,
            outcome: RecordedOutcome::Running,
            model: String::new(),
            duration_ms: None,
        },
        messages: Vec::new(),
        actions: Vec::new(),
    }
}

/// Where the graph is being read in its scroll area `graph`, kept for the history entry written when the pane moves
/// on, and in the entry as it is read, so leaving by any way, Back included, leaves it there.
#[cfg(feature = "hydrate")]
fn save_reading_position(
    selection: RwSignal<Option<InspectSelection>>,
    graph: &web_sys::Element,
    reading: RwSignal<Option<GraphAnchor>>,
    error: RwSignal<Option<String>>,
) {
    if !matches!(
        selection.get_untracked(),
        Some(InspectSelection::Chats { .. })
    ) {
        return;
    }
    let position = refresh::reading_position(graph);
    reading.set(position);
    // The pane itself does not scroll under the graph.
    if let Err(failure) = InspectSelection::remember_scroll(0, position) {
        error.set(Some(failure));
    }
}

/// The pane's left edge on a wide screen, dragged with a mouse or a finger to resize it: a wide chat graph needs
/// more room than the other views. Moving left widens the pane.
fn resize_handle(pane: PaneState) -> impl IntoView {
    // Where the drag started: the pointer's place, and the pane's width then.
    let from = RwSignal::new(None::<(i32, i32)>);
    #[cfg(not(feature = "hydrate"))]
    let _ = from;
    let end = move || {
        #[cfg(feature = "hydrate")]
        from.set(None);
    };
    view! {
        <div
            role="separator"
            aria-orientation="vertical"
            aria-label="Resize the inspector"
            data-inspect-resize
            class=move || format!(
                "w-2 shrink-0 cursor-col-resize touch-none self-stretch hover:bg-primary/30 {}",
                if pane.open.get() { "hidden sm:block" } else { "hidden" },
            )
            on:pointerdown=move |_event| {
                #[cfg(feature = "hydrate")]
                if let (Some(aside), Some(target)) = (pane.scroll.get_untracked(), _event.target()) {
                    // The handle hears the pointer wherever it goes until it is let go, and nothing is selected.
                    _event.prevent_default();
                    let target: web_sys::Element = target.unchecked_into();
                    if target.set_pointer_capture(_event.pointer_id()).is_ok() {
                        from.set(Some((_event.client_x(), aside.offset_width())));
                    }
                }
            }
            on:pointermove=move |_event| {
                #[cfg(feature = "hydrate")]
                if let Some((x, width)) = from.get_untracked() {
                    // A negative width is no width to a style sheet, which would not hold it to the least.
                    pane.width.set(Some((width + x - _event.client_x()).max(0)));
                }
            }
            on:pointerup=move |_| end()
            on:pointercancel=move |_| end()
        ></div>
    }
}

/// The pane is owned by the chat island, so switching views only changes
/// this local state; the mounted chat and its websocket stay intact
/// (user_declarations.md: "Links between views are important for
/// navigation" - none of them navigate away from the game page).
fn inspect_pane(
    world_id: i64,
    pane: PaneState,
    narrow_inspect: RwSignal<bool>,
    dev_events: RwSignal<Option<DevEvent>>,
    developer_mode: RwSignal<bool>,
    dev_error: RwSignal<Option<String>>,
    dev_reconnect_nonce: RwSignal<u32>,
) -> AnyView {
    let scroll = pane.scroll;
    let restore_scroll = pane.restore_scroll;
    let reading = pane.reading;
    let restore_anchor = pane.restore_anchor;
    let selection = pane.selection;
    let inspect_open = pane.open;
    let last_inspecting = pane.last_selection;
    #[cfg(not(feature = "hydrate"))]
    let _ = (
        world_id,
        inspect_open,
        last_inspecting,
        narrow_inspect,
        dev_events,
        developer_mode,
        dev_error,
        dev_reconnect_nonce,
        scroll,
        restore_scroll,
        reading,
        restore_anchor,
    );
    #[cfg(feature = "hydrate")]
    let data = RwSignal::new(None::<InspectData>);
    // The human-facing identities of the agents the open view shows, taught by
    // its own responses and released when the selection changes. Inference
    // records retain only the durable foreign key; do not introduce copied
    // names into every record.
    #[cfg(feature = "hydrate")]
    let agents = RwSignal::new(AgentNames::default());
    let error = RwSignal::new(None::<String>);
    // A persistent notice from a broadcast-lag resync, shown until the next
    // selection loads cleanly. Distinct from `error` (a failed fetch/parse):
    // this reports lost live coverage even though the reload that follows it
    // usually succeeds.
    let resync_notice = RwSignal::new(None::<String>);
    // Text streamed for a still-running inference, keyed by inference id.
    // Patched live from dev_events; cleared once that inference completes
    // and the recorded outcome takes over. Only the turn view refreshes its
    // node list live on InferenceStarted - the other three views describe a
    // point-in-time snapshot (an agent's history, the object list) that a
    // live turn does not change.
    #[cfg(feature = "hydrate")]
    let live_tokens = RwSignal::new(std::collections::HashMap::<i64, String>::new());
    #[cfg(feature = "hydrate")]
    let data_changes = RwSignal::new(0u64);
    // Bumped on every selection change; an in-flight fetch tags itself with
    // the generation active when it started and is discarded on arrival if
    // the pane has since moved on (design.md: "a response applies only to
    // that generation").
    #[cfg(feature = "hydrate")]
    let generation = RwSignal::new(0u64);
    // Set while the current generation's fetch is in flight and a `Changed`
    // matching its target arrived before the response did; on arrival the
    // just-loaded snapshot is refetched once rather than trusted, since it
    // may already be stale (design.md: "fetch again once ... repeat only in
    // response to actual changes").
    #[cfg(feature = "hydrate")]
    let invalidated_during_fetch = RwSignal::new(false);
    // Whether the current generation's fetch is still awaiting its
    // response - distinct from `invalidated_during_fetch` (whether a
    // matching Changed arrived while it was), so a Changed event can tell
    // "already fetching, remember to refetch after" apart from "idle, fetch
    // now" without inferring it from `data`/`error`.
    #[cfg(feature = "hydrate")]
    let fetch_in_flight = RwSignal::new(false);
    #[cfg(feature = "hydrate")]
    let fetch_state = FetchState {
        generation,
        agents,
        data,
        error,
        invalidated_during_fetch,
        in_flight: fetch_in_flight,
    };

    #[cfg(feature = "hydrate")]
    Effect::new(move |_| {
        // A change to no selection ends the replies on their way as a change to another one does.
        generation.update(|generation| *generation += 1);
        let Some(selected) = selection.get() else {
            data.set(None);
            error.set(None);
            resync_notice.set(None);
            agents.set(AgentNames::default());
            return;
        };
        let for_generation = generation.get_untracked();
        data.set(None);
        error.set(None);
        resync_notice.set(None);
        live_tokens.set(std::collections::HashMap::new());
        agents.set(AgentNames::default());
        fetch_selection(world_id, selected, for_generation, fetch_state);
    });

    #[cfg(feature = "hydrate")]
    Effect::new(move |_| {
        let Some(scroll_top) = restore_scroll.get() else {
            return;
        };
        if data.get().is_some() {
            if let Some(element) = scroll.get() {
                let element: HtmlElement = element.unchecked_into();
                element.set_scroll_top(scroll_top);
            }
            restore_scroll.set(None);
        }
    });

    #[cfg(feature = "hydrate")]
    {
        let live = LiveInspector {
            world_id,
            selection,
            live_tokens,
            resync_notice,
            data_changes,
            fetch: fetch_state,
        };
        Effect::new(move |_| {
            if let Some(event) = dev_events.get() {
                live.handle(event);
            }
        });
    }

    #[cfg(feature = "hydrate")]
    let _ = developer_mode;

    // Closed is a thin, always-visible strip on the edge - never removed from
    // the DOM and never requiring a separate reopen control elsewhere
    // (user_exerpts.md 2026-09-25/2026-09-28: options 1+3 combined, not
    // option 1's separate chat-header button alone). The last selection stays
    // live underneath so expanding shows exactly what Close left.
    let expand = move |_| {
        inspect_open.set(true);
        if selection.get_untracked().is_none() {
            selection.set(
                last_inspecting
                    .get_untracked()
                    .or(Some(InspectSelection::Agents)),
            );
        }
    };
    view! {
        <button
            id="inspect-strip"
            class=move || format!(
                "btn btn-ghost btn-xs self-start border-l border-base-300 [writing-mode:vertical-lr] {}",
                if inspect_open.get() { "hidden" } else { "" },
            )
            on:click=expand
        >
            "Inspect"
        </button>
        {resize_handle(pane)}
        <aside node_ref=scroll data-scrollport
            // The whole of a narrow screen; on a wide one 28rem until dragged, never so narrow that it cannot be
            // used or so wide that the chat leaves the screen.
            style=move || pane.width.get().map(|width| format!("--inspect-width: {width}px"))
            class=move || format!(
            "min-h-0 w-full flex-col gap-3 overflow-y-auto border-l border-base-300 p-3 sm:w-[var(--inspect-width,28rem)] sm:min-w-80 sm:max-w-[65vw] sm:shrink-0 sm:p-5 {}",
            if inspect_open.get() {
                if narrow_inspect.get() { "flex" } else { "hidden sm:flex" }
            } else {
                "hidden"
            },
        )>
            <div class="flex items-center justify-between">
                <h2 class="text-lg font-semibold">"Inspect"</h2>
                <div class="flex gap-1">
                    <button class="btn btn-ghost btn-xs" on:click=move |_| selection.set(Some(InspectSelection::Agents))>"Agents"</button>
                    <button class="btn btn-ghost btn-xs" on:click=move |_| selection.set(Some(InspectSelection::Chats { chat: None }))>"GM chats"</button>
                    <button class="btn btn-ghost btn-xs" on:click=move |_| selection.set(Some(InspectSelection::Objects { object_type: None, id: None }))>"Objects"</button>
                    <button class="btn btn-ghost btn-sm" on:click=move |_| inspect_open.set(false)>
                        "Close"
                    </button>
                </div>
            </div>
            {move || dev_error.get().map(|message| view! {
                <p class="alert alert-error text-sm">
                    {message}
                    " "
                    <button
                        class="btn btn-error btn-xs"
                        on:click=move |_| dev_reconnect_nonce.update(|nonce| *nonce += 1)
                    >
                        "Reconnect"
                    </button>
                </p>
            })}
            {move || error.get().map(|message| view! {
                <p class="alert alert-error text-sm">{message}</p>
            })}
            {move || resync_notice.get().map(|message| view! {
                <p class="alert alert-warning text-sm">{message}</p>
            })}
            {
                #[cfg(feature = "hydrate")]
                {
                    (move || match data.get() {
                        None => ().into_any(),
                        Some(InspectData::ChatTurn { id, trigger, caused_by, nodes }) => {
                            // Each inference appears once in this list (one
                            // Chat turnNode per inference id), so summing
                            // it directly counts every inference exactly
                            // once - no separate dedup needed.
                            let (input_tokens, output_tokens, duration_ms) = nodes.iter().fold(
                                (0usize, 0usize, 0u64),
                                |(input, output, duration), node| {
                                    let (usage, node_duration) = match &node.inference.outcome {
                                        RecordedOutcome::Response(response) => {
                                            (Some(&response.usage), node.inference.duration_ms)
                                        }
                                        _ => (None, node.inference.duration_ms),
                                    };
                                    (
                                        input + usage.map(|u| u.input_tokens).unwrap_or(0),
                                        output + usage.map(|u| u.output_tokens).unwrap_or(0),
                                        duration + node_duration.unwrap_or(0),
                                    )
                                },
                            );
                            view! {
                                <div class=move || format!(
                                    "flex flex-col gap-2 {}",
                                    if matches!(selection.get(), Some(InspectSelection::ChatTurn { entry_id: Some(_), .. })) {
                                        "rounded ring-2 ring-primary"
                                    } else {
                                        ""
                                    },
                                )>
                                    <h3 class="text-sm font-semibold">"Chat turn"</h3>
                                    <details class="text-xs text-base-content/60">
                                        <summary class="cursor-pointer select-none">"Technical details"</summary>
                                        <div class="mt-1 flex flex-wrap gap-2">
                                            <span>{format!("{} inferences", nodes.len())}</span>
                                            <span>{format!("{input_tokens}+{output_tokens} tokens total")}</span>
                                            <span>{format!("{duration_ms}ms summed inference time")}</span>
                                            <span>{format!("record {id}")}</span>
                                            <span>{format!("trigger: {trigger}")}</span>
                                        </div>
                                        {(!caused_by.is_empty()).then(|| view! {
                                            <div class="mt-1 flex flex-wrap items-center gap-1">
                                                <span>"Caused by"</span>
                                                {caused_by.into_iter().map(|cause| view! {
                                                    <button class="btn btn-ghost btn-xs" on:click=move |_| selection.set(Some(InspectSelection::ChatTurn { id: cause, entry_id: None }))>
                                                        {format!("turn {cause}")}
                                                    </button>
                                                }).collect_view()}
                                            </div>
                                        })}
                                    </details>
                                    {nodes.into_iter().map(|node| view! {
                                        <ChatTurnNodeCard node selection agents live_tokens/>
                                    }).collect_view()}
                                </div>
                            }
                        }.into_any(),
                        Some(InspectData::Inference(inference)) => view! {
                            <InferenceCard inference selection agents live_tokens/>
                        }.into_any(),
                        Some(InspectData::History { chat_id, window: HistoryWindow::Linear(page) }) => view! {
                            <history::AgentHistoryView world_id chat_id page agents selection changed=data_changes/>
                        }.into_any(),
                        Some(InspectData::History { chat_id, window: HistoryWindow::Path(page) }) => view! {
                            <gm_history::GmHistoryView world_id chat_id page agents selection changed=data_changes/>
                        }.into_any(),
                        Some(InspectData::Agents(listed)) => view! {
                            <AgentsList world_id initial=listed selection changed=data_changes/>
                        }.into_any(),
                        Some(InspectData::Chats) => view! {
                            <chat_graph::ChatGraphView world_id selection changed=data_changes restore=restore_anchor
                                scrolled=Callback::new(move |graph| save_reading_position(selection, &graph, reading, dev_error))/>
                        }.into_any(),
                        Some(InspectData::Objects(objects)) => view! {
                            <ObjectsView world_id initial=objects selection changed=data_changes/>
                        }.into_any(),
                    }).into_any()
                }
                #[cfg(not(feature = "hydrate"))]
                {
                    ().into_any()
                }
            }
        </aside>
    }
    .into_any()
}

/// Renders request/history content without collapsing it into one string.
/// Tool-call identity remains a persistence relationship; the human view leads
/// with the tool name and arguments, and scene context becomes game facts.
#[cfg(feature = "hydrate")]
#[component]
fn ContentBlock(content: MessageContent) -> impl IntoView {
    match content {
        MessageContent::Text(text) => match text.strip_prefix("Current scene packet:\n") {
            Some(scene) => view! { <ScenePacket scene=scene.to_string()/> }.into_any(),
            None => view! { <CopyableText text/> }.into_any(),
        },
        MessageContent::ToolCalls(calls) => {
            view! { <ToolCallList calls actions=Vec::new() selection=RwSignal::new(None)/> }
                .into_any()
        }
        MessageContent::Speech(speech) => view! {
            <div class="flex flex-wrap items-start gap-1">
                <span class="badge badge-ghost badge-sm">
                    {format!("{} {}", speech.speaker, speech.kind)}
                </span>
                <CopyableText text=speech.display()/>
            </div>
        }
        .into_any(),
        MessageContent::ToolResult {
            tool_call_id: _,
            content,
        } if content.is_empty() => ().into_any(),
        MessageContent::ToolResult {
            tool_call_id: _,
            content,
        } => view! { <CopyableText text=content/> }.into_any(),
    }
}

/// A GM's scene context is structured state sent to the model. It is not a
/// second prompt: show the same stored packet as labelled game facts rather
/// than asking a developer to read its JSON encoding.
#[cfg(feature = "hydrate")]
#[component]
fn ScenePacket(scene: String) -> impl IntoView {
    fn label(key: &str) -> String {
        key.replace('_', " ")
    }

    fn value_text(value: &serde_json::Value) -> String {
        match value {
            serde_json::Value::Null => "none".to_string(),
            serde_json::Value::Bool(value) => value.to_string(),
            serde_json::Value::Number(value) => value.to_string(),
            serde_json::Value::String(value) => value.clone(),
            serde_json::Value::Array(values) => {
                values.iter().map(value_text).collect::<Vec<_>>().join("; ")
            }
            serde_json::Value::Object(fields) => fields
                .iter()
                .map(|(key, value)| format!("{}: {}", label(key), value_text(value)))
                .collect::<Vec<_>>()
                .join("; "),
        }
    }

    match serde_json::from_str::<serde_json::Value>(&scene) {
        Ok(serde_json::Value::Object(fields)) => view! {
            <section class="rounded-box border border-base-300 p-2">
                <h5 class="font-semibold">"Current scene"</h5>
                <dl class="mt-1 grid gap-1">
                    {fields.into_iter().map(|(key, value)| view! {
                        <div>
                            <dt class="font-semibold">{label(&key)}</dt>
                            <dd class="whitespace-pre-wrap">{value_text(&value)}</dd>
                        </div>
                    }).collect_view()}
                </dl>
                <CopyButton text=scene/>
            </section>
        }
        .into_any(),
        Ok(value) => view! {
            <div class="alert alert-error text-sm">
                {format!("Current scene packet must be an object, found {}", value_text(&value))}
            </div>
        }
        .into_any(),
        Err(error) => view! {
            <div class="alert alert-error text-sm">
                {format!("Could not decode current scene packet: {error}")}
            </div>
        }
        .into_any(),
    }
}

/// A response's content, distinct from `MessageContent` in never answering a
/// tool call itself (an inference produces tool calls; it does not receive
/// one).
#[cfg(feature = "hydrate")]
#[component]
fn ResponseContentBlock(content: Content) -> impl IntoView {
    match content {
        Content::Text(text) if text.is_empty() => view! { <EmptyResponse/> }.into_any(),
        Content::Text(text) => view! { <CopyableText text/> }.into_any(),
        Content::ToolCalls(calls) => {
            view! { <ToolCallList calls actions=Vec::new() selection=RwSignal::new(None)/> }
                .into_any()
        }
    }
}

/// An empty normal completion ends an agent turn without adding player chat.
/// It remains visible in inspection so a deliberate silent finish is distinct
/// from a missing or failed inference.
#[cfg(feature = "hydrate")]
#[component]
fn EmptyResponse() -> impl IntoView {
    view! { <p class="italic text-base-content/60">"No player-facing response."</p> }
}

#[cfg(feature = "hydrate")]
#[component]
fn ToolCallList(
    calls: Vec<ToolCall>,
    actions: Vec<RecordedAction>,
    selection: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    view! {
        <ul class="space-y-1">
            {calls.into_iter().map(|call| view! {
                <li class="border-l-2 border-base-300 pl-2">
                    <div class="flex flex-wrap items-start gap-1">
                        <span class="font-semibold">{format!("Tool call: {}", call.name)}</span>
                        <CopyableText text=call.arguments/>
                    </div>
                    {actions.iter().filter(|action| action.call_id.as_deref() == Some(call.id.as_str())).cloned().map(|action| view! {
                        <div class="ml-3 mt-1 border-l-2 border-base-300 pl-2">
                            <span class="font-semibold">"Result"</span>
                            <CopyableText text=action.result/>
                            {action.approval_inference_id.map(|inference_id| view! {
                                <button class="btn btn-ghost btn-xs" on:click=move |_| selection.set(Some(InspectSelection::Inference(inference_id)))>"GM decision"</button>
                            })}
                        </div>
                    }).collect_view()}
                </li>
            }).collect_view()}
        </ul>
    }
}

/// One piece of exact recorded text, shown verbatim with a copy control for
/// that exact string (never a truncated or re-derived version of it).
#[cfg(feature = "hydrate")]
#[component]
fn CopyableText(text: String) -> impl IntoView {
    let copy_text = text.clone();
    view! {
        <span class="flex items-start gap-1">
            <span class="whitespace-pre-wrap">{text}</span>
            {(!copy_text.is_empty()).then(|| view! { <CopyButton text=copy_text/> })}
        </span>
    }
}

/// Copies `text` to the clipboard exactly as recorded - design.md: "Raw
/// fields are expandable and copyable without truncation; HTML escaping
/// must preserve copied text." `text` is the real string, not HTML, so
/// nothing needs unescaping first.
#[cfg(feature = "hydrate")]
#[component]
fn CopyButton(text: String) -> impl IntoView {
    let copied = RwSignal::new(false);
    let on_click = move |_| {
        let text = text.clone();
        let Some(window) = web_sys::window() else {
            return;
        };
        let promise = window.navigator().clipboard().write_text(&text);
        spawn_local(async move {
            if JsFuture::from(promise).await.is_ok() {
                copied.set(true);
                reset_after_delay(copied);
            }
        });
    };
    view! {
        <button
            type="button"
            class="btn btn-ghost btn-xs btn-square"
            aria-label=move || if copied.get() { "Copied text" } else { "Copy text" }
            title=move || if copied.get() { "Copied" } else { "Copy text" }
            on:click=on_click
        >
            {move || if copied.get() { "✓" } else { "⧉" }}
        </button>
    }
}

/// The agents the open view's responses have named, found by their own id or by their chat's: a chat has one agent
/// and an agent one chat. Each response adds its names without reading those already known, and a row finds its own
/// directly, however much history is loaded.
#[cfg(feature = "hydrate")]
#[derive(Default)]
struct AgentNames {
    agents: std::collections::HashMap<i64, AgentInfo>,
    of_chat: std::collections::HashMap<i64, i64>,
}

#[cfg(feature = "hydrate")]
impl AgentNames {
    /// Add the agents a response names, replacing the ones already known.
    fn learn(&mut self, named: Vec<AgentInfo>) {
        for agent in named {
            self.of_chat.insert(agent.chat_id, agent.id);
            self.agents.insert(agent.id, agent);
        }
    }

    fn by_id(&self, agent_id: i64) -> Option<&AgentInfo> {
        self.agents.get(&agent_id)
    }

    fn by_chat(&self, chat_id: i64) -> Option<&AgentInfo> {
        self.by_id(*self.of_chat.get(&chat_id)?)
    }
}

/// Human labels come from the durable owner relationship already returned by
/// the authorized agent list. Numeric IDs stay in links, never as a substitute
/// for the actor a developer is trying to understand.
#[cfg(feature = "hydrate")]
fn agent_label(agent_id: i64, agents: RwSignal<AgentNames>) -> String {
    agents.with(|agents| match agents.by_id(agent_id) {
        Some(agent) => agent_info_label(agent),
        None => "Loading agent…".to_string(),
    })
}

/// What the author of an agent's own messages is called in a history view. To
/// the model they are all `assistant`; to a reader they are the character, the
/// player's agent or the GM speaking. An agent not loaded yet is just `assistant`.
#[cfg(feature = "hydrate")]
fn author_label(agent: Option<&AgentInfo>) -> String {
    let Some(agent) = agent else {
        return "assistant".to_string();
    };
    match (agent.role.as_str(), agent.character_name.as_ref()) {
        ("npc", Some(name)) => name.clone(),
        ("player", Some(name)) => format!("{name}'s agent"),
        ("gm", _) => "Game Master".to_string(),
        _ => agent_info_label(agent),
    }
}

/// One label per message: who wrote it (`author`), or that it answers a tool call.
#[cfg(feature = "hydrate")]
fn message_label(role: Role, origin: MessageOrigin, author: Option<&AgentInfo>) -> String {
    match (origin, role) {
        (MessageOrigin::Instruction, _) => "instruction".to_string(),
        (_, Role::Assistant) => author_label(author),
        (_, Role::Tool) => "Tool result".to_string(),
        (_, role) => role.as_str().to_string(),
    }
}

#[cfg(feature = "hydrate")]
fn agent_info_label(agent: &AgentInfo) -> String {
    match agent.role.as_str() {
        "player" => agent
            .character_name
            .as_ref()
            .map(|name| format!("Player agent — {name}"))
            .unwrap_or_else(|| "Player agent".to_string()),
        "npc" => agent
            .character_name
            .as_ref()
            .map(|name| format!("NPC agent — {name}"))
            .unwrap_or_else(|| "NPC agent".to_string()),
        "gm" => agent
            .interaction_group_name
            .as_ref()
            .map(|name| format!("Game Master — {name}"))
            .unwrap_or_else(|| "Game Master".to_string()),
        "questioner" => "Questioner".to_string(),
        "storyteller" => "Storyteller".to_string(),
        role => format!("Unknown agent role ({role})"),
    }
}

/// Clears the "Copied" confirmation after a couple of seconds.
#[cfg(feature = "hydrate")]
fn reset_after_delay(copied: RwSignal<bool>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let reset = Closure::<dyn FnMut()>::new(move || copied.set(false));
    let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(
        reset.as_ref().unchecked_ref(),
        2000,
    );
    reset.forget();
}

/// One node of the Turn execution story. The detailed Inference stays behind
/// its explicit link; the Turn only shows the actor's generated result and
/// any nested tool execution.
#[cfg(feature = "hydrate")]
#[component]
fn ChatTurnNodeCard(
    node: ChatTurnNode,
    selection: RwSignal<Option<InspectSelection>>,
    agents: RwSignal<AgentNames>,
    live_tokens: RwSignal<std::collections::HashMap<i64, String>>,
) -> impl IntoView {
    if let Some(cause_inference_id) = node.inference.cause_inference_id {
        let text = match node.inference.outcome {
            RecordedOutcome::Response(Response {
                content: Content::Text(text),
                ..
            }) => text,
            RecordedOutcome::Error(error) => error,
            RecordedOutcome::Running | RecordedOutcome::Response(_) => {
                "Compaction is running.".to_string()
            }
        };
        return view! { <CompactionCard inference_id=node.inference.id cause_inference_id=Some(cause_inference_id) text/> }.into_any();
    }
    let produced_ids: Vec<i64> = node.messages.iter().map(|message| message.id).collect();
    view! {
        <div class=move || format!(
            "card {}",
            if matches!(selection.get(), Some(InspectSelection::ChatTurn { entry_id: Some(entry_id), .. }) if produced_ids.contains(&entry_id)) {
                "bg-primary/20 ring-2 ring-primary"
            } else {
                "bg-base-200"
            },
        )>
            <div class="card-body gap-1 p-3 text-sm">
                <InferenceSummaryCard inference=node.inference actions=node.actions selection agents live_tokens/>
            </div>
        </div>
    }.into_any()
}

/// One collapsed, yellow representation of a recorded summary. Both the Turn
/// and raw history use it, so the model's summary is visibly the compaction
/// event wherever it is inspected.
#[cfg(feature = "hydrate")]
#[component]
fn CompactionCard(
    inference_id: i64,
    cause_inference_id: Option<i64>,
    text: String,
    #[prop(optional)] covered_ranges: Option<Vec<crate::inspection::PositionRange>>,
    #[prop(optional)] selection: Option<RwSignal<Option<InspectSelection>>>,
    #[prop(optional)] reason: Option<String>,
    #[prop(optional)] retained_messages: Option<i64>,
) -> impl IntoView {
    let label = covered_ranges
        .map(|ranges| {
            if ranges.len() == 1 {
                let range = &ranges[0];
                format!(
                    "Compacted history entries #{}-#{}",
                    range.first_position, range.last_position
                )
            } else {
                format!("Compacted history across {} histories", ranges.len())
            }
        })
        .unwrap_or_else(|| "Compacted history".to_string());
    view! {
        <details class="rounded border border-warning bg-warning/20 p-2 text-sm">
            <summary class="cursor-pointer select-none font-medium">{label}</summary>
            {cause_inference_id.map(|id| {
                let rejected = reason.as_deref() == Some("capacity_recovery");
                view! {
                    <p class="mt-1 text-xs text-base-content/60">
                        {if rejected { format!("Caused by inference {id}, which did not fit.") } else { format!("Deferred after inference {id}.") }}
                        {selection.map(|selection| view! {
                            <button class="badge badge-outline badge-sm ml-1" on:click=move |_| selection.set(Some(InspectSelection::Inference(id)))>"View it"</button>
                        })}
                    </p>
                }
            })}
            {reason.zip(retained_messages).map(|(reason, retained)| view! {
                <p class="mt-1 text-xs text-base-content/60">{if reason == "capacity_recovery" { format!("Capacity recovery: the request that caused this did not fit in the context, so only the newest {retained} messages stayed raw and the rest were summarised. Frequent entries like this mean messages are too long or the configured raw-message count is too high.") } else { format!("Threshold compaction retained {retained} newest messages.") }}</p>
            })}
            <p class="mt-1 whitespace-pre-wrap">{text}</p>
            {selection.map(|selection| view! {
                <button class="badge badge-outline badge-sm mt-1" on:click=move |_| selection.set(Some(InspectSelection::Inference(inference_id)))>"View inference"</button>
            })}
        </details>
    }
}

/// A Turn contains the execution story, not a repeated full inference panel.
/// Its compact cards lead with the actor and result and link to the exact
/// inference when the developer needs to inspect the input that led to it.
#[cfg(feature = "hydrate")]
#[component]
fn InferenceSummaryCard(
    inference: RecordedInference,
    actions: Vec<RecordedAction>,
    selection: RwSignal<Option<InspectSelection>>,
    agents: RwSignal<AgentNames>,
    live_tokens: RwSignal<std::collections::HashMap<i64, String>>,
) -> impl IntoView {
    let inference_id = inference.id;
    let agent_id = inference.agent_id;
    let chat_id = inference.chat_id;
    let history_entry_id = inference.history_entry_id;
    let is_running = matches!(inference.outcome, RecordedOutcome::Running);
    let (outcome_text, outcome_content) = match inference.outcome {
        RecordedOutcome::Running => (None, None),
        RecordedOutcome::Error(error) => (Some(format!("Error: {error}")), None),
        RecordedOutcome::Response(response) => match response.content {
            Content::Text(text) => (Some(text), None),
            content => (None, Some(content)),
        },
    };
    let output_for_copy = outcome_text.clone();
    view! {
        <div class="flex flex-col gap-1">
            <div class="flex flex-wrap items-center gap-1">
                <button class="font-semibold text-left hover:underline" on:click=move |_| selection.set(Some(InspectSelection::History { chat_id, entry_id: Some(history_entry_id) }))>
                    {move || agent_label(agent_id, agents)}
                </button>
                <button class="btn btn-ghost btn-xs" on:click=move |_| selection.set(Some(InspectSelection::Inference(inference_id)))>
                    "Inspect inference"
                </button>
            </div>
            {outcome_content.map(|content| match content {
                Content::ToolCalls(calls) => view! { <ToolCallList calls actions selection/> }.into_any(),
                content => view! { <ResponseContentBlock content/> }.into_any(),
            })}
            {if is_running {
                fn running_text(
                    inference_id: i64,
                    live_tokens: RwSignal<std::collections::HashMap<i64, String>>,
                ) -> String {
                    live_tokens
                        .get()
                        .get(&inference_id)
                        .cloned()
                        .unwrap_or_else(|| "Running…".to_string())
                }
                view! {
                    <div class="flex items-start gap-1">
                        <p class="whitespace-pre-wrap">{move || live_tokens.get().get(&inference_id).cloned().unwrap_or_else(|| "Running…".to_string())}</p>
                        <span class="text-xs text-base-content/60">"Streaming…"</span>
                        {move || view! { <CopyButton text=running_text(inference_id, live_tokens)/> }}
                    </div>
                }.into_any()
            } else {
                output_for_copy.map(|text| {
                    if text.is_empty() {
                        view! { <EmptyResponse/> }.into_any()
                    } else {
                        view! { <CopyableText text/> }.into_any()
                    }
                }).into_any()
            }}
        </div>
    }
}

/// Renders the detailed Inference view. It follows debugging order: the exact
/// reconstructed input first, then its recorded result; technical evidence is
/// available without obscuring either.
#[cfg(feature = "hydrate")]
#[component]
fn InferenceCard(
    inference: RecordedInference,
    selection: RwSignal<Option<InspectSelection>>,
    agents: RwSignal<AgentNames>,
    live_tokens: RwSignal<std::collections::HashMap<i64, String>>,
) -> impl IntoView {
    let is_running = matches!(inference.outcome, RecordedOutcome::Running);
    let (outcome_text, outcome_content, reasoning, usage) = outcome_parts(inference.outcome);
    view! {
        <div class="flex flex-col gap-2">
            <InferenceHeader
                agent_id=inference.agent_id
                chat_id=inference.chat_id
                history_entry_id=inference.history_entry_id
                chat_turn_id=inference.chat_turn_id
                parent_inference_id=inference.parent_inference_id
                selection
                agents
                model=inference.model
                duration_ms=inference.duration_ms
                usage
                prompt_verified=inference.prompt_evidence.is_some()
                model_prompt=inference.model_prompt
            />
            <InferenceTools tools=inference.request.tools/>
            <InferenceInput messages=inference.request.messages agent_id=inference.agent_id agents/>
            <InferenceOutput
                is_running
                inference_id=inference.id
                live_tokens
                outcome_content
                outcome_text
            />
            {(!reasoning.is_empty()).then(|| view! {
                <details class="border-t border-base-300 pt-1">
                    <summary class="cursor-pointer select-none">"Model working text (not sent to the player)"</summary>
                    <p class="mt-1 whitespace-pre-wrap text-base-content/60">{reasoning}</p>
                </details>
            })}
        </div>
    }
    .into_any()
}

/// What a recorded outcome shows: the text (an error shows as text), the tool calls, the
/// model's working text and its token use.
#[cfg(feature = "hydrate")]
fn outcome_parts(
    outcome: RecordedOutcome,
) -> (
    Option<String>,
    Option<Content>,
    String,
    Option<crate::inspection::Usage>,
) {
    match outcome {
        RecordedOutcome::Running => (None, None, String::new(), None),
        RecordedOutcome::Error(error) => {
            (Some(format!("error: {error}")), None, String::new(), None)
        }
        RecordedOutcome::Response(response) => match response.content {
            // Plain text can still be streaming into view live; render it
            // through the same reactive path as the running/error cases.
            Content::Text(text) => (Some(text), None, response.reasoning, Some(response.usage)),
            // Tool calls never stream as partial text - render their full
            // structure (each call's id/name/arguments) once the response
            // has actually completed.
            content => (
                None,
                Some(content),
                response.reasoning,
                Some(response.usage),
            ),
        },
    }
}

/// The inference's agent, the links to its parent and turn, and its technical details.
#[cfg(feature = "hydrate")]
#[component]
fn InferenceHeader(
    agent_id: i64,
    chat_id: i64,
    history_entry_id: i64,
    chat_turn_id: Option<i64>,
    parent_inference_id: Option<i64>,
    selection: RwSignal<Option<InspectSelection>>,
    agents: RwSignal<AgentNames>,
    model: String,
    duration_ms: Option<u64>,
    usage: Option<crate::inspection::Usage>,
    prompt_verified: bool,
    model_prompt: Option<String>,
) -> impl IntoView {
    view! {
        <div class="flex flex-wrap items-center gap-2">
            <h3 class="text-sm font-semibold">"Inference"</h3>
            <button class="btn btn-ghost btn-xs" on:click=move |_| selection.set(Some(InspectSelection::History { chat_id, entry_id: Some(history_entry_id) }))>
                {move || agent_label(agent_id, agents)}
            </button>
            {parent_inference_id.map(|parent| view! {
                <button class="btn btn-ghost btn-xs" on:click=move |_| selection.set(Some(InspectSelection::Inference(parent)))>
                    "Parent inference"
                </button>
            })}
            {chat_turn_id.map(|chat_turn_id| view! {
                <button class="btn btn-ghost btn-xs" on:click=move |_| selection.set(Some(InspectSelection::ChatTurn { id: chat_turn_id, entry_id: None }))>
                    "View turn"
                </button>
            })}
            <details class="dropdown dropdown-end ml-auto text-xs text-base-content/60">
                <summary class="btn btn-ghost btn-xs btn-square" aria-label="Technical details" title="Technical details">"…"</summary>
                <div class="dropdown-content z-10 mt-1 w-96 max-w-[80vw] rounded-box border border-base-300 bg-base-100 p-3 shadow">
                    <span>{format!("Model: {model}")}</span>
                    {duration_ms.map(|ms| view! { <span class="block">{format!("Inference time: {ms}ms")}</span> })}
                    {usage.map(|usage| view! { <span class="block">{format!("Token use: {} input + {} output", usage.input_tokens, usage.output_tokens)}</span> })}
                    {prompt_verified.then(|| view! { <span class="block">"Prompt reconstruction verified against generation evidence."</span> })}
                    {model_prompt.map(|prompt| view! {
                        <details class="mt-2 border-t border-base-300 pt-2">
                            <summary class="cursor-pointer select-none">"Exact formatted prompt"</summary>
                            <p class="mt-1 whitespace-pre-wrap font-mono text-xs">{prompt.clone()}</p>
                            <CopyButton text=prompt/>
                        </details>
                    })}
                </div>
            </details>
        </div>
    }
}

/// The tools the model was given, when it was given any.
#[cfg(feature = "hydrate")]
#[component]
fn InferenceTools(tools: Vec<crate::inspection::ToolDefinition>) -> impl IntoView {
    (!tools.is_empty()).then(|| view! {
        <section class="border-t border-base-300 pt-1">
            <details>
                <summary class="cursor-pointer select-none font-semibold">{format!("Tools ({})", tools.len())}</summary>
                <ul class="mt-1 space-y-1">
                    {tools.into_iter().map(|tool| {
                        let schema = serde_json::to_string_pretty(&tool.schema).unwrap_or_default();
                        view! {
                            <li>
                                <details>
                                    <summary class="cursor-pointer select-none"><span class="font-mono">{tool.name}</span></summary>
                                    <p class="mt-1 whitespace-pre-wrap">{tool.description}</p>
                                    <pre class="mt-1 overflow-x-auto whitespace-pre-wrap font-mono text-xs">{schema}</pre>
                                </details>
                            </li>
                        }
                    }).collect_view()}
                </ul>
            </details>
        </section>
    })
}

/// The messages the model was given.
#[cfg(feature = "hydrate")]
#[component]
fn InferenceInput(
    messages: Vec<crate::inspection::Message>,
    agent_id: i64,
    agents: RwSignal<AgentNames>,
) -> impl IntoView {
    view! {
        <section class="border-t border-base-300 pt-1">
            <h4 class="font-semibold">"Input"</h4>
            <ul class="mt-1 space-y-1">
                {messages.into_iter().map(|message| { let (role, origin) = (message.role.clone(), message.origin.clone()); view! {
                    <li>
                        <span class="font-semibold">{move || agents.with(|agents| message_label(role.clone(), origin.clone(), agents.by_id(agent_id)))}</span>
                        <ContentBlock content=message.content/>
                        {(!message.reasoning.is_empty()).then(|| view! {
                            <details class="text-base-content/60">
                                <summary class="cursor-pointer select-none">"Model working text (not sent to the player)"</summary>
                                <p class="mt-1 whitespace-pre-wrap">{message.reasoning}</p>
                            </details>
                        })}
                    </li>
                }}).collect_view()}
            </ul>
        </section>
    }
}

/// What the model produced: its tool calls, its text so far while it runs, or its text.
#[cfg(feature = "hydrate")]
#[component]
fn InferenceOutput(
    is_running: bool,
    inference_id: i64,
    live_tokens: RwSignal<std::collections::HashMap<i64, String>>,
    outcome_content: Option<Content>,
    outcome_text: Option<String>,
) -> impl IntoView {
    view! {
        <section class="border-t border-base-300 pt-1">
            <h4 class="font-semibold">"Output"</h4>
            {outcome_content.map(|content| view! { <ResponseContentBlock content/> })}
            {if is_running {
                view! {
                    <div class="flex items-start gap-1">
                        <p class="whitespace-pre-wrap">{move || running_text(inference_id, live_tokens)}</p>
                        <span class="text-xs text-base-content/60">"Streaming…"</span>
                        {move || view! { <CopyButton text=running_text(inference_id, live_tokens)/> }}
                    </div>
                }.into_any()
            } else {
                outcome_text.map(|text| {
                    if text.is_empty() {
                        view! { <EmptyResponse/> }.into_any()
                    } else {
                        view! { <CopyableText text/> }.into_any()
                    }
                }).into_any()
            }}
        </section>
    }
}

/// The text a running inference has produced so far.
#[cfg(feature = "hydrate")]
fn running_text(
    inference_id: i64,
    live_tokens: RwSignal<std::collections::HashMap<i64, String>>,
) -> String {
    live_tokens
        .get()
        .get(&inference_id)
        .cloned()
        .unwrap_or_else(|| "Running…".to_string())
}

/// The world agents navigator (user_declarations.md: "Browseable world
/// objects, descriptions, tools, agents and links to their chat histories"). Game Masters are not
/// listed: a GM chat belongs to a group that splits and merges, so they are reached through the chat graph, and the
/// server leaves them out. The list reads again when game data changes, for as long as the tab is open.
#[cfg(feature = "hydrate")]
#[component]
fn AgentsList(
    world_id: i64,
    initial: Vec<AgentInfo>,
    selection: RwSignal<Option<InspectSelection>>,
    changed: RwSignal<u64>,
) -> impl IntoView {
    let agents = RwSignal::new(initial);
    let load_error = RwSignal::new(None::<String>);
    refresh::refresh_when_changed(changed, load_error, move |busy| {
        fetch_json(
            format!("/world/{world_id}/inspect/agents"),
            "agent list",
            move |items| {
                agents.try_set(items);
                busy.try_set(false);
            },
            load_error,
        );
    });
    let listed = move || agents.get();
    view! {
        <div class="flex flex-col gap-1 text-sm">
        {move || load_error.get().map(|error| view! { <p class="text-error">{error}</p> })}
        <ul class="flex flex-col gap-1">
            <For
                each=listed
                // Drawn again when what the row says changes, such as after a character is renamed.
                key=|agent| (agent.id, agent_info_label(agent))
                children=move |agent| view! {
                    <li>
                        <button class="btn btn-ghost btn-sm w-full justify-start" on:click=move |_| selection.set(Some(InspectSelection::History { chat_id: agent.chat_id, entry_id: None }))>
                            {agent_info_label(&agent)}
                        </button>
                    </li>
                }
            />
        </ul>
        </div>
    }
}

/// Add the agents a page names to those the view knows.
#[cfg(feature = "hydrate")]
fn learn_agents(known: RwSignal<AgentNames>, named: Vec<AgentInfo>) {
    known.try_update(|known| known.learn(named));
}

/// The world object browser (user_declarations.md: present objects and their
/// relations without projecting them into a simplified display).
#[cfg(feature = "hydrate")]
#[component]
fn ObjectsView(
    world_id: i64,
    initial: WorldObjects,
    selection: RwSignal<Option<InspectSelection>>,
    changed: RwSignal<u64>,
) -> impl IntoView {
    let objects = RwSignal::new(initial);
    let search = RwSignal::new(String::new());
    let load_error = RwSignal::new(None::<String>);
    // What the first page of the list was asked with: the selected object, or the last search.
    let query = RwSignal::new(match selection.get_untracked() {
        Some(InspectSelection::Objects { object_type, id }) => objects_query(object_type, id),
        _ => String::new(),
    });
    // The list reads again what it shows when game data changes, leaving the search and the pages loaded alone.
    let root = NodeRef::<leptos::html::Div>::new();
    let list = ObjectList {
        world_id,
        objects,
        query,
        root,
        error: load_error,
    };
    refresh::refresh_when_changed(changed, load_error, move |busy| list.read_shown(busy));
    view! {
        <div node_ref=root class="flex flex-col gap-3 text-sm">
            <div class="rounded bg-base-200 p-2">
                <p class="font-semibold">{move || objects.with(|objects| format!("{} (time {})", objects.name, objects.time))}</p>
                <p class="whitespace-pre-wrap text-base-content/60">{move || objects.with(|objects| objects.storyteller_summary.clone())}</p>
                {move || {
                    let initial_prompt = objects.with(|objects| objects.initial_prompt.clone());
                    (!initial_prompt.is_empty()).then(|| view! {
                        <details class="mt-1">
                            <summary class="cursor-pointer select-none text-base-content/60">"Initial prompt"</summary>
                            <p class="whitespace-pre-wrap">{initial_prompt}</p>
                        </details>
                    })
                }}
                {move || {
                    let gm_notes = objects.with(|objects| objects.gm_notes.clone());
                    (!gm_notes.is_empty()).then(|| view! { <p class="whitespace-pre-wrap text-base-content/60">{format!("GM notes: {gm_notes}")}</p> })
                }}
                {move || {
                    let storyteller_notes = objects.with(|objects| objects.storyteller_notes.clone());
                    (!storyteller_notes.is_empty()).then(|| view! { <p class="whitespace-pre-wrap text-base-content/60">{format!("Storyteller notes: {storyteller_notes}")}</p> })
                }}
            </div>
            <form class="flex gap-1" on:submit=move |event| {
                event.prevent_default();
                let encoded = js_sys::encode_uri_component(&search.get_untracked()).as_string().expect("encoded world object search is a string");
                let applied = format!("?search={encoded}");
                query.set(applied.clone());
                fetch_json(format!("/world/{world_id}/inspect/objects{applied}"), "world object search", move |page| objects.set(page), load_error);
            }>
                <input class="input input-sm min-w-0 flex-1" placeholder="Search name, type, or ID" prop:value=move || search.get() on:input=move |event| search.set(event_target_value(&event))/>
                <button class="btn btn-sm" type="submit">"Search"</button>
            </form>
            {move || load_error.get().map(|error| view! { <p class="text-error">{error}</p> })}
            <ul class="flex flex-col gap-1">
                <For
                    each=move || objects.with(|objects| objects.objects.clone())
                    key=object_key
                    children=move |object| view! { <ObjectRow object selection/> }
                />
            </ul>
            {move || objects.get().cursor.map(|cursor| view! {
                <button class="btn btn-outline btn-sm self-start" on:click=move |_| {
                    let url = format!("/world/{world_id}/inspect/objects{}", with_param(&query.get_untracked(), &format!("after={}", cursor_param(&cursor))));
                    fetch_json(url, "next world object page", move |next: WorldObjects| objects.update(|current| { current.objects.extend(next.objects); current.cursor = next.cursor; }), load_error);
                }>
                    "Load more"
                </button>
            })}
        </div>
    }
}

/// One object of the list: what it is, its description and fields, and links to the objects it relates to.
#[cfg(feature = "hydrate")]
#[component]
fn ObjectRow(object: GameObject, selection: RwSignal<Option<InspectSelection>>) -> impl IntoView {
    let object_type = object.object_type;
    let id = object.id;
    view! {
        <li class=move || if matches!(selection.get(), Some(InspectSelection::Objects { object_type: Some(kind), id: Some(selected_id) }) if kind == object_type && selected_id == id) { "rounded bg-primary/20 p-2" } else { "rounded bg-base-200 p-2" }>
            <button class="font-semibold text-left hover:underline" on:click=move |_| selection.set(Some(InspectSelection::Objects { object_type: Some(object_type), id: Some(id) }))>
                {format!("{} {} ({})", object.object_type.as_str(), object.name, object.id)}
            </button>
            <p class="whitespace-pre-wrap">{object.description}</p>
            {(!object.fields.is_empty()).then(|| view! {
                <dl class="mt-1 text-base-content/60">{object.fields.into_iter().map(|field| view! { <div>{format!("{}: {}", field.label, field.value)}</div> }).collect_view()}</dl>
            })}
            {(!object.relationships.is_empty()).then(|| view! {
                <div class="mt-1 flex flex-wrap gap-1">{object.relationships.into_iter().map(|link| {
                    let link_type = link.object_type;
                    let link_id = link.id;
                    view! { <button class="badge badge-outline badge-sm" on:click=move |_| selection.set(Some(InspectSelection::Objects { object_type: Some(link_type), id: Some(link_id) }))>{format!("{} {} ({})", link_type.as_str(), link.label, link_id)}</button> }
                }).collect_view()}</div>
            })}
            {(!object.gm_notes.is_empty()).then(|| view! { <p class="whitespace-pre-wrap text-base-content/60">{format!("GM notes: {}", object.gm_notes)}</p> })}
            {(!object.storyteller_notes.is_empty()).then(|| view! { <p class="whitespace-pre-wrap text-base-content/60">{format!("Storyteller notes: {}", object.storyteller_notes)}</p> })}
        </li>
    }
}

/// What identifies a row as a list shows it: which one it is and everything about it, so a row that has not
/// changed is kept and one that has is drawn again.
#[cfg(feature = "hydrate")]
fn content_key(kind: &str, id: i64, value: &impl serde::Serialize) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(value)
        .expect("a row serializes")
        .hash(&mut hasher);
    format!("{kind}-{id}-{:x}", hasher.finish())
}

#[cfg(feature = "hydrate")]
fn object_key(object: &GameObject) -> String {
    content_key(object.object_type.as_str(), object.id, object)
}

/// The parameters that ask for one object, or for none in particular.
#[cfg(feature = "hydrate")]
fn objects_query(object_type: Option<ObjectType>, id: Option<i64>) -> String {
    let mut parameters = Vec::new();
    if let Some(object_type) = object_type {
        parameters.push(format!("type={}", object_type.as_str()));
    }
    if let Some(id) = id {
        parameters.push(format!("id={id}"));
    }
    if parameters.is_empty() {
        String::new()
    } else {
        format!("?{}", parameters.join("&"))
    }
}

/// \`query\` (empty or starting with \`?\`) with one more parameter.
#[cfg(feature = "hydrate")]
fn with_param(query: &str, parameter: &str) -> String {
    if query.is_empty() {
        format!("?{parameter}")
    } else {
        format!("{query}&{parameter}")
    }
}

#[cfg(feature = "hydrate")]
fn cursor_param(cursor: &crate::inspection::WorldObjectCursor) -> String {
    js_sys::encode_uri_component(
        &serde_json::to_string(cursor).expect("world object cursor serializes"),
    )
    .as_string()
    .expect("an encoded world object cursor is a string")
}

/// What the object list is made of, so that reading it again takes one value: the objects shown, what the first page
/// was asked with, the view's root (for keeping the pane where it is) and where a failure is reported.
#[cfg(feature = "hydrate")]
#[derive(Clone, Copy)]
struct ObjectList {
    world_id: i64,
    objects: RwSignal<WorldObjects>,
    query: RwSignal<String>,
    root: NodeRef<leptos::html::Div>,
    error: RwSignal<Option<String>>,
}

#[cfg(feature = "hydrate")]
impl ObjectList {
    /// Read again what the list shows: the same query, as many objects as are shown (at least a page), and on to
    /// the end if the list already reached it, so an object made since is not left out. A reply for a list that has
    /// since changed, because the developer searched or loaded more, is dropped and read again.
    fn read_shown(self, busy: RwSignal<bool>) {
        let (Some((shown, at_end)), Some(asked)) = (
            self.objects
                .try_with_untracked(|objects| (objects.objects.len(), objects.cursor.is_none())),
            self.query.try_get_untracked(),
        ) else {
            return;
        };
        self.read_through(busy, shown, at_end, asked, None);
    }

    /// The first `shown` objects of `asked` (all of them if `to_the_end`), page by page, merged into `collected`,
    /// then drawn.
    fn read_through(
        self,
        busy: RwSignal<bool>,
        shown: usize,
        to_the_end: bool,
        asked: String,
        collected: Option<WorldObjects>,
    ) {
        let parameter = match collected
            .as_ref()
            .and_then(|collected| collected.cursor.as_ref())
        {
            Some(cursor) => format!("after={}", cursor_param(cursor)),
            None => format!("limit={}", shown.clamp(50, 200)),
        };
        let url = format!(
            "/world/{}/inspect/objects{}",
            self.world_id,
            with_param(&asked, &parameter)
        );
        fetch_json(
            url,
            "world objects update",
            move |page: WorldObjects| {
                let read = match collected.clone() {
                    Some(mut collected) => {
                        collected.objects.extend(page.objects);
                        collected.cursor = page.cursor;
                        collected
                    }
                    None => page,
                };
                if read.cursor.is_some() && (to_the_end || read.objects.len() < shown) {
                    self.read_through(busy, shown, to_the_end, asked.clone(), Some(read));
                    return;
                }
                let still_asked = self
                    .objects
                    .try_with_untracked(|objects| objects.objects.len())
                    == Some(shown)
                    && self.query.try_get_untracked().as_deref() == Some(asked.as_str());
                if !still_asked {
                    self.read_shown(busy);
                    return;
                }
                if self.objects.try_with_untracked(|objects| *objects != read) == Some(true) {
                    refresh::keeping_place(self.root, || {
                        self.objects.try_set(read);
                    });
                }
                busy.try_set(false);
            },
            self.error,
        );
    }
}

/// Fetches one inspection route into `on_success`, reporting any failure through `error`, which a success
/// clears. For a view that owns its error message and takes it with it when it closes.
#[cfg(feature = "hydrate")]
fn fetch_json<T: serde::de::DeserializeOwned + 'static>(
    url: String,
    label: &'static str,
    on_success: impl Fn(T) + 'static,
    error: RwSignal<Option<String>>,
) {
    spawn_local(async move {
        match read_json::<T>(url, label).await {
            Ok(fetched) => {
                error.set(None);
                on_success(fetched);
            }
            Err(failure) => error.set(Some(failure)),
        }
    });
}

/// Fetches one inspection route and deserializes its JSON body, or says why it could not. Shared by every view the
/// pane can show - the fetch/validate/parse mechanics are identical, only the URL and the deserialize target differ.
#[cfg(feature = "hydrate")]
async fn read_json<T: serde::de::DeserializeOwned>(
    url: String,
    label: &'static str,
) -> Result<T, String> {
    let window = web_sys::window()
        .ok_or_else(|| format!("Could not open the {label}: no browser window is available."))?;
    let response = JsFuture::from(window.fetch_with_str(&url))
        .await
        .map_err(|js_error| format!("Could not open the {label}: {js_error:?}"))?
        .dyn_into::<WebResponse>()
        .map_err(|_| format!("The {label} returned an invalid browser response."))?;
    let unreadable =
        |js_error: JsValue| format!("Could not read the {label} response: {js_error:?}");
    let body = JsFuture::from(response.text().map_err(unreadable)?)
        .await
        .map_err(unreadable)?
        .as_string()
        .unwrap_or_default();
    if !response.ok() {
        return Err(format!(
            "The {label} request failed (HTTP {}): {body}",
            response.status()
        ));
    }
    serde_json::from_str::<T>(&body)
        .map_err(|parse_error| format!("Could not parse the {label}: {parse_error}"))
}

#[island]
pub fn PlayerChat(
    world_id: i64,
    character_id: i64,
    after_message_id: Option<i64>,
    developer_mode: bool,
    children: Children,
) -> impl IntoView {
    #[cfg(not(feature = "hydrate"))]
    let _ = (world_id, character_id, after_message_id, developer_mode);
    let entries = RwSignal::new(Vec::<ChatEntry>::new());
    let can_act = RwSignal::new(false);
    let activity = RwSignal::new(None::<ChatActivity>);
    // Whether the server last reported this player's hand as raised.
    let hand_raised = RwSignal::new(false);
    let disconnected = RwSignal::new(false);
    let chat = NodeRef::<leptos::html::Ol>::new();
    let input = NodeRef::<leptos::html::Input>::new();
    let inspector = Inspector::new(world_id, developer_mode, None);
    let PaneState {
        selection: inspecting,
        open: inspect_open,
        last_selection: last_inspecting,
        ..
    } = inspector.pane;
    let (narrow_inspect, developer_mode) = (inspector.narrow, inspector.developer_mode);
    #[cfg(feature = "hydrate")]
    let dev_error = inspector.error;

    #[cfg(feature = "hydrate")]
    let signals = ChatSignals {
        entries,
        can_act,
        activity,
        hand_raised,
        disconnected,
    };
    #[cfg(feature = "hydrate")]
    let socket = connect_player_chat(world_id, character_id, after_message_id, signals);

    #[cfg(feature = "hydrate")]
    let interrupt_socket = socket.clone();
    #[cfg(feature = "hydrate")]
    let never_mind_socket = socket.clone();

    #[cfg(feature = "hydrate")]
    let at_bottom = follow_chat_bottom(chat, entries, activity);

    let on_submit = move |event: leptos::ev::SubmitEvent| {
        event.prevent_default();
        #[cfg(feature = "hydrate")]
        submit_chat_message(signals, input, &socket, &at_bottom);
    };

    // Interrupt and Never mind are control messages with no model work; the
    // server decides what they do and reports the result back.
    let on_interrupt = move |_| {
        #[cfg(feature = "hydrate")]
        send_control(&interrupt_socket, entries, &ClientEvent::Interrupt);
    };
    let on_never_mind = move |_| {
        #[cfg(feature = "hydrate")]
        send_control(&never_mind_socket, entries, &ClientEvent::NeverMind);
    };

    #[cfg(feature = "hydrate")]
    watch_inspect_clicks(chat, inspecting, developer_mode, dev_error);

    let body = view! {
        <div class="flex min-h-0 flex-1 gap-3">
            <div class=move || if developer_mode.get() && narrow_inspect.get() { "hidden min-h-0 flex-1 flex-col sm:flex" } else { "flex min-h-0 flex-1 flex-col" }>
                <ChatLog chat entries developer_mode>{children()}</ChatLog>
                {chat_status_line(activity, hand_raised, disconnected)}
                <ChatForm
                    input can_act hand_raised disconnected
                    on_submit
                    on_interrupt
                    on_never_mind
                />
            </div>
            {inspector.panel()}
        </div>
    }
    .into_any();

    view! {
        <main class="h-dvh bg-base-200 p-3 sm:p-6">
            <section class=move || format!(
                "mx-auto flex h-[calc(100dvh-1.5rem)] {} flex-col rounded-box bg-base-100 shadow-xl sm:h-[calc(100dvh-3rem)]",
                if developer_mode.get() { "max-w-7xl" } else { "max-w-5xl" },
            )>
                <header class="navbar border-b border-base-300 px-4">
                    <h1 class="text-xl font-semibold">"Cairnworld"</h1>
                    <span class="ml-auto badge badge-primary badge-outline">"Adventure chat"</span>
                    {move || developer_mode.get().then(|| view! { <span class="badge badge-error ml-2">"Developer Mode"</span> })}
                </header>
                {move || developer_mode.get().then(|| view! {
                    <NarrowPaneTabs narrow_inspect inspect_open inspecting last_inspecting/>
                })}
                <div class="flex min-h-0 flex-1 p-3 sm:p-5">{body}</div>
            </section>
        </main>
    }
    .into_any()
}

/// New entries scroll the chat down only while the reader is already at the
/// bottom; someone reading earlier messages is not pulled away. Returns whether
/// the reader is at the bottom; sending a message brings them back to it.
#[cfg(feature = "hydrate")]
fn follow_chat_bottom(
    chat: NodeRef<leptos::html::Ol>,
    entries: RwSignal<Vec<ChatEntry>>,
    activity: RwSignal<Option<ChatActivity>>,
) -> std::rc::Rc<std::cell::Cell<bool>> {
    let at_bottom = std::rc::Rc::new(std::cell::Cell::new(true));
    let listening = std::rc::Rc::new(std::cell::Cell::new(false));
    let tracked = at_bottom.clone();
    Effect::new(move |_| {
        entries.track();
        activity.track();
        let Some(chat) = chat.get() else {
            return;
        };
        let chat: HtmlElement = chat.unchecked_into();
        if !listening.replace(true) {
            let at_bottom = tracked.clone();
            let element = chat.clone();
            let on_scroll = Closure::<dyn FnMut(Event)>::new(move |_| {
                at_bottom.set(
                    element.scroll_height() - element.scroll_top() - element.client_height() <= 24,
                );
            });
            let _ =
                chat.add_event_listener_with_callback("scroll", on_scroll.as_ref().unchecked_ref());
            on_scroll.forget();
        }
        if tracked.get() {
            chat.set_scroll_top(chat.scroll_height());
        }
    });
    at_bottom
}

/// The conversation so far: the server-rendered history, then the live entries.
#[component]
fn ChatLog(
    chat: NodeRef<leptos::html::Ol>,
    entries: RwSignal<Vec<ChatEntry>>,
    developer_mode: RwSignal<bool>,
    children: Children,
) -> impl IntoView {
    view! {
        <ol id="chat" class="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto px-1 py-4" node_ref=chat aria-live="polite">
            {children()}
            {move || {
                let developer_mode = developer_mode.get();
                entries.get().into_iter().map(move |entry| {
                    view! { <ChatEntryView entry developer_mode/> }
                }).collect_view()
            }}
        </ol>
    }
}

/// The message box and its buttons.
#[component]
fn ChatForm(
    input: NodeRef<leptos::html::Input>,
    can_act: RwSignal<bool>,
    hand_raised: RwSignal<bool>,
    disconnected: RwSignal<bool>,
    on_submit: impl Fn(leptos::ev::SubmitEvent) + 'static,
    on_interrupt: impl Fn(leptos::ev::MouseEvent) + 'static,
    on_never_mind: impl Fn(leptos::ev::MouseEvent) + 'static,
) -> impl IntoView {
    view! {
        <form id="message" class="join w-full" on:submit=on_submit>
            <input class="input join-item min-w-0 flex-1" node_ref=input name="text" autocomplete="off" placeholder="Write a message…" disabled=move || disconnected.get()/>
            // Interrupt turns into Never mind while this player's hand is up,
            // and Never mind is not shown at all otherwise.
            <button id="interrupt" class="btn join-item" type="button"
                hidden=move || hand_raised.get() disabled=move || disconnected.get()
                on:click=on_interrupt>"Interrupt"</button>
            <button id="never-mind" class="btn join-item" type="button"
                hidden=move || !hand_raised.get() disabled=move || disconnected.get()
                on:click=on_never_mind>"Never mind"</button>
            <button class="btn btn-primary join-item" type="submit" disabled=move || !can_act.get() || disconnected.get()>"Send"</button>
        </form>
    }
}

/// Send the typed message, show it at once as the player's own entry, and wait
/// for the reply; nothing happens while the player cannot act or the input is
/// empty.
#[cfg(feature = "hydrate")]
fn submit_chat_message(
    signals: ChatSignals,
    input: NodeRef<leptos::html::Input>,
    socket: &Rc<RefCell<Option<WebSocket>>>,
    at_bottom: &std::cell::Cell<bool>,
) {
    let ChatSignals {
        entries,
        can_act,
        disconnected,
        ..
    } = signals;
    if !can_act.get() || disconnected.get() {
        return;
    }
    let Some(input_element) = input.get() else {
        return;
    };
    let text = input_element.value();
    if text.trim().is_empty() {
        return;
    }
    match send_client_event(socket, &ClientEvent::Message { text: text.clone() }) {
        None => {}
        Some(Ok(())) => {
            at_bottom.set(true);
            entries.update(|entries| {
                entries.push(ChatEntry {
                    role: ChatRole::User,
                    text,
                    speaker: None,
                    mine: false,
                    whispered: false,
                    id: None,
                    chat_turn_id: None,
                })
            });
            input_element.set_value("");
            can_act.set(false);
        }
        Some(Err(error)) => add_notice(entries, format!("Could not send message: {error}")),
    }
}

/// The Chat and Inspect tabs that choose between the two panes on a narrow
/// screen, where Developer Mode cannot show them side by side.
#[component]
fn NarrowPaneTabs(
    narrow_inspect: RwSignal<bool>,
    inspect_open: RwSignal<bool>,
    inspecting: RwSignal<Option<InspectSelection>>,
    last_inspecting: RwSignal<Option<InspectSelection>>,
) -> impl IntoView {
    view! {
        <div class="join mx-3 mt-3 sm:hidden" role="tablist" aria-label="Game panes">
            <button id="chat-tab" class="btn join-item flex-1" class:btn-primary=move || !narrow_inspect.get() on:click=move |_| narrow_inspect.set(false) role="tab" aria-selected=move || !narrow_inspect.get()>"Chat"</button>
            <button id="inspect-tab" class="btn join-item flex-1" class:btn-primary=move || narrow_inspect.get() on:click=move |_| {
                narrow_inspect.set(true);
                if !inspect_open.get_untracked() {
                    inspect_open.set(true);
                    if inspecting.get_untracked().is_none() {
                        inspecting.set(last_inspecting.get_untracked().or(Some(InspectSelection::Agents)));
                    }
                }
            } role="tab" aria-selected=move || narrow_inspect.get()>"Inspect"</button>
        </div>
    }
}

/// A single delegated click listener on the chat container: `#chat`'s live
/// entries and its opaque, non-reactive SSR history (see `ChatTranscript`)
/// both render a plain `data-inspect-chat-turn` attribute, so one listener
/// covers both without the static history needing its own reactivity.
#[cfg(feature = "hydrate")]
fn watch_inspect_clicks(
    chat: NodeRef<leptos::html::Ol>,
    inspecting: RwSignal<Option<InspectSelection>>,
    developer_mode: RwSignal<bool>,
    dev_error: RwSignal<Option<String>>,
) {
    Effect::new(move |_| {
        let Some(chat) = chat.get() else { return };
        let chat: HtmlElement = chat.unchecked_into();
        let on_click = Closure::<dyn Fn(Event)>::new(move |event: Event| {
            // The static SSR history's data-inspect-chat-turn attributes do
            // not repaint on a live mode toggle (see PlayerChat's doc
            // comment); this check is what actually makes a live-disabled
            // page stop honoring them, not just hide the pane chrome.
            if !developer_mode.get_untracked() {
                return;
            }
            let Some(target) = event
                .target()
                .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
            else {
                return;
            };
            let Some(entry) = target.closest("[data-inspect-chat-turn]").ok().flatten() else {
                return;
            };
            let Some(chat_turn_id) = entry
                .get_attribute("data-inspect-chat-turn")
                .and_then(|id| id.parse().ok())
            else {
                return;
            };
            let entry_id = entry
                .get_attribute("data-inspect-entry")
                .and_then(|id| id.parse().ok());
            inspecting.set(Some(InspectSelection::ChatTurn {
                id: chat_turn_id,
                entry_id,
            }));
        });
        match chat.add_event_listener_with_callback("click", on_click.as_ref().unchecked_ref()) {
            Ok(()) => on_click.forget(),
            Err(error) => dev_error.set(Some(format!(
                "Could not listen for inspection links: {error:?}"
            ))),
        }
    });
}

/// What a world being made is doing, kept up to date in place while the page
/// stays open; the page reloads once, when the world is ready or has stopped.
#[island]
pub fn GenerationProgressPanel(
    world_id: i64,
    progress: crate::inspection::GenerationProgress,
) -> impl IntoView {
    #[cfg(not(feature = "hydrate"))]
    let _ = world_id;
    let phase = RwSignal::new(progress.phase);
    let inferences = RwSignal::new(progress.inferences);
    let objects = RwSignal::new(progress.objects);
    let error = RwSignal::new(None::<String>);
    let connected = RwSignal::new(false);
    #[cfg(feature = "hydrate")]
    follow_generation(world_id, phase, inferences, objects, connected, error);
    view! {
        <div class="alert" id="generation-progress" role="status" data-connected=move || connected.get().to_string()>
            <div>
                <p class="font-semibold">{move || phase.get()}</p>
                <p>{move || format!("{} inferences so far. Objects made: {}.", inferences.get(), objects.get())}</p>
                {move || error.get().map(|message| view! { <p class="text-error">{message}</p> })}
            </div>
        </div>
    }
}

#[cfg(feature = "hydrate")]
fn follow_generation(
    world_id: i64,
    phase: RwSignal<String>,
    inferences: RwSignal<i64>,
    objects: RwSignal<String>,
    connected: RwSignal<bool>,
    error: RwSignal<Option<String>>,
) {
    let url = match websocket_url(&format!("/world/{world_id}/progress/ws")) {
        Ok(url) => url,
        Err(message) => {
            error.set(Some(format!("Progress cannot update: {message}.")));
            return;
        }
    };
    let websocket = match WebSocket::new(&url) {
        Ok(websocket) => websocket,
        Err(failure) => {
            error.set(Some(format!("Progress cannot update: {failure:?}")));
            return;
        }
    };
    let on_message = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        let Some(text) = event
            .dyn_ref::<MessageEvent>()
            .and_then(|message| message.data().as_string())
        else {
            return;
        };
        match serde_json::from_str::<ServerEvent>(&text) {
            Ok(ServerEvent::Progress(progress)) => {
                phase.set(progress.phase);
                inferences.set(progress.inferences);
                objects.set(progress.objects);
                // The rest of the page reads that the world is ready by itself.
            }
            Ok(ServerEvent::Stopping) => error.set(Some(
                "The server is stopping. Reload this page once it is running again.".into(),
            )),
            Ok(_) => {}
            Err(failure) => error.set(Some(format!("Progress sent an invalid message: {failure}"))),
        }
    });
    websocket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    // The browser owns this callback until the document unloads with its WebSocket.
    on_message.forget();
    let on_open = Closure::<dyn FnMut(Event)>::new(move |_| connected.set(true));
    websocket.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    on_open.forget();
    let on_close = Closure::<dyn FnMut(Event)>::new(move |_| {
        connected.set(false);
        if error.get_untracked().is_none() {
            error.set(Some(
                "Progress updates stopped. Reload to reconnect.".into(),
            ));
        }
    });
    websocket.set_onclose(Some(on_close.as_ref().unchecked_ref()));
    on_close.forget();
}

/// Count up `changes` each time the server says game data changed, on the socket at `path`, and once when the
/// socket opens, for what changed between the page being made and the socket being open. The server says
/// nothing else: the page reads what it shows itself.
#[cfg(feature = "hydrate")]
fn follow_changes(path: String, changes: RwSignal<u64>, notice: RwSignal<Option<String>>) {
    let url = match websocket_url(&path) {
        Ok(url) => url,
        Err(message) => {
            notice.set(Some(format!("This page cannot update itself: {message}.")));
            return;
        }
    };
    let websocket = match WebSocket::new(&url) {
        Ok(websocket) => websocket,
        Err(failure) => {
            notice.set(Some(format!("This page cannot update itself: {failure:?}")));
            return;
        }
    };
    let on_message = Closure::<dyn FnMut(Event)>::new(move |_| {
        changes.try_update(|changes| *changes += 1);
    });
    websocket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    // The browser owns this callback until the document unloads with its WebSocket.
    on_message.forget();
    let on_open = Closure::<dyn FnMut(Event)>::new(move |_| {
        changes.try_update(|changes| *changes += 1);
    });
    websocket.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    on_open.forget();
    let on_close = Closure::<dyn FnMut(Event)>::new(move |_| {
        notice.try_set(Some(
            "This page stopped updating itself. Reload to reconnect.".into(),
        ));
    });
    websocket.set_onclose(Some(on_close.as_ref().unchecked_ref()));
    on_close.forget();
}

/// A websocket address on this page's own host.
#[cfg(feature = "hydrate")]
fn websocket_url(path: &str) -> Result<String, String> {
    let location = web_sys::window()
        .ok_or("no browser window is available")?
        .location();
    let scheme = if location.protocol().ok().as_deref() == Some("https:") {
        "wss"
    } else {
        "ws"
    };
    let host = location
        .host()
        .map_err(|_| "could not determine the browser host".to_string())?;
    Ok(format!("{scheme}://{host}{path}"))
}

/// The Inspect panel on a world's own page, so Developer Mode can follow a world that has no interaction
/// group to play in yet. It is on the page whether or not Developer Mode is on and appears or disappears as the
/// mode changes; it starts open on the agent list. Beside the page on wide screens, below it on narrow ones.
#[island]
pub fn WorldInspector(world_id: i64, developer_mode: bool) -> impl IntoView {
    let inspector = Inspector::new(world_id, developer_mode, Some(InspectSelection::Agents));
    #[cfg(feature = "hydrate")]
    Effect::new(move |_| {
        if inspector.developer_mode.get() {
            inspector.pane.open.set(true);
            inspector.narrow.set(true);
        }
    });
    move || {
        inspector.developer_mode.get().then(|| view! {
            <div class="w-full lg:sticky lg:top-8 lg:flex lg:h-[calc(100dvh-4rem)] lg:w-auto lg:shrink-0">
                {inspector.panel()}
            </div>
        })
    }
}

fn chat_status_line(
    activity: RwSignal<Option<ChatActivity>>,
    hand_raised: RwSignal<bool>,
    disconnected: RwSignal<bool>,
) -> AnyView {
    (move || {
        if disconnected.get() {
            view! {
                <p id="chat-status" class="px-2 pb-2 text-sm text-base-content/60" role="status">
                    "Connection lost. Reload to reconnect."
                </p>
            }
            .into_any()
        } else if hand_raised.get() {
            view! {
                <p id="chat-status" class="px-2 pb-2 text-sm text-base-content/60" role="status">
                    "Your hand is up. NPCs wait for you: send a message, or Never mind to continue."
                </p>
            }
            .into_any()
        } else {
            activity
                .get()
                .map(|activity| view! {
                    <p id="chat-status" class="flex items-center gap-2 px-2 pb-2 text-sm text-base-content/60" role="status">
                        <span class="loading loading-dots loading-xs" aria-hidden="true"></span>
                        {chat_activity_text(activity)}
                    </p>
                })
                .into_any()
        }
    })
    .into_any()
}

fn chat_activity_text(activity: ChatActivity) -> &'static str {
    match activity {
        ChatActivity::StartingGame => "The game is starting: its model is still loading…",
        ChatActivity::WorldBeingCreated => {
            "This world is still being created. You can start once it is ready."
        }
        ChatActivity::PreparingOpening => "The game is preparing its first response…",
        ChatActivity::Responding => "The game is responding…",
    }
}

/// Owner-only Developer Mode toggle. Enabling requires an explicit warning
/// modal, shown with the real `<dialog>` element (`showModal`/`close`) so it
/// is a true modal - focus-trapped, dismissible with Escape, and rendered
/// above the rest of the page - not an inline block sharing the page flow.
/// Disabling needs no warning, so it is a plain form outside this island
/// (see `WorldDetail`). Recording always runs regardless of this toggle -
/// only visibility to active members changes.
#[component]
pub fn DeveloperModeEnableButton(world_id: i64) -> impl IntoView {
    let dialog_id = format!("developer-mode-warning-{world_id}");
    let action_path = format!("/world/{world_id}/developer-mode");
    view! {
        <button class="btn btn-warning btn-sm" type="button" command="show-modal" commandfor=dialog_id.clone()>"Enable Developer Mode"</button>
        <dialog id=dialog_id.clone() class="modal">
            <div class="modal-box">
                <h3 class="text-lg font-bold">"Enable Developer Mode?"</h3>
                <p class="py-2">
                    "Enabling Developer Mode exposes complete internal game state - "
                    "every agent's raw chat history, exact model input/output, and "
                    "world objects - to every active player. This is effectively "
                    "cheating for a real game. It becomes visible to all players "
                    "immediately."
                </p>
                <div class="modal-action">
                    <form action=action_path.clone() method="post">
                        <input type="hidden" name="enabled" value="true"/>
                        <button class="btn btn-warning btn-sm" type="submit">"Enable anyway"</button>
                    </form>
                    <button class="btn btn-ghost btn-sm" type="button" command="close" commandfor=dialog_id.clone()>"Cancel"</button>
                </div>
            </div>
            <form method="dialog" class="modal-backdrop">
                <button>"close"</button>
            </form>
        </dialog>
    }
}

#[component]
pub fn ChatTranscript(
    history: Vec<ChatEntry>,
    #[prop(default = false)] developer_mode: bool,
) -> impl IntoView {
    history
        .into_iter()
        .map(|entry| view! { <ChatEntryView entry developer_mode/> })
        .collect_view()
}

#[component]
fn ChatEntryView(entry: ChatEntry, #[prop(default = false)] developer_mode: bool) -> impl IntoView {
    // Chat bubbles are the conversation with the player's own agent, on the
    // right for the player and the left for the agent. A character's words are
    // events in the world: other characters on the left in a different colour,
    // the player's own character on the right in a third, each headed by name.
    let speaker = entry.speaker.clone().unwrap_or_default();
    let (class, bubble, header) = match entry.role {
        ChatRole::User => (
            "chat chat-end",
            "chat-bubble chat-bubble-primary",
            Some("You".to_string()),
        ),
        ChatRole::Assistant => (
            "chat chat-start",
            "chat-bubble",
            Some("Your agent".to_string()),
        ),
        ChatRole::Narration => (
            "rounded-box bg-base-200 px-4 py-3 text-sm text-base-content/80",
            "",
            None,
        ),
        ChatRole::Speech => {
            let who = match (entry.mine, entry.whispered) {
                (true, true) => format!("{speaker} (your character) whispers"),
                (true, false) => format!("{speaker} (your character)"),
                (false, true) => format!("{speaker} whispers"),
                (false, false) => speaker,
            };
            if entry.mine {
                ("chat chat-end", "chat-bubble chat-bubble-accent", Some(who))
            } else {
                (
                    "chat chat-start",
                    "chat-bubble chat-bubble-secondary",
                    Some(who),
                )
            }
        }
        ChatRole::Notice => ("alert alert-warning text-sm", "", None),
    };
    let gm = entry.role == ChatRole::Narration;
    // Only present when Developer Mode is on: an ordinary player's page never
    // carries a chat turn id, matching design.md - enabling changes visibility,
    // not what is recorded. A delegated click listener on #chat reads this.
    let inspect = developer_mode.then_some(entry.chat_turn_id).flatten();
    let class = if inspect.is_some() {
        format!("{class} cursor-pointer hover:opacity-80")
    } else {
        class.to_string()
    };
    view! {
        <li class=class data-role=chat_role_name(entry.role) data-speaker=entry.speaker data-inspect-chat-turn=inspect.map(|id| id.to_string()) data-inspect-entry=entry.id.map(|id| id.to_string())>
            {gm.then(|| view! { <span class="badge badge-outline badge-sm mb-2">"GM"</span> })}
            {header.map(|header| view! { <div class="chat-header text-xs opacity-70">{header}</div> })}
            <div class=bubble>{entry.text}</div>
        </li>
    }
}

pub fn chat_role_name(role: ChatRole) -> &'static str {
    match role {
        ChatRole::User => "user",
        ChatRole::Assistant => "assistant",
        ChatRole::Narration => "narration",
        ChatRole::Speech => "speech",
        ChatRole::Notice => "notice",
    }
}

/// The page state the chat socket updates.
#[cfg(feature = "hydrate")]
#[derive(Clone, Copy)]
struct ChatSignals {
    entries: RwSignal<Vec<ChatEntry>>,
    can_act: RwSignal<bool>,
    activity: RwSignal<Option<ChatActivity>>,
    hand_raised: RwSignal<bool>,
    disconnected: RwSignal<bool>,
}

#[cfg(feature = "hydrate")]
impl ChatSignals {
    /// Show what the server sent.
    fn apply(self, world_id: i64, event: ServerEvent) {
        match event {
            ServerEvent::Entry {
                role,
                text,
                speaker,
                mine,
                whispered,
                id,
                chat_turn_id,
            } => upsert_chat_entry(
                self.entries,
                ChatEntry {
                    role,
                    text,
                    speaker,
                    mine,
                    whispered,
                    id,
                    chat_turn_id,
                },
            ),
            ServerEvent::Activity { activity } => self.activity.set(Some(activity)),
            ServerEvent::CanAct { value } => {
                self.can_act.set(value);
                if value {
                    self.activity.set(None);
                }
            }
            ServerEvent::Control { hand_raised } => self.hand_raised.set(hand_raised),
            ServerEvent::Error { message } => add_notice(self.entries, message),
            // Only the world page's progress socket sends this.
            ServerEvent::Progress(_) => {}
            ServerEvent::Away => {
                // The world page explains why the player was disconnected.
                if let Some(window) = web_sys::window()
                    && let Err(error) = window.location().set_href(&format!("/world/{world_id}"))
                {
                    add_notice(
                        self.entries,
                        format!(
                            "You were disconnected for being AFK, but the world page could not open: {error:?}"
                        ),
                    );
                }
            }
            ServerEvent::Stopping => add_notice(
                self.entries,
                "The server is stopping. Reload this page once it is running again.".into(),
            ),
        }
    }
}

#[cfg(feature = "hydrate")]
fn connect_player_chat(
    world_id: i64,
    character_id: i64,
    after_message_id: Option<i64>,
    signals: ChatSignals,
) -> Rc<RefCell<Option<WebSocket>>> {
    let ChatSignals {
        entries,
        can_act,
        activity,
        hand_raised,
        disconnected,
    } = signals;
    let socket = Rc::new(RefCell::new(None));
    let socket_for_connection = socket.clone();
    let path = match after_message_id {
        Some(after_message_id) => {
            format!(
                "/world/{world_id}/characters/{character_id}/ws?after_message_id={after_message_id}"
            )
        }
        None => format!("/world/{world_id}/characters/{character_id}/ws"),
    };
    let url = match websocket_url(&path) {
        Ok(url) => url,
        Err(message) => {
            add_notice(entries, format!("Could not open chat: {message}."));
            disconnected.set(true);
            return socket;
        }
    };
    let websocket = match WebSocket::new(&url) {
        Ok(socket) => socket,
        Err(error) => {
            add_notice(
                entries,
                format!("Could not open chat connection: {error:?}"),
            );
            disconnected.set(true);
            return socket;
        }
    };

    let on_message = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        let Some(message) = event.dyn_ref::<MessageEvent>() else {
            return;
        };
        let Some(text) = message.data().as_string() else {
            add_notice(entries, "Chat server sent a non-text message.".into());
            return;
        };
        match serde_json::from_str::<ServerEvent>(&text) {
            Ok(event) => signals.apply(world_id, event),
            Err(error) => add_notice(
                entries,
                format!("Chat server sent an invalid message: {error}"),
            ),
        }
    });
    websocket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    // The browser owns this callback until the document unloads with its
    // WebSocket. wasm-bindgen otherwise drops it as this function returns.
    on_message.forget();

    let on_close_can_act = can_act;
    let on_close_activity = activity;
    let on_close_disconnected = disconnected;
    let on_close = Closure::<dyn FnMut(Event)>::new(move |_| {
        on_close_can_act.set(false);
        on_close_activity.set(None);
        hand_raised.set(false);
        on_close_disconnected.set(true);
    });
    websocket.set_onclose(Some(on_close.as_ref().unchecked_ref()));
    on_close.forget();

    *socket_for_connection.borrow_mut() = Some(websocket);
    socket
}

/// Send a control message that carries no text. The server decides what it does.
#[cfg(feature = "hydrate")]
fn send_control(
    socket: &Rc<RefCell<Option<WebSocket>>>,
    entries: RwSignal<Vec<ChatEntry>>,
    event: &ClientEvent,
) {
    if let Some(Err(error)) = send_client_event(socket, event) {
        add_notice(entries, format!("Could not send the control: {error}"));
    }
}

/// Send an event to the server. None when there is no open connection to send
/// it on.
#[cfg(feature = "hydrate")]
fn send_client_event(
    socket: &Rc<RefCell<Option<WebSocket>>>,
    event: &ClientEvent,
) -> Option<Result<(), String>> {
    let socket = socket.borrow();
    let socket = socket.as_ref()?;
    if socket.ready_state() != WebSocket::OPEN {
        return None;
    }
    Some(
        serde_json::to_string(event)
            .map_err(|error| error.to_string())
            .and_then(|event| {
                socket
                    .send_with_str(&event)
                    .map_err(|error| format!("{error:?}"))
            }),
    )
}

/// A submitted player message is shown immediately, then the server sends the
/// same durable event back with its database identity. Replace that one local
/// placeholder so the visible message becomes inspectable without a duplicate.
#[cfg(feature = "hydrate")]
fn upsert_chat_entry(entries: RwSignal<Vec<ChatEntry>>, entry: ChatEntry) {
    entries.update(|entries| {
        if let Some(id) = entry.id
            && let Some(existing) = entries.iter_mut().rfind(|existing| {
                existing.id.is_none() && existing.role == entry.role && existing.text == entry.text
            })
        {
            existing.id = Some(id);
            existing.chat_turn_id = entry.chat_turn_id;
        } else {
            entries.push(entry);
        }
    });
}

/// One live inspection socket and the closures keeping its handlers alive.
/// `close` is called manually before every reconnect (replacing the
/// connection), tearing the previous socket down before opening the next -
/// coding_standards.md forbids `unsafe`, which is what holding a
/// `wasm_bindgen::closure::Closure` in Leptos's `Send + Sync`-bound
/// `on_cleanup` would require, so final teardown on navigation/unload is the
/// browser's own (it always closes open sockets itself), matching this
/// island's existing player-chat socket, which the codebase already leaves
/// to the same browser behavior rather than an explicit unmount hook.
#[cfg(feature = "hydrate")]
struct DevSocket {
    socket: WebSocket,
    _on_message: Closure<dyn FnMut(Event)>,
    _on_error: Closure<dyn FnMut(Event)>,
    _on_close: Closure<dyn FnMut(Event)>,
}

#[cfg(feature = "hydrate")]
impl DevSocket {
    fn close(&self) {
        // Clear handlers before closing so a close fired by this teardown
        // itself cannot report a stale "connection closed" error for the
        // socket a fresh reconnect is about to replace.
        self.socket.set_onmessage(None);
        self.socket.set_onerror(None);
        self.socket.set_onclose(None);
        let _ = self.socket.close();
    }
}

/// Connects to `/world/:id/inspect/events` so an already-open page reflects
/// a live Developer Mode toggle and streamed inference progress without a
/// reload. Unlike the player chat socket's own connection, a failure here is
/// shown explicitly (`dev_error`) with a `Reconnect` control - Developer Mode
/// data must never look current when the live channel silently died (see
/// design.md's Live inspection protocol: "fail-loudly").
///
/// `reconnect_nonce` re-runs this whenever bumped (initial mount counts as
/// one run); each run closes the previous connection (if any) before opening
/// a new one, so reconnecting always repeats the same subscribe/snapshot
/// handshake as the initial connect.
#[cfg(feature = "hydrate")]
fn connect_dev_events(
    world_id: i64,
    developer_mode: RwSignal<bool>,
    dev_events: RwSignal<Option<DevEvent>>,
    dev_error: RwSignal<Option<String>>,
    reconnect_nonce: RwSignal<u32>,
) {
    let current = Rc::new(RefCell::new(None::<DevSocket>));

    Effect::new(move |_| {
        reconnect_nonce.track();
        if let Some(socket) = current.borrow_mut().take() {
            socket.close();
        }
        dev_error.set(None);
        let url = match websocket_url(&format!("/world/{world_id}/inspect/events")) {
            Ok(url) => url,
            Err(message) => {
                dev_error.set(Some(format!("Could not open live updates: {message}.")));
                return;
            }
        };
        let websocket = match WebSocket::new(&url) {
            Ok(websocket) => websocket,
            Err(error) => {
                dev_error.set(Some(format!("Could not open live updates: {error:?}")));
                return;
            }
        };

        let on_message = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
            let Some(message) = event.dyn_ref::<MessageEvent>() else {
                return;
            };
            let Some(text) = message.data().as_string() else {
                dev_error.set(Some("Live updates sent a non-text message.".into()));
                return;
            };
            match serde_json::from_str::<DevEvent>(&text) {
                Ok(event) => {
                    if let DevEvent::DeveloperModeChanged { enabled } = &event {
                        developer_mode.set(*enabled);
                    }
                    dev_events.set(Some(event));
                }
                Err(error) => {
                    dev_error.set(Some(format!(
                        "Live updates sent an invalid message: {error}"
                    )));
                }
            }
        });
        websocket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));

        let on_error = Closure::<dyn FnMut(Event)>::new(move |_| {
            dev_error.set(Some("Live updates connection failed.".into()));
        });
        websocket.set_onerror(Some(on_error.as_ref().unchecked_ref()));

        let on_close = Closure::<dyn FnMut(Event)>::new(move |_| {
            dev_error.set(Some("Live updates connection closed.".into()));
        });
        websocket.set_onclose(Some(on_close.as_ref().unchecked_ref()));

        *current.borrow_mut() = Some(DevSocket {
            socket: websocket,
            _on_message: on_message,
            _on_error: on_error,
            _on_close: on_close,
        });
    });
}

#[cfg(feature = "hydrate")]
fn add_notice(entries: RwSignal<Vec<ChatEntry>>, text: String) {
    entries.update(|entries| {
        entries.push(ChatEntry {
            role: ChatRole::Notice,
            text,
            speaker: None,
            mine: false,
            whispered: false,
            id: None,
            chat_turn_id: None,
        })
    });
}
