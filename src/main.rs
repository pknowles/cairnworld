// Leptos's typed view tree nests one generic layer per element/conditional;
// PlayerChat's inspect pane is now deep enough to exceed rustc's default.
#![recursion_limit = "256"]

mod agent;
mod compaction;
mod context;
mod game;
mod inference;
mod inspection;
mod llm;
mod mistralrs_backend;
mod prompts;
mod scenario;
mod settings;
mod store;
mod tools;
mod web;
mod world;

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use rustyline::{DefaultEditor, error::ReadlineError};

use inference::{InferenceScheduler, ScheduledBackend};
use llm::{Backend, Message, Role, Sampling};
use mistralrs_backend::MistralRsBackend;
use settings::Settings;
use store::{RecordedOutcome, Store};

#[derive(Parser)]
#[command(name = "cairnworld")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Initialize a world from a checked-in scenario JSON file.
    ImportScenario {
        /// SQLite database receiving the new world.
        #[arg(long, default_value = "cairnworld.sqlite")]
        database: String,
        /// Scenario JSON to install.
        scenario: PathBuf,
        /// Verified-email-shaped development identity that will own the world.
        #[arg(long)]
        owner_email: String,
        /// Initial player-visible profile name. It is not an identity key.
        #[arg(long)]
        owner_name: String,
    },
    /// Write a world's reusable scenario data as JSON, excluding player state.
    ExportScenario {
        /// SQLite database containing the world.
        #[arg(long, default_value = "cairnworld.sqlite")]
        database: String,
        /// World to export.
        world_id: i64,
        /// JSON file to create or replace.
        output: PathBuf,
    },
    /// Interactive stdio conversation with the model.
    Chat {
        /// Configured model name, e.g. llama, hermes, qwen. A GGUF path also
        /// works. Falls back to the `model` key in local.toml/default.toml.
        #[arg(long)]
        model: Option<String>,
        /// Sampling temperature; overrides the model's configured value.
        #[arg(long)]
        temperature: Option<f32>,
        /// Enable the model's reasoning mode; overrides its configured value.
        #[arg(long)]
        enable_thinking: Option<bool>,
        /// Optional system prompt.
        #[arg(long)]
        system: Option<String>,
        /// SQLite database used to record every completion.
        #[arg(long, default_value = "cairnworld.sqlite")]
        database: String,
        /// Chat template overriding both the GGUF's and the configured one.
        #[arg(long)]
        chat_template: Option<PathBuf>,
        /// Permit a model that does not fit entirely in GPU memory.
        #[arg(long)]
        allow_cpu: bool,
    },
    /// Re-run one recorded inference after validating its reconstructed input.
    Replay {
        /// Database containing the inference record.
        #[arg(long, default_value = "cairnworld.sqlite")]
        database: String,
        /// Path to a local GGUF model file. Falls back to `model` in settings.
        #[arg(long)]
        model: Option<String>,
        /// Chat template overriding the one in the GGUF.
        #[arg(long)]
        chat_template: Option<PathBuf>,
        /// Permit a model that does not fit entirely in GPU memory.
        #[arg(long)]
        allow_cpu: bool,
        /// Inference record ID to reconstruct and re-run.
        inference_id: i64,
    },
    /// Generate a world from a seed with the real model and the real world
    /// worker, without the browser. Everything is recorded in the database, so
    /// `serve` can open it in Developer Mode afterwards.
    GenerateWorld {
        /// SQLite database receiving the new world.
        #[arg(long, default_value = "cairnworld.sqlite")]
        database: String,
        /// Configured model name or GGUF path. Falls back to `model` in settings.
        #[arg(long)]
        model: Option<String>,
        /// Sampling temperature; overrides the model's configured value.
        #[arg(long)]
        temperature: Option<f32>,
        /// Permit a model that does not fit entirely in GPU memory.
        #[arg(long)]
        allow_cpu: bool,
        /// Development identity that will own the world.
        #[arg(long, default_value = "maker@example.test")]
        owner_email: String,
        /// Stop after this many minutes, leaving the world to continue the next
        /// time this is run with the same database. 0 means no limit.
        #[arg(long, default_value_t = 5)]
        minutes: u64,
        /// The world seed prompt. Ignored when the database already holds a
        /// world that is still being made, which is continued instead.
        seed: String,
    },
    /// Serve the OAuth-only browser interface.
    Serve {
        /// SQLite database holding game and session data.
        #[arg(long, default_value = "cairnworld.sqlite")]
        database: String,
        /// Configured model name or GGUF path. Falls back to `model` in settings.
        #[arg(long)]
        model: Option<String>,
        /// Chat template overriding the GGUF's and the configured one.
        #[arg(long)]
        chat_template: Option<PathBuf>,
        /// Permit a model that does not fit entirely in GPU memory.
        #[arg(long)]
        allow_cpu: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = std::env::var("RUST_LOG")
        .map(|filter| format!("{filter},cairnworld=info"))
        .unwrap_or_else(|_| "warn,cairnworld=info".to_string());
    tracing_subscriber::fmt().with_env_filter(filter).init();

    match Cli::parse().command {
        Command::ImportScenario {
            database,
            scenario,
            owner_email,
            owner_name,
        } => run_import_scenario(Path::new(&database), &scenario, &owner_email, &owner_name).await,
        Command::ExportScenario {
            database,
            world_id,
            output,
        } => run_export_scenario(Path::new(&database), world_id, &output).await,
        Command::Chat {
            model,
            temperature,
            enable_thinking,
            system,
            database,
            chat_template,
            allow_cpu,
        } => {
            run_chat_command(
                model,
                temperature,
                enable_thinking,
                system,
                database,
                chat_template,
                allow_cpu,
            )
            .await
        }
        Command::Replay {
            database,
            model,
            chat_template,
            allow_cpu,
            inference_id,
        } => run_replay_command(database, model, chat_template, allow_cpu, inference_id).await,
        Command::GenerateWorld {
            database,
            model,
            temperature,
            allow_cpu,
            owner_email,
            minutes,
            seed,
        } => {
            run_generate_world(
                database,
                model,
                temperature,
                allow_cpu,
                owner_email,
                minutes,
                seed,
            )
            .await
        }
        Command::Serve {
            database,
            model,
            chat_template,
            allow_cpu,
        } => run_serve(database, model, chat_template, allow_cpu).await,
    }
}

