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
