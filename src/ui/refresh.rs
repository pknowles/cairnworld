//! Reading what is new when game data changes.

use leptos::prelude::*;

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
        // Once the change is laid out.
        request_animation_frame(move || {
            pane.set_scroll_top(top + pane.scroll_height() - height);
        });
    }
}

/// Runs `change`, which adds content above what is on screen, and keeps what is on screen where it was.
pub(super) fn adding_above(root: NodeRef<leptos::html::Div>, change: impl FnOnce()) {
    let pane = pane_of(root);
    let before = pane
        .as_ref()
        .map(|pane| (pane.scroll_top(), pane.scroll_height()));
    change();
    if let (Some(pane), Some((top, height))) = (pane, before) {
        // Once the change is laid out.
        request_animation_frame(move || {
            pane.set_scroll_top(top + pane.scroll_height() - height);
        });
    }
}

/// Runs `change`, which adds content below what is on screen. A pane at its bottom stays at the bottom, so the
/// newest content is seen; one scrolled up stays where it was.
pub(super) fn following_bottom(root: NodeRef<leptos::html::Div>, change: impl FnOnce()) {
    let pane = pane_of(root);
    let at_bottom = pane.as_ref().is_some_and(is_at_bottom);
    change();
    if let (Some(pane), true) = (pane, at_bottom) {
        request_animation_frame(move || pane.set_scroll_top(pane.scroll_height()));
    }
}

/// Scrolls the pane the view is in to its bottom, where the newest content is.
pub(super) fn scroll_to_bottom(root: NodeRef<leptos::html::Div>) {
    // Once the view is on the page.
    request_animation_frame(move || {
        if let Some(pane) = pane_of(root) {
            pane.set_scroll_top(pane.scroll_height());
        }
    });
}

fn pane_of(root: NodeRef<leptos::html::Div>) -> Option<web_sys::Element> {
    root.try_get_untracked()
        .flatten()
        .and_then(|root| root.closest("aside").ok().flatten())
}

fn is_at_bottom(pane: &web_sys::Element) -> bool {
    pane.scroll_height() - pane.scroll_top() - pane.client_height() <= 24
}