async fn run_chat_command(
    model: Option<String>,
    temperature: Option<f32>,
    enable_thinking: Option<bool>,
    system: Option<String>,
    database: String,
    chat_template: Option<PathBuf>,
    allow_cpu: bool,
) -> Result<()> {
    let settings = Settings::load()?;
    let model = resolve_model(model.as_deref(), chat_template, &settings)?;
    let mut sampling = settings.sampling(&model);
    if let Some(temperature) = temperature {
        sampling.temperature = temperature;
    }
    if let Some(enable_thinking) = enable_thinking {
        sampling.enable_thinking = enable_thinking;
    }
    run_chat(
        model,
        sampling,
        system,
        Path::new(&database),
        settings.limits,
        allow_cpu,
    )
    .await
}

async fn run_replay_command(
    database: String,
    model: Option<String>,
    chat_template: Option<PathBuf>,
    allow_cpu: bool,
    inference_id: i64,
) -> Result<()> {
    let settings = Settings::load()?;
    run_replay(
        resolve_model(model.as_deref(), chat_template, &settings)?,
        Path::new(&database),
        inference_id,
        settings.limits,
        allow_cpu,
    )
    .await
}

/// Generate a world with the real model and the real world worker, printing its progress and
/// then what was made.
async fn run_generate_world(
    database: String,
    model: Option<String>,
    temperature: Option<f32>,
    allow_cpu: bool,
    owner_email: String,
    minutes: u64,
    seed: String,
) -> Result<()> {
    let settings = Settings::load()?;
    let store = Store::open(&database)
        .await
        .context("opening world database")?;
    store
        .close_interrupted_turns()
        .await
        .context("closing the turns a stopped server left open")?;
    let model = resolve_model(model.as_deref(), None, &settings)?;
    let mut sampling = settings.sampling(&model);
    if let Some(temperature) = temperature {
        sampling.temperature = temperature;
    }
    let owner = store
        .find_or_create_user(&owner_email, "Maker")
        .await
        .context("creating the owner")?;
    let world_id = unfinished_or_new_world(&store, &owner, &seed).await?;
    let worlds = world::World::load(&store).await?;
    let backend = load_game_backend(&store, &worlds, &model, settings.limits, allow_cpu).await?;
    let mut events = world::World::get(&worlds, world_id)
        .context("the world has no worker")?
        .events
        .subscribe();
    let _game = game::Game::with_rules(
        store.clone(),
        worlds,
        backend,
        settings.limits,
        model.path,
        sampling,
        settings.game,
    );
    wait_for_world(&store, &mut events, world_id, minutes, &database).await?;
    print_generated_world(&store, world_id, &database).await
}

