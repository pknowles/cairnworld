//! Loading the next page of a list when an empty marker at its end scrolls into view.

use leptos::prelude::*;
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{IntersectionObserver, IntersectionObserverEntry};

type Callback = Closure<dyn FnMut(js_sys::Array, IntersectionObserver)>;

/// Load the next page whenever `sentinel` is on screen. The observer is made again after each page or
/// refresh, so a sentinel that is still on screen asks for the page after it; `more` must therefore read
/// the whole state, not a deduplicated value such as a memo, which stays quiet when a refresh leaves the
/// next page unchanged. `what` names what is being loaded, for the error if the browser cannot watch.
pub(super) fn watch_sentinel(
    sentinel: NodeRef<leptos::html::Div>,
    more: impl Fn() -> bool + 'static,
    loading: Signal<bool>,
    load: impl Fn() + Clone + 'static,
    error: RwSignal<Option<String>>,
    what: &'static str,
) {
    // The observer and its callback live and die together: disconnecting stops the browser calling the
    // callback, and only then is the callback dropped. A view that is gone must disconnect, since an
    // intersection afterwards would read signals that no longer exist.
    let observer = StoredValue::new_local(None::<(IntersectionObserver, Callback)>);
    let disconnect = move || {
        observer.try_update_value(|observer| {
            if let Some((observer, _callback)) = observer.take() {
                observer.disconnect();
            }
        });
    };
    on_cleanup(disconnect);
    Effect::new(move |_| {
        let (Some(element), true) = (sentinel.get(), more()) else {
            return;
        };
        disconnect();
        let load = load.clone();
        let callback = Callback::new(move |hits: js_sys::Array, _: IntersectionObserver| {
            if hits
                .iter()
                .filter_map(|hit| hit.dyn_into::<IntersectionObserverEntry>().ok())
                .any(|hit| hit.is_intersecting())
                && !loading.get_untracked()
            {
                load();
            }
        });
        match IntersectionObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(created) => {
                created.observe(&element);
                observer.set_value(Some((created, callback)));
            }
            Err(failure) => error.set(Some(format!("Could not watch for {what}: {failure:?}"))),
        }
    });
}
