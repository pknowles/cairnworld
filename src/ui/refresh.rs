//! Reading what is new when game data changes.

use leptos::prelude::*;
use wasm_bindgen::JsCast;

use crate::chat_graph_state::GraphAnchor;

/// Calls `fetch` when `changed` counts up: once for a burst of changes. While one call's response is on its
/// way, further changes wait and make one more call after it. `fetch` is given the flag to clear once its
/// response has been applied; a failure, reported in `error`, clears it too.
pub(super) fn refresh_when_changed(
    changed: RwSignal<u64>,
    error: RwSignal<Option<String>>,
    fetch: impl Fn(RwSignal<bool>) + 'static,
) {
    let busy = RwSignal::new(false);
    let seen = RwSignal::new(changed.get_untracked());
    Effect::new(move |_| {
        if error.get().is_some() {
            busy.set(false);
        }
    });
    Effect::new(move |_| {
        let latest = changed.get();
        if busy.get() || latest == seen.get_untracked() {
            return;
        }
        seen.set(latest);
        busy.set(true);
        fetch(busy);
    });
}

/// Runs `change`, then keeps what is on screen where it was: the pane the view is in scrolls by the height
/// the change added. A pane at its top stays there, so the newest content is seen.
pub(super) fn keeping_place(root: NodeRef<leptos::html::Div>, change: impl FnOnce()) {
    let pane = pane_of(root);
    let before = pane
        .as_ref()
        .map(|pane| (pane.scroll_top(), pane.scroll_height()));
    change();
    if let (Some(pane), Some((top, height))) = (pane, before)
        && top > 0
    {
        // Once the change is laid out. By how much the content grew, from wherever the pane is by then: the reader
        // may have scrolled meanwhile.
        request_animation_frame(move || {
            pane.set_scroll_top(pane.scroll_top() + pane.scroll_height() - height);
        });
    }
}

/// Runs `change`, which adds or drops rows above or below what is on screen, and keeps the first chat label that
/// is on screen where it was, however much was added or dropped above it. A label is an element with `data-chat`.
pub(super) fn anchored(root: NodeRef<leptos::html::Div>, change: impl FnOnce()) {
    let pane = pane_of(root);
    let anchor = pane.as_ref().and_then(|pane| {
        let chat_id = reading_position(pane)?.chat_id;
        Some((chat_id, place_in_content(pane, chat_id)?))
    });
    change();
    if let (Some(pane), Some((chat_id, before))) = (pane, anchor) {
        // Once the change is laid out. The pane moves by as far as the chat moved within what it scrolls, from
        // wherever the pane is by then: the reader may have scrolled meanwhile, and that stands.
        request_animation_frame(move || {
            if let Some(after) = place_in_content(&pane, chat_id) {
                let moved = (after - before).round() as i32;
                if moved != 0 {
                    pane.set_scroll_top(pane.scroll_top() + moved);
                }
            }
        });
    }
}

/// How far down what `pane` scrolls the chat's label is, however the pane is scrolled; none if it is not drawn.
fn place_in_content(pane: &web_sys::Element, chat_id: i64) -> Option<f64> {
    let label = pane
        .query_selector(&format!("[data-chat=\"{chat_id}\"]"))
        .ok()??;
    let below = label.get_bounding_client_rect().top() - pane.get_bounding_client_rect().top();
    Some(below + f64::from(pane.scroll_top()))
}

/// The first chat label on screen in `pane`, and where it is: what the reader is reading.
pub(super) fn reading_position(pane: &web_sys::Element) -> Option<GraphAnchor> {
    let top = pane.get_bounding_client_rect().top();
    let labels = pane.query_selector_all("[data-chat]").ok()?;
    (0..labels.length())
        .filter_map(|index| labels.item(index))
        .filter_map(|label| label.dyn_into::<web_sys::Element>().ok())
        .find_map(|label| {
            let offset = label.get_bounding_client_rect().top() - top;
            let chat_id = label.get_attribute("data-chat")?.parse().ok()?;
            (offset + 24.0 > 0.0).then_some(GraphAnchor {
                chat_id,
                offset: offset as i32,
            })
        })
}