/// The owner's world that is still being made, which is continued, or a new one from the seed.
async fn unfinished_or_new_world(store: &Store, owner: &store::User, seed: &str) -> Result<i64> {
    let unfinished = store
        .owned_worlds(owner.id)
        .await?
        .into_iter()
        .rev()
        .find(|world| !world.ready && world.failure.is_none());
    match unfinished {
        Some(world) => {
            println!("Continuing world {} \"{}\".", world.id, world.name);
            Ok(world.id)
        }
        None => Ok(store
            .create_world_to_generate(owner, seed)
            .await
            .context("creating the world")?
            .world_id),
    }
}

/// Print the world's progress as it changes until it is ready or has failed. After `minutes`
/// (0 is no limit) it stops the program, leaving the world to continue the next run.
async fn wait_for_world(
    store: &Store,
    events: &mut tokio::sync::broadcast::Receiver<inspection::DevEvent>,
    world_id: i64,
    minutes: u64,
    database: &str,
) -> Result<()> {
    let deadline = (minutes > 0)
        .then(|| tokio::time::Instant::now() + std::time::Duration::from_secs(minutes * 60));
    let mut shown = None;
    loop {
        let world = store
            .world(world_id)
            .await?
            .context("the world disappeared")?;
        let progress = store.generation_progress(world_id).await?;
        let line = format!(
            "{} | {} inferences | objects: {}",
            progress.phase, progress.inferences, progress.objects
        );
        if shown.as_ref() != Some(&line) {
            println!("{line}");
            shown = Some(line);
        }
        if world.ready || world.failure.is_some() {
            return Ok(());
        }
        let next = events.recv();
        match deadline {
            Some(deadline) => {
                if tokio::time::timeout_at(deadline, next).await.is_err() {
                    println!(
                        "Stopped after {minutes} minutes. Run the same command again with --database {database} to continue."
                    );
                    std::process::exit(2);
                }
            }
            None => {
                let _ = next.await;
            }
        }
    }
}

async fn print_generated_world(store: &Store, world_id: i64, database: &str) -> Result<()> {
    let world = store
        .world(world_id)
        .await?
        .context("the world disappeared")?;
    println!(
        "world {} \"{}\": ready={} failure={:?}",
        world_id, world.name, world.ready, world.failure
    );
    for entry in store.review_list(world_id).await? {
        println!(
            "  [{}] {} {} {}",
            if entry.reviewed { "x" } else { " " },
            entry.kind,
            entry.id,
            entry.name
        );
    }
    println!("Open {database} with `serve --database {database}` to read it in Developer Mode.");
    Ok(())
}

