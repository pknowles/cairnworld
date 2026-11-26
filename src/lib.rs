// Leptos's typed view tree nests one generic layer per element/conditional;
// PlayerChat's inspect pane is now deep enough to exceed rustc's default.
#![recursion_limit = "256"]

pub mod chat_graph_geometry;
pub mod chat_graph_layout;
pub mod chat_graph_state;
pub mod inspection;
pub mod ui;
pub mod world_page;

/// Entry point required by Leptos's generated islands loader.
#[cfg(feature = "hydrate")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn hydrate() {
    // A panic in the browser otherwise shows only "unreachable". Say what it was and where, in the
    // console, where the browser checks fail on it and print it.
    std::panic::set_hook(Box::new(|info| leptos::logging::error!("{info}")));
    leptos::mount::hydrate_islands();
}