/// Scrolls `pane` so the chat of `anchor` is at its offset again, if the chat is drawn.
pub(super) fn put_back(pane: &web_sys::Element, anchor: GraphAnchor) {
    let top = pane.get_bounding_client_rect().top();
    if let Ok(Some(label)) = pane.query_selector(&format!("[data-chat=\"{}\"]", anchor.chat_id)) {
        let now = label.get_bounding_client_rect().top() - top;
        pane.set_scroll_top(pane.scroll_top() + (now - f64::from(anchor.offset)) as i32);
    }
}

/// The pane the view is in, put back to `anchor` once the view is on the page.
pub(super) fn restore_reading(root: NodeRef<leptos::html::Div>, anchor: GraphAnchor) {
    request_animation_frame(move || {
        if let Some(pane) = pane_of(root) {
            put_back(&pane, anchor);
        }
    });
}

/// Whether the pane the view is in is at its bottom, where the newest content is.
pub(super) fn is_at_pane_bottom(root: NodeRef<leptos::html::Div>) -> bool {
    pane_of(root).as_ref().is_some_and(is_at_bottom)
}

/// Runs `change` as a pane at its bottom follows the newest content, and as any other keeps what is on screen
/// where it was.
pub(super) fn keeping_view(root: NodeRef<leptos::html::Div>, change: impl FnOnce()) {
    if pane_of(root).as_ref().is_some_and(is_at_bottom) {
        following_bottom(root, change);
    } else {
        anchored(root, change);
    }
}

/// Runs `change`, which adds content below what is on screen. A pane at its bottom stays at the bottom, so the
/// newest content is seen; one scrolled up stays where it was.
pub(super) fn following_bottom(root: NodeRef<leptos::html::Div>, change: impl FnOnce()) {
    let pane = pane_of(root);
    let at_bottom = pane
        .as_ref()
        .filter(|pane| is_at_bottom(pane))
        .map(|pane| pane.scroll_top());
    change();
    if let (Some(pane), Some(top)) = (pane, at_bottom) {
        request_animation_frame(move || {
            // A reader who has scrolled up meanwhile is no longer following.
            if pane.scroll_top() >= top {
                pane.set_scroll_top(pane.scroll_height());
            }
        });
    }
}

/// Scrolls the pane the view is in to its bottom, where the newest content is, and then calls `done`.
pub(super) fn scroll_to_bottom(root: NodeRef<leptos::html::Div>, done: impl FnOnce() + 'static) {
    // Once the view is on the page.
    request_animation_frame(move || {
        if let Some(pane) = pane_of(root) {
            pane.set_scroll_top(pane.scroll_height());
        }
        done();
    });
}

/// What scrolls the view: the nearest element around it marked `data-scrollport`, which may be the view itself.
pub(super) fn pane_of(root: NodeRef<leptos::html::Div>) -> Option<web_sys::Element> {
    root.try_get_untracked()
        .flatten()
        .and_then(|root| root.closest("[data-scrollport]").ok().flatten())
}

/// Whether the pane shows the top and the bottom of what it holds; a hidden pane shows neither.
pub(super) fn ends_shown(pane: &web_sys::Element) -> (bool, bool) {
    let shown = pane.client_height() > 0;
    (shown && pane.scroll_top() <= 1, shown && is_at_bottom(pane))
}

fn is_at_bottom(pane: &web_sys::Element) -> bool {
    shows_bottom(pane, pane.client_height())
}

/// Whether a view `height` pixels high, scrolled as `pane` is, shows the pane's bottom.
fn shows_bottom(pane: &web_sys::Element, height: i32) -> bool {
    pane.scroll_height() - pane.scroll_top() - height <= 24
}

/// A view that gets shorter keeps its top where it is, which takes a reader at the bottom away from it: puts the
/// pane the view is in back at its bottom if it showed it while it was `previous` pixels high.
pub(super) fn keep_at_bottom(root: NodeRef<leptos::html::Div>, previous: i32) {
    if let Some(pane) = pane_of(root)
        && shows_bottom(&pane, previous)
    {
        pane.set_scroll_top(pane.scroll_height());
    }
}