async fn run_serve(
    database: String,
    model: Option<String>,
    chat_template: Option<PathBuf>,
    allow_cpu: bool,
) -> Result<()> {
    let settings = Settings::load()?;
    let web = settings.web()?;
    let store = Store::open(&database)
        .await
        .context("opening web database")?;
    let model = resolve_model(model.as_deref(), chat_template, &settings)?;
    let sampling = settings.sampling(&model);
    let rules = settings.game;
    store
        .recover_presence()
        .await
        .context("recovering execution-host presence")?;
    // A world that was being made when the server stopped simply carries on.
    store
        .close_interrupted_turns()
        .await
        .context("closing the turns a stopped server left open")?;
    let game = web::GameLoad::loading(&store).await?;
    let worlds = game.worlds();
    let loading_game = game.clone();
    let loading_store = store.clone();
    let limits = settings.limits;
    tokio::spawn(async move {
        tracing::info!(model = %model.path, "starting game model load");
        let result = load_game_backend(&loading_store, &worlds, &model, limits, allow_cpu).await;
        loading_game
            .finish(|| {
                let result = result.map(|backend| {
                    game::Game::with_rules(
                        loading_store,
                        worlds,
                        backend,
                        limits,
                        model.path,
                        sampling,
                        rules,
                    )
                });
                match &result {
                    Ok(_) => tracing::info!("game model is ready"),
                    Err(error) => {
                        tracing::error!(error = %format!("{error:#}"), "game model failed to load")
                    }
                }
                result
            })
            .await;
    });
    web::serve(store, web, settings.testing, game).await
}

async fn run_import_scenario(
    database: &Path,
    scenario_path: &Path,
    owner_email: &str,
    owner_name: &str,
) -> Result<()> {
    let scenario = scenario::Scenario::read(scenario_path)?;
    let store = Store::open(database)
        .await
        .context("opening scenario database")?;
    let owner = store
        .find_or_create_user(owner_email, owner_name)
        .await
        .context("resolving scenario owner")?;
    let installed = store
        .install_scenario(&owner, &scenario)
        .await
        .context("installing scenario")?;
    let member = installed.member.clone();
    println!(
        "Installed {} as world {}. {} owns player agent {} for {}.",
        scenario.name,
        installed.world_id,
        owner.display_name,
        member.agent_id,
        installed.character_handle
    );
    Ok(())
}

async fn run_export_scenario(database: &Path, world_id: i64, output: &Path) -> Result<()> {
    let store = Store::open(database)
        .await
        .context("opening scenario database")?;
    let scenario = store
        .export_scenario(world_id)
        .await
        .context("exporting scenario")?;
    let json = serde_json::to_string_pretty(&scenario).context("serializing scenario JSON")?;
    std::fs::write(output, format!("{json}\n"))
        .with_context(|| format!("writing scenario {}", output.display()))?;
    println!(
        "Exported {} from world {} to {}.",
        scenario.name,
        world_id,
        output.display()
    );
    Ok(())
}

/// A `--chat-template` on the command line wins over the configured one, so a
/// template can be tried against any model without editing configuration.
fn resolve_model(
    requested: Option<&str>,
    chat_template: Option<PathBuf>,
    settings: &Settings,
) -> Result<settings::Model> {
    let mut model = settings.model(requested)?;
    if chat_template.is_some() {
        model.chat_template = chat_template;
    }
    Ok(model)
}

async fn backend(
    model: &settings::Model,
    limits: settings::Limits,
    allow_cpu: bool,
) -> Result<MistralRsBackend> {
    let path = model.path.clone();
    let chat_template = model.chat_template.clone();
    let source_model = model.source_model.clone();
    tracing::info!(model = %path, "loading model");
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(MistralRsBackend::load(
            &path,
            chat_template.as_deref(),
            source_model.as_deref(),
            limits,
            allow_cpu,
        ))
    })
    .await
    .context("model loader task ended unexpectedly")?
    .context("failed to load model")
}

