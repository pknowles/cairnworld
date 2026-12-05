# CairnWorld

![banner image](media/banner.png)

A multiplayer text adventure RPG with AI storytelling.

Ever asked ChatGPT to be a GM? Wished it could handle longer games and be
multiplayer with your friends? This project aims to solve that. It is a rust
webserver that hosts a multiplayer RPG - just a chat box - run by local LLMs. It
requires a GPU with ~5GB VRAM free. No API keys or external services needed.

How does it work?

- You chat to a *player agent*, which makes tool calls to the GM on your behalf.
- Every NPC is an agent that decides what to do as time progresses and how to
  react to observed events.
- There are multiple GMs - one for each interacting group of characters. This
  reduces its responsibility and required context size.
- A storyteller agent creates and updates the world dynamically, providing
  material to the GMs, which in turn resolve local character interaction and
  report back to the storyteller.
- Combat actions and dice rolls happen in the game code but the GM and
  storyteller have creative freedom to leave notes on game objects, invent
  interactions and consequences.

The intent is to use LLMs to create an interactive environment and story with
the open creativeness available to a human GM in a TTRPG, while working around
their flaws with a balance of rigid structure. This is primarily done by
limiting each agent's responsibility, providing long term memories via notes,
and moving some of the game mechanics into code for consistency and fairness.

## Build prerequisites

The server runs its language model in-process on one GPU of the machine it runs
on. The inference backend is a fixed dependency (`mistralrs` with its `cuda`
feature), so building needs a CUDA toolkit. The project is not tied to one
platform: notes below that name a platform (Windows ARM64 is one development
machine) apply only to it, and elsewhere the same dependencies are installed in
the ordinary way for that platform.

Development tools are installed by the developer in their normal user
locations. Keep Cargo's ordinary `target` layout; do not install toolchains,
download archives, or environment bootstrap scripts under it.

- Rust through rustup, including rustfmt and Clippy. Browser builds also require
  the `wasm32-unknown-unknown` target and `cargo-leptos` in the normal Cargo tools
  directory.
- A C++ toolchain with Clang and CMake. The current HTTPS dependencies compile
  native cryptographic code. On Windows that is the Visual Studio C++ build
  tools for the machine's architecture and the Windows SDK.
- The NVIDIA driver and a CUDA toolkit that supports your GPU and platform;
  Windows ARM64 needs CUDA 13.4 or newer. The vendored inference dependency
  combines upstream CUDA 13.4 support with Windows paged-attention compatibility.
- Node.js/npm for the checked-in Tailwind/DaisyUI stylesheet build. Browser tests
  additionally use an installed Chrome. Python is not a project prerequisite.

Install `cargo-leptos` and `wasm-bindgen-cli` through normal `cargo install`.
The `wasm-bindgen-cli` version must match `wasm-bindgen` in `Cargo.lock` so
`cargo-leptos` can use it from `PATH`.
JavaScript packages use the ordinary project-local `npm ci` installation.

On Windows, build in a Visual Studio Developer PowerShell for the machine's
architecture, with `clang-cl` and `nvcc` on `PATH` (`nvcc` needs `cl.exe` there). The
CUDA compiler flags, which are MSVC's, are set in `.cargo/config.toml`.

```powershell
$env:CUDAFORGE_HOME = "$env:USERPROFILE\.cudaforge" # PowerShell has no HOME; reuses the CUTLASS cache
$env:HF_HOME = "$PWD/models/huggingface"
cargo build --locked --bin cairnworld -j 4
```