async fn load_game_backend(
    store: &Store,
    worlds: &world::Worlds,
    model: &settings::Model,
    limits: settings::Limits,
    allow_cpu: bool,
) -> Result<ScheduledBackend<MistralRsBackend>> {
    let scheduler = InferenceScheduler::new(backend(model, limits, allow_cpu).await?, limits)
        .context("configuring inference scheduling")?;
    scheduler
        .resume(store, worlds)
        .await
        .context("resuming deferred compactions")?;
    Ok(scheduler.foreground())
}

async fn run_chat(
    model: settings::Model,
    sampling: Sampling,
    system: Option<String>,
    database: &Path,
    limits: settings::Limits,
    allow_cpu: bool,
) -> Result<()> {
    let store = Store::open(database)
        .await
        .context("opening inference store")?;
    let world = store
        .create_world("chat sandbox")
        .await
        .context("creating chat sandbox world")?;
    let agent = store
        .create_agent(world)
        .await
        .context("creating chat sandbox agent")?;
    let worlds = world::World::load(&store).await?;
    let events = world::World::get(&worlds, world)?.events.clone();
    let backend = load_game_backend(&store, &worlds, &model, limits, allow_cpu).await?;
    eprintln!("Model loaded. Type a message, or /quit to exit.");
    let branch = store.agent_branch(agent).await?;
    let chat = Chat {
        store,
        agent,
        branch,
        events,
        backend,
        static_messages: system
            .into_iter()
            .map(|content| Message::text(Role::System, content))
            .collect(),
        sampling,
        model,
        limits,
    };
    let mut editor = DefaultEditor::new().context("starting chat line editor")?;
    while let Some(text) = next_chat_message(&mut editor)? {
        chat.say(&text).await?;
    }
    Ok(())
}

/// A conversation with the model in a sandbox world, recorded like any other chat.
struct Chat {
    store: Store,
    agent: i64,
    branch: store::AgentBranch,
    events: tokio::sync::broadcast::Sender<inspection::DevEvent>,
    backend: ScheduledBackend<MistralRsBackend>,
    static_messages: Vec<Message>,
    sampling: Sampling,
    model: settings::Model,
    limits: settings::Limits,
}

impl Chat {
    /// Answer one message from the user, streaming the reply.
    async fn say(&self, text: &str) -> Result<()> {
        let tools: [tools::Tool; 0] = [];
        // Do this before appending the next user row: an earlier compaction
        // must never see a newer chat message in the history it summarizes.
        self.backend
            .before_agent(&self.store, self.branch, &self.events)
            .await
            .context("finishing earlier deferred work for this chat")?;

        self.store
            .append_message(self.agent, &Message::text(Role::User, text))
            .await
            .context("storing chat message")?;

        eprintln!("[model active]");
        // Each REPL turn is one external trigger, so it gets its own budget.
        let budget = agent::Budget::new(self.limits);
        let response = agent::complete(
            &self.store,
            &self.backend,
            &budget,
            agent::Turn {
                events: self.events.clone(),
                branch: self.branch,
                static_messages: &self.static_messages,
                dynamic_context: agent::DynamicContext::Fixed(&[]),
                tools: &tools,
                terminal_reminder: None,
                sampling: self.sampling.clone(),
                model: &self.model.path,
                perceiver: None,
            },
            |token| {
                print!("{token}");
                let _ = std::io::stdout().flush();
            },
            |activity| eprintln!("\n[developer] {activity}"),
        )
        .await
        .context("resolving chat turn")?;
        // A turn may run several inferences, so streamed output spans all of
        // them while `response` is only the last; the store holds the record.
        let llm::Content::Text(_) = response.content else {
            anyhow::bail!("agent loop returned tool calls as its final response");
        };
        println!();
        Ok(())
    }
}

/// The next message the user types, or None when they quit.
fn next_chat_message(editor: &mut DefaultEditor) -> Result<Option<String>> {
    loop {
        let line = match editor.readline("> ") {
            Ok(line) => line,
            Err(ReadlineError::Interrupted | ReadlineError::Eof) => return Ok(None),
            Err(error) => return Err(error).context("reading chat message"),
        };
        if line.is_empty() {
            continue;
        }
        if line == "/quit" {
            return Ok(None);
        }
        editor
            .add_history_entry(line.as_str())
            .context("saving chat input in line-editor history")?;
        return Ok(Some(line));
    }
}