The first build compiles CUDA kernels and can take tens of minutes. Cargo reuses those
artifacts in the same worktree. See [New worktree](#new-worktree) for sharing compiled
kernels across worktrees.

`HF_HOME` above reuses the downloaded model metadata. CUDA headers, compiler,
import libraries, and runtime DLLs must come from the same toolkit.
On Windows ARM64, `build.rs` uses `CUDA_PATH` to put ARM64 libraries first for
the final application link; the binding crate's automatic search still includes
x64 directories.
GPU memory admission depends on the GPU. On Windows unified-memory GPUs it uses
the CUDA driver's combined dedicated/shared budget: `nvidia-smi` reports only the
dedicated carveout, and free CPU RAM is also not the CUDA allocation budget.
The backend requires paged attention and reserves the configured context-token
pool at startup. Model weights, recurrent state, and temporary computation
buffers also contribute to GPU memory usage. The device test
`configured_context_capacity_rejects_overflow_and_remains_usable` exercises the
checked-in context/concurrency limits, logs memory across repeated full-context
requests, and verifies fixed-cache rejection followed by a valid request.

References: [NVIDIA CUDA release notes](https://docs.nvidia.com/cuda/cuda-toolkit-release-notes/index.html),
[ring build requirements](https://github.com/briansmith/ring/blob/main/BUILDING.md),
and [mistral.rs paged attention](https://docs.mistralrs.dev/guides/perf/paged-attention/).

## New worktree

Run this from the main checkout. Replace the example branch and directory names
and choose the commit you want to start from. The submodules use the local clones.

```sh
main_checkout="$(pwd -P)"
git worktree add -b my-feature ../cairnworld-my-feature HEAD &&
    cd ../cairnworld-my-feature &&
    GIT_TERMINAL_PROMPT=0 git -c protocol.file.allow=always \
        -c "submodule.cairn.url=$main_checkout/cairn" \
        -c "submodule.third_party/mistral.rs.url=$main_checkout/third_party/mistral.rs" \
        submodule update --init
```

Set `MISTRALRS_CUDA_BUILD_ROOT` to the same absolute path in each worktree's build
shell. The first build with this setting populates the shared directory. The
mistral.rs core, quantization, and paged-attention crates reuse compatible kernel
objects there. Cargo still builds and links the application in each worktree's
own `target` directory.

On Linux, use `main_checkout` from the Bash setup above. Clear the Windows host
compiler flags from `.cargo/config.toml` for the build:

```sh
export MISTRALRS_CUDA_BUILD_ROOT="$main_checkout/target/cuda-kernels"
NVCC_PREPEND_FLAGS= cargo build --locked --bin cairnworld
```

On Windows, set the same path in the Visual Studio Developer PowerShell where
you run Cargo. Set `CUDAFORGE_HOME` as shown in the Windows build instructions
above.

```powershell
$env:MISTRALRS_CUDA_BUILD_ROOT = "C:\src\cairnworld\target\cuda-kernels"
cargo build --locked --bin cairnworld
```

Use separate cache directories for different CUDA toolkits or host compilers.
Finish one build before starting another that writes to the same cache. To
check reuse, add `-vv` to the build command. A CUDA build script reusing all its
objects reports `Compiling 0 of N kernels` when it runs.

## Browser development

The browser is an Axum server with a shared Leptos WASM island, not a separate
JavaScript application. Build its package and dark-theme stylesheet before
starting the server:

```sh
npm ci
npm run build:frontend
cargo run -- serve --database /path/to/cairnworld.sqlite --model dev-qwen35
```

Provide the `[web]` Google OAuth values declared in `default.toml` through
`local.toml` or environment variables. `CAIRNWORLD__` variables override TOML;
`__` separates nested fields, for example `CAIRNWORLD__WEB__GOOGLE_CLIENT_ID`.
For local development, export the values saved in the Git-excluded
`secrets/dev.env` before the `cargo run` command (Git Bash):

Exclude `/secrets/` in `.git/info/exclude` before creating that local file.

```sh
set -a
. secrets/dev.env
set +a
```

The server serves the generated package at `/pkg` and the
checked-in landing artwork at `/media`.

To watch a world being generated at the small-card setting (4096-token context),
start the server on a fresh database with the limits the device tests use. Create
the world from the seed form on the home page, turn on Developer Mode on its page
and open Inspect: the Questioner and Storyteller agents, their chats and the
objects as they are created are all there.

```sh
npm run build:frontend
set -a; . secrets/dev.env; set +a
export HF_HOME="$PWD/models/huggingface"
export CAIRNWORLD__LIMITS__MAX_CONTEXT_TOKENS=4096 \
       CAIRNWORLD__LIMITS__COMPACT_BEFORE_NEXT_INPUT_TOKENS=2048 \
       CAIRNWORLD__LIMITS__KEEP_RAW_MESSAGES=8
cargo run -- serve --database target/dev/world-gen.sqlite --model dev-qwen35
```

`npm run test:hydration` builds the frontend and runs Rust's browser-test fixture
server with Playwright driving installed Chrome (`CHROME` can select its
executable). It needs permission to listen on loopback. Test databases and browser
profiles stay under `target/tmp` (the tests set it for the browser themselves).

The checks use the production page renderer, generated hydration loader, and
authorized inspection routes. They cover loading-page reload, chat interaction
and reconnect, the Interrupt and Never mind buttons, URL-backed Developer Mode navigation, raw-history/object paging,
object search and typed relationship links, Close/reopen, and narrow-screen
Chat/Inspect tabs while chat stays usable. Scripted WebSocket events and stored
inference fixtures avoid requiring OAuth or a model. Unexpected browser errors
fail the command, and negative checks verify that behavior.

The real-model tests share one model load in a single ignored test, `device_suite`,
which prints each scenario's time; it needs a CUDA driver and the `dev-qwen35` model
from `default.toml`. The whole test suite, including this and the browser test
below, must stay under the five-minute budget in `AGENTS.md`:

```sh
cargo test device_suite -- --ignored --nocapture
```

The device-only acceptance test additionally drives a configured CUDA model
through normal game play, then opens that exact recorded tool inference in the
browser and compares its request, rendered prompt, token evidence, and tool
call. It requires Chrome, a working CUDA driver, and the `dev-qwen35` model
from `default.toml`:

```sh
cargo test real_model_browser_opens_exact_inference_evidence -- --ignored --nocapture
```

The Leptos configuration disables component erasure so `cargo leptos` frontend
builds match ordinary `cargo run` and `cargo test` server rendering. Both sides
must use the same rendering mode or hydration expects different HTML markers.

## Editing prompts

Everything the models are told lives in `prompts.toml` (roles, per-event
requests, tool descriptions and tool-argument descriptions), grouped by agent:
the GM, the player agent, NPCs, the Questioner and Storyteller that create a
world (including the Questioner's `meta_questions` list), compaction, and the
speech tools players and NPCs share. The server rereads the file whenever it changes, so an edit applies
to the next model request with no rebuild or restart. A mistake (unknown key,
missing argument text, wrong `{placeholder}`) fails the request that needs it
and names the problem. `CAIRNWORLD_PROMPTS` selects another file. Text the game
builds from live data, such as tool results, is still in code.

## Quality checks

Run the reproducible Rust quality gate before committing:

```sh
scripts/check-quality.sh
```

`scripts/run-tests.sh` runs the whole test suite. An optional quick hook runs only the
formatting check and `cargo xtask quality` before each commit (about ten seconds once built; the
first run compiles the xtask tools); enable it once per clone with:

```sh
git config core.hooksPath .githooks
```

It checks formatting and treats warnings as errors for both the server and the
hydrated WASM library, checks SQL against migrations using the matching
SQLx Cargo tool, and runs `cargo xtask quality` (below):

```sh
cargo install sqlx-cli --version 0.8.6 --locked --no-default-features --features sqlite --target-dir target
```

Ordinary builds use committed `.sqlx` metadata and need no schema database.
The quality script uses only `target/sqlx-schema.sqlite`. After changing a
checked query or migration, regenerate metadata against that isolated schema:

```sh
export DATABASE_URL=sqlite://target/sqlx-schema.sqlite
cargo sqlx database setup --source migrations
cargo sqlx prepare -- --all-targets
```

`cargo xtask quality` runs the structural checks over `src` and `scripts`
(tests included) and takes a few seconds. It is the `xtask` crate, a separate
Cargo package that does not build the application. Its tools are ordinary
dependencies in `xtask/Cargo.toml`, so nothing needs installing. It fails on:

- a forbidden module dependency: shared wire data (`ui`, `inspection`) must not
  use the server runtime; model, content and wire data must not use `web`/MCP;
  `store` must not use `web`, MCP or `game`; `game` must not use `web`/MCP
  (archaven; the rules are in `xtask/src/main.rs`);
- more than 5% duplicated lines, counting fragments of at least 5 lines and 50
  tokens (jscpd-rs);
- any function with cyclomatic or cognitive complexity above 15
  (big-code-analysis).

Full reports, with every location, are written to `target/quality`. The limits
are not to be raised and there is no way to suppress a finding.

Cargo's package lint settings also deny warnings and forbid unsafe code in
every application target, including the build script and tests. Do not suppress
lints with `allow` or `expect` attributes. Third-party dependencies retain their
own lint policies; the application's unsafe-code prohibition does not imply
that CUDA or other dependencies contain no unsafe code.