async fn run_replay(
    model: settings::Model,
    database: &Path,
    inference_id: i64,
    limits: settings::Limits,
    allow_cpu: bool,
) -> Result<()> {
    let store = Store::open(database)
        .await
        .context("opening inference store")?;
    let recorded = store
        .reconstruct_inference(inference_id)
        .await
        .with_context(|| format!("reconstructing inference {inference_id}"))?;
    print_recorded_inference(&recorded)?;
    println!("Replayed output:");
    let backend = backend(&model, limits, allow_cpu).await?;
    let response = replay_detached(&store, &backend, &recorded, &model.path).await?;
    println!(
        "\nReplay usage: {} input tokens, {} output tokens",
        response.usage.input_tokens, response.usage.output_tokens
    );
    Ok(())
}

fn print_recorded_inference(recorded: &store::RecordedInference) -> Result<()> {
    println!(
        "Recorded request:\n{}",
        serde_json::to_string_pretty(&recorded.request)?
    );
    if let Some(prompt) = &recorded.model_prompt {
        println!("Actual model prompt:\n{prompt}");
    }
    match &recorded.outcome {
        RecordedOutcome::Response(response) => println!(
            "Recorded output:\n{}",
            serde_json::to_string_pretty(response)?
        ),
        RecordedOutcome::Error(error) => println!("Recorded error:\n{error}"),
        RecordedOutcome::Running => println!("Inference has not finished."),
    }
    Ok(())
}

/// Run the recorded inference again, streaming its output. Detached replay records only the
/// outcome, with no message or compaction side effect (design.md: "Detached replay writes only
/// the outcome"), so it runs the shared recipe step and finishes it through the plain
/// outcome-only `finish_inference` rather than `finish_chat_inference`. It still needs its own
/// throwaway sequence/invocation to satisfy `inference.invocation_id` - every inference belongs
/// to one - but this invocation is never finished as part of a live turn; it exists only to
/// give the replayed inference a valid parent.
async fn replay_detached(
    store: &Store,
    backend: &MistralRsBackend,
    recorded: &store::RecordedInference,
    model_path: &str,
) -> Result<llm::Response> {
    let branch = store
        .history_branch(recorded.branch_id)
        .await
        .context("resolving replayed inference's history branch")?;
    let sequence = store
        .begin_sequence(branch.world_id(), "detached replay")
        .await
        .context("starting detached replay sequence")?;
    let invocation_id = store
        .start_invocation(Some(sequence.id), branch, None, None)
        .await
        .context("starting detached replay invocation")?;
    let run = context::run_recipe(
        store,
        backend,
        context::RecipeCompletion {
            events: tokio::sync::broadcast::channel(256).0,
            agent_id: recorded.agent_id,
            sequence_id: Some(sequence.id),
            invocation_id,
            segments: &recorded.segments,
            sampling: recorded.request.sampling.clone(),
            model: model_path,
        },
        |token| {
            print!("{token}");
            let _ = std::io::stdout().flush();
        },
    )
    .await
    .context("replaying recorded inference")?;
    run.inference
        .finish(store, run.outcome, run.duration_ms)
        .await
        .context("recording replayed inference outcome")?;
    let outcome = if run.result.is_ok() {
        "settled"
    } else {
        "error"
    };
    store
        .finish_invocation(invocation_id, outcome)
        .await
        .context("finishing detached replay invocation")?;
    store
        .finish_sequence(
            sequence.id,
            run.result
                .as_ref()
                .err()
                .map(|error| format!("{error:#}"))
                .as_deref(),
        )
        .await
        .context("finishing detached replay sequence")?;
    run.result.context("running inference")
}
