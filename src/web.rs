use std::{net::SocketAddr, sync::Arc};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{
        Form, Path, Query, State,
        ws::{Message as WebSocketMessage, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header::HOST},
    response::{Html, IntoResponse, Redirect},
    routing::{get, post},
};
use cairnworld::ui::{
    ChatActivity, ChatEntry, ChatRole, ChatTranscript, ClientEvent, GenerationProgressPanel,
    InvitationLive, LandingWorlds, PlayerChat, ServerEvent, WorldInspector, WorldPageLive,
};
use hydration_context::SsrSharedContext;
use leptos::prelude::*;
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointMaybeSet, EndpointNotSet,
    EndpointSet, IssuerUrl, Nonce, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope,
    TokenResponse,
    core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata},
    reqwest,
};
use serde::Deserialize;
use time::Duration;
use tokio::sync::{Notify, RwLock, watch};
use tower_http::services::ServeDir;
use tower_sessions::{Expiry, Session, SessionManagerLayer, cookie::SameSite};
use tower_sessions_sqlx_store::{SqliteStore, sqlx::SqlitePool};

use crate::{
    game::Game,
    inspection::{ChatGraphWindowRequest, ObjectType, WorldObjectCursor},
    llm::Backend,
    mistralrs_backend::MistralRsBackend,
    scenario::Scenario,
    settings,
    store::{PlayerAgent, PlayerChatEntry, Store, World, WorldObjectsQuery},
};

const USER_ID: &str = "user_id";
const OAUTH_STATE: &str = "oauth_state";
const OAUTH_NONCE: &str = "oauth_nonce";
const OAUTH_VERIFIER: &str = "oauth_verifier";
type GoogleClient = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

#[derive(Clone)]
struct Google {
    client: GoogleClient,
    http: reqwest::Client,
}

impl Google {
    async fn discover(config: &settings::Web) -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building Google OIDC HTTP client")?;
        let provider = CoreProviderMetadata::discover_async(
            IssuerUrl::new("https://accounts.google.com".to_string())
                .context("parsing Google OIDC issuer URL")?,
            &http,
        )
        .await
        .context("discovering Google OIDC metadata")?;
        let client = CoreClient::from_provider_metadata(
            provider,
            ClientId::new(config.google_client_id.clone()),
            Some(ClientSecret::new(config.google_client_secret.clone())),
        )
        .set_redirect_uri(
            RedirectUrl::new(config.google_redirect_url.clone())
                .context("parsing Google OIDC redirect URL")?,
        );
        Ok(Self { client, http })
    }
}

#[derive(Clone)]
struct App {
    store: Store,
    google: Google,
    game: GameLoad,
    /// `[testing] create_character_button`: whether members may add characters.
    create_character_button: bool,
}

/// The web-visible lifetime of the one in-process game model.
///
/// HTTP authentication and world browsing do not depend on GPU initialization,
/// so they start while the model is loading. A failed load remains visible to
/// both the terminal and the browser instead of looking like a hung server.
#[derive(Clone)]
pub struct GameLoad {
    worlds: crate::world::Worlds,
    state: Arc<RwLock<GameLoadState>>,
    changed: Arc<Notify>,
    /// Tells long-lived browser streams to close when shutdown begins, so
    /// idle websockets cannot hold shutdown open. The Game closes game-input
    /// admission separately in `Game::shutdown`.
    stopping: Arc<watch::Sender<bool>>,
    /// How many streams are open. Axum does not track upgraded websocket
    /// connections, so shutdown waits for this to reach zero itself; otherwise
    /// the process could exit before a stream sent its final events.
    open_streams: Arc<watch::Sender<usize>>,
}

/// One open browser stream (websocket), counted until dropped.
pub struct OpenStream {
    stopping: watch::Receiver<bool>,
    open_streams: Arc<watch::Sender<usize>>,
}

impl OpenStream {
    /// Completes once the server is shutting down and the stream should close.
    pub async fn stopped(&mut self) {
        crate::world::stopped(&mut self.stopping).await;
    }
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        self.open_streams.send_modify(|open| *open -= 1);
    }
}

enum GameLoadState {
    Loading,
    Ready(Arc<Game<MistralRsBackend>>),
    Failed(String),
}

pub enum GameAvailability {
    Loading,
    Ready(Arc<Game<MistralRsBackend>>),
    Failed(String),
}

impl GameLoad {
    pub async fn loading(store: &Store) -> Result<Self> {
        Ok(Self {
            worlds: crate::world::World::load(store).await?,
            state: Arc::new(RwLock::new(GameLoadState::Loading)),
            changed: Arc::new(Notify::new()),
            stopping: Arc::new(watch::channel(false).0),
            open_streams: Arc::new(watch::channel(0).0),
        })
    }

    pub fn open_stream(&self) -> OpenStream {
        self.open_streams.send_modify(|open| *open += 1);
        OpenStream {
            stopping: self.stopping.subscribe(),
            open_streams: Arc::clone(&self.open_streams),
        }
    }

    /// Routine shutdown: tell browser streams to close, let the game finish
    /// all accepted work (a game that is still loading or failed to load has
    /// accepted none), then wait for every stream to finish sending.
    pub async fn shutdown(&self) -> Result<()> {
        self.stopping.send_replace(true);
        let drained = match self.availability().await {
            GameAvailability::Ready(game) => game.shutdown().await,
            GameAvailability::Loading | GameAvailability::Failed(_) => Ok(()),
        };
        self.open_streams
            .subscribe()
            .wait_for(|open| *open == 0)
            .await
            .context("waiting for browser streams to close")?;
        drained
    }

    pub async fn finish(&self, build: impl FnOnce() -> Result<Arc<Game<MistralRsBackend>>>) {
        let mut current = self.state.write().await;
        // Shutdown sets the flag before it reads the state, so either it sees
        // the finished game and drains it, or this sees the flag: no game
        // ever starts workers after shutdown has returned.
        let state = if *self.stopping.borrow() {
            GameLoadState::Failed("the server is stopping".to_string())
        } else {
            match build() {
                Ok(game) => GameLoadState::Ready(game),
                Err(error) => GameLoadState::Failed(format!("{error:#}")),
            }
        };
        *current = state;
        self.changed.notify_waiters();
    }

    pub async fn availability(&self) -> GameAvailability {
        match &*self.state.read().await {
            GameLoadState::Loading => GameAvailability::Loading,
            GameLoadState::Ready(game) => GameAvailability::Ready(Arc::clone(game)),
            GameLoadState::Failed(error) => GameAvailability::Failed(error.clone()),
        }
    }

    pub fn worlds(&self) -> crate::world::Worlds {
        Arc::clone(&self.worlds)
    }

    fn world(&self, id: i64) -> Result<Arc<crate::world::World>> {
        crate::world::World::get(&self.worlds, id)
    }

    pub async fn wait_until_ready(&self) -> GameAvailability {
        loop {
            let changed = self.changed.notified();
            match self.availability().await {
                GameAvailability::Loading => changed.await,
                availability => return availability,
            }
        }
    }
}

#[derive(Deserialize)]
struct Callback {
    code: String,
    state: String,
}

#[derive(Deserialize)]
struct InvitationForm {
    max_uses: Option<i64>,
}

#[derive(Deserialize)]
struct DisplayNameForm {
    display_name: String,
}

/// The complete route table, shared by the real server and route tests so
/// both exercise the identical handlers and state.
fn router(app: App, sessions: SqliteStore, secure_cookies: bool) -> Router {
    Router::new()
        .route("/", get(landing))
        .route("/auth/google", get(begin_login))
        .route("/auth/google/callback", get(finish_login))
        .route("/logout", post(logout))
        .route("/profile", post(update_display_name))
        .route("/worlds", post(create_bread_thief_world))
        .route("/worlds/generate", post(create_generated_world))
        .route("/worlds/list", get(user_worlds_json))
        .route("/changes/ws", get(user_changes_socket))
        .route("/world/{world_id}", get(world_detail))
        .route("/world/{world_id}/page", get(world_page_json))
        .route("/world/{world_id}/changes/ws", get(world_changes_socket))
        .route("/world/{world_id}/progress/ws", get(progress_socket))
        .route("/world/{world_id}/developer-mode", post(set_developer_mode))
        .route(
            "/world/{world_id}/inspect/chat_turns",
            get(inspect_chat_turns),
        )
        .route(
            "/world/{world_id}/inspect/chat_turns/{chat_turn_id}",
            get(inspect_chat_turn),
        )
        .route(
            "/world/{world_id}/inspect/inferences/{inference_id}",
            get(inspect_inference),
        )
        .route("/world/{world_id}/inspect/agents", get(inspect_agents))
        .route(
            "/world/{world_id}/inspect/chats",
            get(inspect_chat_graph_window),
        )
        .route("/world/{world_id}/inspect/history", get(inspect_history))
        .route(
            "/world/{world_id}/inspect/history/linear",
            get(inspect_linear_history),
        )
        .route(
            "/world/{world_id}/inspect/history/path",
            get(inspect_path_history),
        )
        .route("/world/{world_id}/inspect/objects", get(inspect_objects))
        .route("/world/{world_id}/inspect/events", get(inspect_events))
        .route("/world/{world_id}/invitations", post(create_invitation))
        .route(
            "/world/{world_id}/invitations/{token}/revoke",
            post(revoke_invitation),
        )
        .route("/world/{world_id}/members/{user_id}", post(remove_member))
        .route(
            "/world/{world_id}/characters",
            post(create_player_character),
        )
        .route(
            "/invite/{token}",
            get(invitation_page).post(accept_invitation),
        )
        .route("/invite/{token}/status", get(invitation_status_json))
        .route("/invite/{token}/changes/ws", get(invitation_changes_socket))
        .route(
            "/world/{world_id}/characters/{character_id}/play",
            get(game_page),
        )
        .route(
            "/world/{world_id}/characters/{character_id}/ws",
            get(game_socket),
        )
        .nest_service("/pkg", ServeDir::new("target/site/pkg"))
        .nest_service("/media", ServeDir::new("media"))
        .with_state(app)
        .layer(
            SessionManagerLayer::new(sessions)
                .with_secure(secure_cookies)
                // Google returns through a top-level cross-site GET, for which an
                // OAuth login session must use Lax rather than the library's Strict default.
                .with_same_site(SameSite::Lax)
                .with_expiry(Expiry::OnInactivity(Duration::days(30))),
        )
}

/// Serve the OAuth-only browser entrypoint. The Google exchange is deliberately
/// performed by the OpenID Connect crate; Cairnworld only persists the verified
/// email identity it receives and resolves access from that identity.
pub async fn serve(
    store: Store,
    config: &settings::Web,
    testing: settings::Testing,
    game: GameLoad,
) -> Result<()> {
    let bind: SocketAddr = config
        .bind
        .parse()
        .with_context(|| format!("parsing web.bind `{}`", config.bind))?;
    let google = Google::discover(config).await?;
    let sessions = session_store(store.pool()).await?;
    tracing::info!(
        bind = %bind,
        redirect_url = %config.google_redirect_url,
        "web configuration is ready; binding listener"
    );
    let secure_cookies = config.google_redirect_url.starts_with("https://");
    let shutdown_game = game.clone();
    let app = router(
        App {
            store,
            google,
            game,
            create_character_button: testing.create_character_button,
        },
        sessions,
        secure_cookies,
    );
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding web server at {bind}"))?;
    tracing::info!(address = %listener.local_addr()?, "web server is listening");
    // The signal future completes only once accepted work has drained, so
    // HTTP stays up (refusing new game input) until then and the caller
    // releases the database and model only after serving has finished.
    let shutdown_result = Arc::new(std::sync::Mutex::new(Ok(())));
    let recorded_result = Arc::clone(&shutdown_result);
    axum::serve(listener, app.into_make_service())
        .with_graceful_shutdown(async move {
            shutdown_requested().await;
            *recorded_result.lock().expect("shutdown result poisoned") =
                shutdown_game.shutdown().await;
        })
        .await
        .context("serving web application")?;
    std::mem::replace(
        &mut *shutdown_result.lock().expect("shutdown result poisoned"),
        Ok(()),
    )
    .context("shutting down the game")
}

/// Wait for the first supported termination request, then arm a second one as
/// an explicit force-stop. A forced exit is a crash: the next startup closes
/// whatever it interrupted.
async fn shutdown_requested() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("installing SIGTERM handler");
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.expect("waiting for Ctrl+C"),
            _ = terminate.recv() => {}
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows;
        let mut break_key = windows::ctrl_break().expect("installing Ctrl+Break handler");
        let mut close = windows::ctrl_close().expect("installing console close handler");
        let mut logoff = windows::ctrl_logoff().expect("installing logoff handler");
        let mut shutdown = windows::ctrl_shutdown().expect("installing system shutdown handler");
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.expect("waiting for Ctrl+C"),
            _ = break_key.recv() => {}
            _ = close.recv() => {}
            _ = logoff.recv() => {}
            _ = shutdown.recv() => {}
        }
    }
    tracing::info!(
        "shutdown requested: finishing accepted turns; press Ctrl+C again to force a crash-style stop"
    );
    tokio::spawn(async {
        tokio::signal::ctrl_c().await.expect("waiting for Ctrl+C");
        tracing::warn!("forced stop; interrupted turns will be closed at the next startup");
        std::process::exit(130);
    });
}

async fn session_store(pool: SqlitePool) -> Result<SqliteStore> {
    let store = SqliteStore::new(pool);
    store.migrate().await.context("migrating session store")?;
    Ok(store)
}

async fn landing(State(app): State<App>, session: Session) -> Result<Html<String>, WebError> {
    let user = match session.get::<i64>(USER_ID).await? {
        Some(id) => app.store.user(id).await?,
        None => None,
    };
    let worlds = match &user {
        Some(user) => app.store.owned_worlds(user.id).await?,
        None => vec![],
    };
    Ok(Html(render_page(
        "Cairnworld",
        true,
        move || view! { <Landing user=user worlds=worlds/> },
    )))
}

async fn begin_login(session: Session, State(app): State<App>) -> Result<Redirect, WebError> {
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let (url, state, nonce) = app
        .google
        .client
        .authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        .add_scope(Scope::new("email".to_string()))
        .add_scope(Scope::new("profile".to_string()))
        .set_pkce_challenge(challenge)
        .url();
    session.insert(OAUTH_STATE, state.secret()).await?;
    session.insert(OAUTH_NONCE, nonce.secret()).await?;
    session.insert(OAUTH_VERIFIER, verifier.secret()).await?;
    Ok(Redirect::temporary(url.as_str()))
}

async fn finish_login(
    State(app): State<App>,
    headers: HeaderMap,
    session: Session,
    Query(callback): Query<Callback>,
) -> Result<Redirect, WebError> {
    let pending = take_pending_login(&session, &headers, &callback.state).await?;
    let (email, display_name) = verified_google_account(&app, callback.code, pending).await?;
    let user = app.store.find_or_create_user(&email, &display_name).await?;
    session.insert(USER_ID, user.id).await?;
    Ok(Redirect::to("/"))
}

/// What the browser stored when the login began.
struct PendingLogin {
    nonce: Nonce,
    verifier: PkceCodeVerifier,
}

/// Take the stored login, so a callback can be used only once, and check the
/// callback is the answer to it.
async fn take_pending_login(
    session: &Session,
    headers: &HeaderMap,
    callback_state: &str,
) -> Result<PendingLogin, WebError> {
    let callback_host = headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("<missing or invalid>");
    let session_loaded = session.id().is_some();
    tracing::info!(
        callback_host,
        session_loaded,
        "received Google OAuth callback"
    );
    let expected_state = session
        .remove::<String>(OAUTH_STATE)
        .await?
        .with_context(|| {
            format!(
                "Google callback has no login state; callback host was `{callback_host}`, and the server {}load a valid session cookie and record",
                if session_loaded {
                    "did"
                } else {
                    "did not"
                }
            )
        })?;
    if callback_state != expected_state {
        return Err(WebError::bad_request(
            "Google callback state does not match login state",
        ));
    }
    let nonce = Nonce::new(
        session
            .remove::<String>(OAUTH_NONCE)
            .await?
            .context("Google callback has no login nonce")?,
    );
    let verifier = PkceCodeVerifier::new(
        session
            .remove::<String>(OAUTH_VERIFIER)
            .await?
            .context("Google callback has no PKCE verifier")?,
    );
    Ok(PendingLogin { nonce, verifier })
}

/// The email and display name of the verified Google account that approved the
/// login.
async fn verified_google_account(
    app: &App,
    code: String,
    pending: PendingLogin,
) -> Result<(String, String), WebError> {
    let tokens = app
        .google
        .client
        .exchange_code(AuthorizationCode::new(code))
        .context("preparing Google authorization-code exchange")?
        .set_pkce_verifier(pending.verifier)
        .request_async(&app.google.http)
        .await
        .context("exchanging Google authorization code")?;
    let claims = tokens
        .id_token()
        .context("Google did not return an ID token")?
        .claims(&app.google.client.id_token_verifier(), &pending.nonce)
        .context("verifying Google ID token")?;
    if claims.email_verified() != Some(true) {
        return Err(WebError::bad_request(
            "Google account email is not verified",
        ));
    }
    let email = claims
        .email()
        .context("Google ID token contains no email address")?
        .as_str();
    let display_name = claims
        .name()
        .and_then(|name| name.get(None))
        .map(|name| name.as_str().to_string())
        .unwrap_or_else(|| email.to_string());
    Ok((email.to_string(), display_name))
}

async fn logout(session: Session) -> Result<Redirect, WebError> {
    session.remove::<i64>(USER_ID).await?;
    Ok(Redirect::to("/"))
}

async fn update_display_name(
    State(app): State<App>,
    session: Session,
    Form(form): Form<DisplayNameForm>,
) -> Result<Redirect, WebError> {
    let name = form.display_name.trim();
    if name.is_empty() {
        return Err(WebError::bad_request("display name cannot be empty"));
    }
    let user = session_user(&app.store, &session).await?;
    app.store.rename_user(user.id, name).await?;
    Ok(Redirect::to("/"))
}

async fn create_bread_thief_world(
    State(app): State<App>,
    session: Session,
) -> Result<Redirect, WebError> {
    let user = session_user(&app.store, &session).await?;
    let scenario = Scenario::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/scenarios/bread_thief.json"
    ))
    .context("reading checked-in Bread Thief scenario")?;
    // Serialize installation with model readiness so a world created during
    // loading is included before play becomes available.
    let state = app.game.state.write().await;
    let installed = app.store.install_scenario(&user, &scenario).await?;
    let world = crate::world::World::install(&app.game.worlds, installed.world_id);
    if let GameLoadState::Ready(game) = &*state {
        game.start_world(world);
    }
    Ok(Redirect::to(&format!("/world/{}", installed.world_id)))
}

#[derive(Deserialize)]
struct SeedForm {
    seed: String,
}

/// Create a world and start the Questioner and Storyteller developing it from
/// the owner's optional seed prompt.
async fn create_generated_world(
    State(app): State<App>,
    session: Session,
    Form(form): Form<SeedForm>,
) -> Result<Redirect, WebError> {
    let user = session_user(&app.store, &session).await?;
    // Serialize creation with model readiness so a world created during
    // loading is included before generation starts.
    let state = app.game.state.write().await;
    let member = app
        .store
        .create_world_to_generate(&user, form.seed.trim())
        .await?;
    let world = crate::world::World::install(&app.game.worlds, member.world_id);
    if let GameLoadState::Ready(game) = &*state {
        game.start_world(world);
    }
    Ok(Redirect::to(&format!("/world/{}", member.world_id)))
}

/// What the viewer's page of the world shows, for a member only.
async fn world_page(
    app: &App,
    viewer_id: i64,
    world_id: i64,
) -> Result<cairnworld::world_page::WorldPage, WebError> {
    use cairnworld::world_page::{PageCharacter, PageInvitation, PageMember, WorldPage};
    if !app.store.has_active_membership(viewer_id, world_id).await? {
        return Err(WebError::forbidden(format!(
            "user {viewer_id} has no active access to world {world_id}"
        )));
    }
    let world = app
        .store
        .world(world_id)
        .await?
        .with_context(|| format!("active membership references missing world {world_id}"))?;
    let members = app.store.world_members(world_id).await?;
    let is_owner = world.owner_id == viewer_id;
    let invitations = if is_owner {
        app.store.invitations(viewer_id, world_id).await?
    } else {
        vec![]
    };
    Ok(WorldPage {
        id: world.id,
        name: world.name,
        viewer_id,
        is_owner,
        create_character: app.create_character_button,
        ready: world.ready,
        failure: world.failure,
        seed: world.seed,
        developer_mode: world.developer_mode,
        members: members
            .into_iter()
            .map(|member| PageMember {
                user_id: member.user_id,
                display_name: member.display_name,
                access: member.access,
                away: member.away,
                characters: member
                    .characters
                    .into_iter()
                    .map(|character| PageCharacter {
                        id: character.id,
                        name: character.name,
                    })
                    .collect(),
            })
            .collect(),
        invitations: invitations
            .into_iter()
            .map(|invitation| PageInvitation {
                token: invitation.token,
                max_uses: invitation.max_uses,
                uses: invitation.uses,
            })
            .collect(),
    })
}

async fn world_detail(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
) -> Result<Html<String>, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    let page = world_page(&app, viewer.id, world_id).await?;
    let progress = app.store.generation_progress(world_id).await?;
    Ok(Html(render_page(
        "Cairnworld",
        true,
        move || view! { <WorldDetail page progress/> },
    )))
}

/// The world's page as data, which an open page reads again when game data changes.
async fn world_page_json(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
) -> Result<impl IntoResponse, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    Ok(Json(world_page(&app, viewer.id, world_id).await?))
}

/// The worlds the signed-in user owns, which the landing page reads again when game data changes.
async fn user_worlds_json(
    State(app): State<App>,
    session: Session,
) -> Result<impl IntoResponse, WebError> {
    let user = session_user(&app.store, &session).await?;
    Ok(Json(world_links(app.store.owned_worlds(user.id).await?)))
}

fn world_links(worlds: Vec<World>) -> Vec<cairnworld::world_page::WorldLink> {
    worlds
        .into_iter()
        .map(|world| cairnworld::world_page::WorldLink {
            id: world.id,
            name: world.name,
        })
        .collect()
}

/// A member's page of the world hears when game data changes, and reads what it shows again.
async fn world_changes_socket(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
    websocket: WebSocketUpgrade,
) -> Result<axum::response::Response, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    if !app.store.has_active_membership(viewer.id, world_id).await? {
        return Err(WebError::forbidden(format!(
            "user {} has no active access to world {world_id}",
            viewer.id
        )));
    }
    let stream = app.game.open_stream();
    Ok(websocket.on_upgrade(move |socket| {
        changes_connection(socket, stream, app.store, Some((viewer.id, world_id)))
    }))
}

/// The landing page of a signed-in user hears when game data changes.
async fn user_changes_socket(
    State(app): State<App>,
    session: Session,
    websocket: WebSocketUpgrade,
) -> Result<axum::response::Response, WebError> {
    session_user(&app.store, &session).await?;
    let stream = app.game.open_stream();
    Ok(websocket.on_upgrade(move |socket| changes_connection(socket, stream, app.store, None)))
}

/// Says "changed" each time game data changes, and nothing else: the page reads what it shows itself, through
/// routes that check who is asking. A member of a world stops hearing once they are no longer one.
async fn changes_connection(
    mut socket: WebSocket,
    mut stream: OpenStream,
    store: Store,
    member: Option<(i64, i64)>,
) {
    let mut changes = store.changes();
    loop {
        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            // The page reconnects when the server is back.
            _ = stream.stopped() => return,
        }
        if let Some((user_id, world_id)) = member {
            match store.has_active_membership(user_id, world_id).await {
                Ok(true) => {}
                Ok(false) => return,
                Err(error) => {
                    tracing::error!(user_id, world_id, error = %format!("{error:#}"), "ending a page's change socket: membership check failed");
                    return;
                }
            }
        }
        if socket
            .send(WebSocketMessage::Text("changed".into()))
            .await
            .is_err()
        {
            return;
        }
    }
}

/// The world page's live progress: the same kind of websocket event stream
/// the player chat uses, sent whenever the world changes while it is made.
async fn progress_socket(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
    websocket: WebSocketUpgrade,
) -> Result<axum::response::Response, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    if !app.store.has_active_membership(viewer.id, world_id).await? {
        return Err(WebError::forbidden(format!(
            "user {} has no active access to world {world_id}",
            viewer.id
        )));
    }
    let events = app.game.world(world_id)?.events.subscribe();
    let stream = app.game.open_stream();
    Ok(websocket
        .on_upgrade(move |socket| progress_connection(socket, events, stream, app.store, world_id)))
}

async fn progress_connection(
    mut socket: WebSocket,
    mut events: tokio::sync::broadcast::Receiver<crate::inspection::DevEvent>,
    mut stream: OpenStream,
    store: Store,
    world_id: i64,
) {
    loop {
        let progress = match store.generation_progress(world_id).await {
            Ok(progress) => progress,
            Err(error) => {
                tracing::error!(world_id, error = %format!("{error:#}"), "reading generation progress");
                return;
            }
        };
        let finished = progress.finished;
        if send_event(
            &mut socket,
            &ServerEvent::Progress(library_progress(progress)),
        )
        .await
        .is_err()
            || finished
        {
            return;
        }
        // Wait for the world to change; streamed tokens do not change the progress.
        loop {
            tokio::select! {
                received = events.recv() => match received {
                    Ok(crate::inspection::DevEvent::Token { .. }) => continue,
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                _ = stream.stopped() => {
                    let _ = send_event(&mut socket, &ServerEvent::Stopping).await;
                    return;
                }
            }
        }
    }
}

/// The islands are built in the library crate, so they take that crate's type.
fn library_progress(
    progress: crate::inspection::GenerationProgress,
) -> cairnworld::inspection::GenerationProgress {
    cairnworld::inspection::GenerationProgress {
        phase: progress.phase,
        inferences: progress.inferences,
        objects: progress.objects,
        finished: progress.finished,
    }
}

async fn create_invitation(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
    Form(form): Form<InvitationForm>,
) -> Result<Redirect, WebError> {
    let owner = session_user(&app.store, &session).await?;
    app.store
        .create_invitation(owner.id, world_id, form.max_uses)
        .await?;
    Ok(Redirect::to(&format!("/world/{world_id}")))
}

#[derive(Deserialize)]
struct DeveloperModeForm {
    enabled: bool,
}

/// Owner-only toggle for the world's inspection views. Recording is unaffected.
async fn set_developer_mode(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
    Form(form): Form<DeveloperModeForm>,
) -> Result<Redirect, WebError> {
    let owner = session_user(&app.store, &session).await?;
    let world = app.game.world(world_id)?;
    world
        .set_developer_mode(&app.store, owner.id, form.enabled)
        .await?;
    Ok(Redirect::to(&format!("/world/{world_id}")))
}

#[derive(Deserialize)]
struct InspectPage {
    before: Option<i64>,
    limit: Option<i64>,
}

/// How many rows an inspection page returns: the caller's `limit`, within 1 to 200, else 50.
fn page_limit(limit: Option<i64>) -> i64 {
    limit.unwrap_or(50).clamp(1, 200)
}

/// A window of the chat graph: the newest rows, the rows around the chat `around`, or the rows from `from`; never
/// both of those. `limit` is how many rows, 50 if absent.
#[derive(Deserialize)]
struct ChatGraphWindowQuery {
    around: Option<i64>,
    from: Option<i64>,
    limit: Option<i64>,
}

/// A window on the history of a chat: `chat` (and optionally one of its `entry` IDs) opens it; `after`
/// is the JSON cursor a previous page returned for the end being scrolled.
#[derive(Deserialize)]
struct HistoryQuery {
    chat: Option<i64>,
    entry: Option<i64>,
    after: Option<String>,
    limit: Option<i64>,
}

/// What a history request asks for.
enum HistoryRequest<Cursor> {
    Open { chat_id: i64, entry_id: Option<i64> },
    Continue(Cursor),
}

impl HistoryQuery {
    fn request<Cursor: serde::de::DeserializeOwned>(
        &self,
    ) -> Result<HistoryRequest<Cursor>, WebError> {
        match (&self.after, self.chat) {
            (Some(after), None) => serde_json::from_str(after)
                .map(HistoryRequest::Continue)
                .map_err(|error| WebError::bad_request(format!("invalid history cursor: {error}"))),
            (None, Some(chat_id)) => Ok(HistoryRequest::Open {
                chat_id,
                entry_id: self.entry,
            }),
            _ => Err(WebError::bad_request(
                "a history request names a chat or a cursor to continue, not both or neither",
            )),
        }
    }
}

impl InspectPage {
    fn limit(&self) -> i64 {
        page_limit(self.limit)
    }
}

/// Stable filtering and paging for the current-world object index. `type` and
/// `id` are also the direct-object URL fields, so a relationship link fetches
/// its precise target rather than relying on the browser's currently loaded
/// page.
#[derive(Deserialize)]
struct WorldObjectsPage {
    #[serde(rename = "type")]
    object_type: Option<String>,
    id: Option<i64>,
    search: Option<String>,
    after: Option<String>,
    limit: Option<i64>,
}

impl WorldObjectsPage {
    fn object_type(&self) -> Result<Option<ObjectType>, WebError> {
        self.object_type
            .as_deref()
            .map(|value| {
                ObjectType::parse(value).ok_or_else(|| {
                    WebError::bad_request(format!("unknown world object type {value:?}"))
                })
            })
            .transpose()
    }

    fn after(&self) -> Result<Option<WorldObjectCursor>, WebError> {
        self.after
            .as_deref()
            .map(|cursor| {
                serde_json::from_str(cursor).map_err(|error| {
                    WebError::bad_request(format!("invalid world object cursor: {error}"))
                })
            })
            .transpose()
    }

    fn limit(&self) -> i64 {
        page_limit(self.limit)
    }
}

/// Every inspection route resolves the signed-in viewer, then defers the
/// active-membership-and-enabled-mode check to the store query itself.
async fn inspect_chat_turns(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
    Query(page): Query<InspectPage>,
) -> Result<impl IntoResponse, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    Ok(Json(
        app.store
            .world_chat_turns(viewer.id, world_id, page.before, page.limit())
            .await?,
    ))
}

async fn inspect_chat_turn(
    State(app): State<App>,
    session: Session,
    Path((world_id, chat_turn_id)): Path<(i64, i64)>,
) -> Result<impl IntoResponse, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    Ok(Json(
        app.store
            .chat_turn_inspection(viewer.id, world_id, chat_turn_id)
            .await?,
    ))
}

async fn inspect_inference(
    State(app): State<App>,
    session: Session,
    Path((world_id, inference_id)): Path<(i64, i64)>,
) -> Result<impl IntoResponse, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    Ok(Json(
        app.store
            .inference_evidence(viewer.id, world_id, inference_id)
            .await?,
    ))
}

async fn inspect_agents(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
) -> Result<impl IntoResponse, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    Ok(Json(app.store.world_agents(viewer.id, world_id).await?))
}

/// A window of the world's GM chat graph with every edge that crosses it, read directly wherever it is.
async fn inspect_chat_graph_window(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
    Query(query): Query<ChatGraphWindowQuery>,
) -> Result<impl IntoResponse, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    let request = match (query.around, query.from) {
        (Some(_), Some(_)) => {
            return Err(WebError::bad_request(
                "a graph window is around a chat or from a row, not both",
            ));
        }
        (Some(chat_id), None) => ChatGraphWindowRequest::Around { chat_id },
        (None, Some(row)) => ChatGraphWindowRequest::From { row },
        (None, None) => ChatGraphWindowRequest::Latest,
    };
    let limit = query.limit.unwrap_or(50);
    if !(1..=crate::store::MAX_WINDOW_ROWS).contains(&limit) {
        return Err(WebError::bad_request(format!(
            "a graph window holds 1 to {} rows, not {limit}",
            crate::store::MAX_WINDOW_ROWS
        )));
    }
    Ok(Json(
        app.store
            .chat_graph_window(viewer.id, world_id, request, limit)
            .await?,
    ))
}

/// A chat's history in the form its kind of chat has, opened where `entry` is or at its start. Later
/// requests for more go to the route of that form.
async fn inspect_history(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
    Query(query): Query<HistoryQuery>,
) -> Result<impl IntoResponse, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    let HistoryRequest::Open { chat_id, entry_id } = query.request::<()>()? else {
        return Err(WebError::bad_request(
            "a history is opened at a chat, not continued",
        ));
    };
    Ok(Json(
        app.store
            .open_history(
                viewer.id,
                world_id,
                chat_id,
                entry_id,
                page_limit(query.limit),
            )
            .await?,
    ))
}

/// A player, NPC or role agent's history: one chat's entries.
async fn inspect_linear_history(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
    Query(query): Query<HistoryQuery>,
) -> Result<impl IntoResponse, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    let limit = page_limit(query.limit);
    Ok(Json(match query.request()? {
        HistoryRequest::Open { chat_id, entry_id } => {
            app.store
                .linear_window(viewer.id, world_id, chat_id, entry_id, limit)
                .await?
        }
        HistoryRequest::Continue(cursor) => {
            app.store
                .linear_continue(viewer.id, world_id, cursor, limit)
                .await?
        }
    }))
}

/// A GM's history: the path across the chats its group split and merged through.
async fn inspect_path_history(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
    Query(query): Query<HistoryQuery>,
) -> Result<impl IntoResponse, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    let limit = page_limit(query.limit);
    Ok(Json(match query.request()? {
        HistoryRequest::Open { chat_id, entry_id } => {
            app.store
                .history_window(viewer.id, world_id, chat_id, entry_id, limit)
                .await?
        }
        HistoryRequest::Continue(cursor) => {
            app.store
                .history_continue(viewer.id, world_id, cursor, limit)
                .await?
        }
    }))
}

async fn inspect_objects(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
    Query(page): Query<WorldObjectsPage>,
) -> Result<impl IntoResponse, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    let object_type = page.object_type()?;
    let after = page.after()?;
    let limit = page.limit();
    Ok(Json(
        app.store
            .world_objects(
                viewer.id,
                world_id,
                WorldObjectsQuery {
                    object_type,
                    object_id: page.id,
                    search: page.search,
                    after,
                    limit,
                },
            )
            .await?,
    ))
}

/// Live Developer Mode events for one world: inference lifecycle, streamed
/// tokens, change wake-ups and the developer_mode toggle itself, so an
/// already-open game page updates without a reload. Read-only from the
/// browser's side - unlike the player chat socket, this never accepts an
/// incoming message.
///
/// Subscribes before running the initial access query (design.md's Live
/// inspection protocol): a membership/mode change racing the subscribe can
/// then never fall in the gap between "checked access" and "started
/// listening" for this connection.
async fn inspect_events(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
    websocket: WebSocketUpgrade,
) -> Result<axum::response::Response, WebError> {
    let viewer = session_user(&app.store, &session).await?;
    let subscriptions = DevSubscriptions {
        events: app.game.world(world_id)?.events.subscribe(),
        // Before the access query, like the events: a commit after this is reported, and one before it is
        // read by whatever the page reads next.
        changes: app.store.changes(),
        stream: app.game.open_stream(),
    };
    let access = app.store.access_for(viewer.id, world_id).await?;
    Ok(websocket.on_upgrade(move |socket| {
        dev_events_connection(
            socket,
            subscriptions,
            app.store,
            viewer.id,
            world_id,
            access,
        )
    }))
}

/// What a live inspection connection listens to, subscribed before its access snapshot.
struct DevSubscriptions {
    events: tokio::sync::broadcast::Receiver<crate::inspection::DevEvent>,
    /// Changes of game data, in any world.
    changes: tokio::sync::watch::Receiver<u64>,
    stream: OpenStream,
}

/// Re-runs `Store::access_for` before every private outbound frame - the one
/// indexed query HTTP inspection routes also use - rather than trusting any
/// cached mode/membership flag. `AccessChanged`/`DeveloperModeChanged` are
/// wake-ups only; the recheck they trigger is the actual authorization
/// decision, per design.md's Live inspection protocol. A plain query then a
/// plain `socket.send` - never a transaction or lock held across the send.
async fn dev_events_connection(
    mut socket: WebSocket,
    subscriptions: DevSubscriptions,
    store: Store,
    viewer_id: i64,
    world_id: i64,
    initial_access: crate::store::Access,
) {
    let DevSubscriptions {
        mut events,
        mut changes,
        mut stream,
    } = subscriptions;
    let mut developer_mode = initial_access.developer_mode;
    if !initial_access.active_member {
        return;
    }
    // One change on activation, after the same fresh access check as any other event: whatever the view read
    // before it was listening may be behind, so it reads again, and one that reads after this sees the world
    // as it is. The event is the existing content-free one.
    let mut pending = Some(crate::inspection::DevEvent::DataChanged);
    loop {
        // `recheck` is `None` once the connection must close (removed
        // membership or a failed access query - the latter terminates
        // visibly via the logged error rather than silently); `Some(extra)`
        // carries whichever event, if any, this iteration should still send
        // after the mode toggle itself, now that access is current again.
        let recheck = async |socket: &mut WebSocket,
                             developer_mode: &mut bool,
                             extra: Option<crate::inspection::DevEvent>,
                             context: &str|
               -> Result<bool> {
            let access = store
                .access_for(viewer_id, world_id)
                .await
                .inspect_err(|error| {
                    tracing::error!(
                        viewer_id, world_id, error = %format!("{error:#}"),
                        "terminating live inspection: access check failed {context}"
                    );
                })?;
            if !access.active_member {
                return Ok(false);
            }
            let mode_changed = *developer_mode != access.developer_mode;
            *developer_mode = access.developer_mode;
            if mode_changed {
                send_dev_event(
                    socket,
                    crate::inspection::DevEvent::DeveloperModeChanged {
                        enabled: *developer_mode,
                    },
                )
                .await?;
            }
            if !*developer_mode {
                return Ok(true);
            }
            if let Some(extra) = extra {
                send_dev_event(socket, extra).await?;
            }
            Ok(true)
        };
        let received = if let Some(first) = pending.take() {
            Ok(first)
        } else {
            tokio::select! {
                received = events.recv() => received,
                // Any commit of game data, in any world: the view asks for what is new, which may be nothing.
                changed = changes.changed() => match changed {
                    Ok(()) => Ok(crate::inspection::DevEvent::DataChanged),
                    Err(_) => return,
                },
                // The viewer reconnects when the server is back.
                _ = stream.stopped() => return,
            }
        };
        let result = match received {
            Ok(event) => {
                // A dropped AccessChanged cannot authorize later private
                // frames: this recheck, not the received event, is what
                // actually authorizes forwarding it.
                let extra = (!matches!(
                    event,
                    crate::inspection::DevEvent::DeveloperModeChanged { .. }
                        | crate::inspection::DevEvent::AccessChanged
                ))
                .then_some(event);
                recheck(&mut socket, &mut developer_mode, extra, "after an event").await
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                recheck(
                    &mut socket,
                    &mut developer_mode,
                    Some(crate::inspection::DevEvent::ResyncRequired { skipped }),
                    "after broadcast lag",
                )
                .await
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        };
        match result {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::error!(viewer_id, world_id, error = %error, "terminating live inspection");
                return;
            }
        }
    }
}

async fn send_dev_event(socket: &mut WebSocket, event: crate::inspection::DevEvent) -> Result<()> {
    let text = serde_json::to_string(&event).context("encoding live inspection event")?;
    socket
        .send(WebSocketMessage::Text(text.into()))
        .await
        .context("sending live inspection event")
}

async fn revoke_invitation(
    State(app): State<App>,
    session: Session,
    Path((world_id, token)): Path<(i64, String)>,
) -> Result<Redirect, WebError> {
    let owner = session_user(&app.store, &session).await?;
    app.store
        .revoke_invitation(owner.id, world_id, &token)
        .await?;
    Ok(Redirect::to(&format!("/world/{world_id}")))
}

async fn remove_member(
    State(app): State<App>,
    session: Session,
    Path((world_id, user_id)): Path<(i64, i64)>,
) -> Result<Redirect, WebError> {
    let owner = session_user(&app.store, &session).await?;
    let world = app.game.world(world_id)?;
    world.remove_member(&app.store, owner.id, user_id).await?;
    Ok(Redirect::to(&format!("/world/{world_id}")))
}

async fn create_player_character(
    State(app): State<App>,
    session: Session,
    Path(world_id): Path<i64>,
) -> Result<Redirect, WebError> {
    let user = session_user(&app.store, &session).await?;
    if !app.create_character_button {
        return Err(WebError::forbidden(
            "creating extra characters is not enabled (`[testing] create_character_button`)",
        ));
    }
    app.store.create_player_character(user.id, world_id).await?;
    Ok(Redirect::to(&format!("/world/{world_id}")))
}

/// Whoever opened an invitation link, who need not be signed in.
async fn viewer_of_invitation(
    app: &App,
    session: &Session,
) -> Result<Option<crate::store::User>, WebError> {
    Ok(match session.get::<i64>(USER_ID).await? {
        Some(id) => app.store.user(id).await?,
        None => None,
    })
}

async fn invitation_page(
    State(app): State<App>,
    session: Session,
    Path(token): Path<String>,
) -> Result<Html<String>, WebError> {
    let user = viewer_of_invitation(&app, &session).await?;
    let status = app
        .store
        .invitation_status(&token, user.as_ref().map(|user| user.id))
        .await?;
    Ok(Html(render_page(
        "Cairnworld invitation",
        true,
        move || view! { <InvitationPage token status user/> },
    )))
}

/// Whether the invitation works for the viewer, which an open invitation page reads again when game data changes.
async fn invitation_status_json(
    State(app): State<App>,
    session: Session,
    Path(token): Path<String>,
) -> Result<impl IntoResponse, WebError> {
    let user = viewer_of_invitation(&app, &session).await?;
    Ok(Json(
        app.store
            .invitation_status(&token, user.map(|user| user.id))
            .await?,
    ))
}

/// An invitation page that is showing a working invitation hears when game data changes. Holding the link is the
/// access, as for the page itself. A page opened just before its link was revoked still connects, to read that the
/// link is gone as every page does when its socket opens; a link that is gone has nothing to follow, so the
/// socket ends at once.
async fn invitation_changes_socket(
    State(app): State<App>,
    session: Session,
    Path(token): Path<String>,
    websocket: WebSocketUpgrade,
) -> Result<axum::response::Response, WebError> {
    let user = viewer_of_invitation(&app, &session).await?;
    let status = app
        .store
        .invitation_status(&token, user.map(|user| user.id))
        .await?;
    if status == cairnworld::world_page::InvitationStatus::Gone {
        return Ok(websocket.on_upgrade(|_| async {}));
    }
    let stream = app.game.open_stream();
    Ok(websocket.on_upgrade(move |socket| changes_connection(socket, stream, app.store, None)))
}

async fn accept_invitation(
    State(app): State<App>,
    session: Session,
    Path(token): Path<String>,
) -> Result<Redirect, WebError> {
    let user = session_user(&app.store, &session).await?;
    let member = app.store.accept_invitation(&user, &token).await?;
    Ok(Redirect::to(&format!("/world/{}", member.world_id)))
}

/// The game page is the real page at once, whether or not the model has loaded: the chat says the game is starting
/// until the socket reports it can act.
async fn game_page(
    State(app): State<App>,
    session: Session,
    Path((world_id, character_id)): Path<(i64, i64)>,
) -> Result<Html<String>, WebError> {
    let member = active_player_character(&app.store, &session, world_id, character_id).await?;
    let history = app.store.player_chat(&member).await?;
    let developer_mode = app
        .store
        .world(world_id)
        .await?
        .with_context(|| format!("active membership references missing world {world_id}"))?
        .developer_mode;
    Ok(Html(render_page(
        "Cairnworld",
        true,
        move || view! { <GamePage world_id=member.world_id character_id=member.character_id history=history developer_mode/> },
    )))
}

async fn game_socket(
    State(app): State<App>,
    session: Session,
    Path((world_id, character_id)): Path<(i64, i64)>,
    Query(cursor): Query<ChatCursor>,
    websocket: WebSocketUpgrade,
) -> Result<axum::response::Response, WebError> {
    let member = active_player_character(&app.store, &session, world_id, character_id).await?;
    tracing::info!(
        world_id,
        user_id = member.user_id,
        "player chat websocket requested"
    );
    let stream = app.game.open_stream();
    let game_load = app.game.clone();
    Ok(websocket.on_upgrade(move |mut socket| async move {
        let mut stream = stream;
        let Some(game) = game_when_ready(&mut socket, &game_load, &mut stream).await else {
            return;
        };
        play(socket, game, stream, member, cursor.after_message_id).await
    }))
}

/// The game once its model is loaded. While it loads the page is already open: it is told the game is starting
/// and the connection waits. `None` ends the connection, after telling the player why: the model failed to load,
/// or the server is stopping.
async fn game_when_ready(
    socket: &mut WebSocket,
    game_load: &GameLoad,
    stream: &mut OpenStream,
) -> Option<Arc<Game<MistralRsBackend>>> {
    let mut starting = false;
    let availability = loop {
        match game_load.availability().await {
            GameAvailability::Loading if !starting => {
                starting = true;
                let event = ServerEvent::Activity {
                    activity: ChatActivity::StartingGame,
                };
                send_event(socket, &event).await.ok()?;
            }
            GameAvailability::Loading => {
                tokio::select! {
                    _ = game_load.wait_until_ready() => {}
                    _ = stream.stopped() => {
                        let _ = send_event(socket, &ServerEvent::Stopping).await;
                        return None;
                    }
                }
            }
            ready_or_failed => break ready_or_failed,
        }
    };
    match availability {
        GameAvailability::Ready(game) => Some(game),
        GameAvailability::Failed(message) => {
            let _ = send_event(socket, &ServerEvent::Error { message }).await;
            None
        }
        GameAvailability::Loading => unreachable!("the loop above only leaves once not loading"),
    }
}

#[derive(Deserialize)]
struct ChatCursor {
    after_message_id: Option<i64>,
}

async fn active_player_character(
    store: &Store,
    session: &Session,
    world_id: i64,
    character_id: i64,
) -> std::result::Result<PlayerAgent, WebError> {
    let user_id = session_user(store, session).await?.id;
    store
        .active_player_character(user_id, world_id, character_id)
        .await
        .map_err(WebError::from)?
        .ok_or_else(|| {
            WebError::forbidden(format!(
                "user {user_id} has no active access to character {character_id} in world {world_id}"
            ))
        })
}

async fn session_user(
    store: &Store,
    session: &Session,
) -> std::result::Result<crate::store::User, WebError> {
    let user_id = session
        .get::<i64>(USER_ID)
        .await
        .context("loading browser session")
        .map_err(WebError::from)?
        .ok_or_else(|| WebError::unauthenticated("sign in before opening a world"))?;
    store
        .user(user_id)
        .await
        .map_err(WebError::from)?
        .ok_or_else(|| {
            WebError::unauthenticated(format!("browser session references missing user {user_id}"))
        })
}

async fn play<B: Backend + Send + Sync + 'static>(
    socket: WebSocket,
    game: Arc<Game<B>>,
    stream: OpenStream,
    member: PlayerAgent,
    after_message_id: Option<i64>,
) {
    if let Err(error) = play_connection(socket, game, stream, member, after_message_id).await
        && error.downcast_ref::<AwayDisconnect>().is_none()
    {
        tracing::error!(error = %format!("{error:#}"), "player chat websocket ended with an error");
    }
}

/// The player's connection ends because they missed too many response deadlines.
#[derive(Debug)]
struct AwayDisconnect;

impl std::fmt::Display for AwayDisconnect {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("player disconnected for being away")
    }
}

impl std::error::Error for AwayDisconnect {}

async fn play_connection<B: Backend + Send + Sync + 'static>(
    mut socket: WebSocket,
    game: Arc<Game<B>>,
    stream: OpenStream,
    member: PlayerAgent,
    after_message_id: Option<i64>,
) -> Result<()> {
    tracing::info!(
        world_id = member.world_id,
        user_id = member.user_id,
        "player chat websocket connected"
    );
    // A connection is registered after authentication and deregistered on
    // every exit including error/ban/logout or transport error (design.md's
    // Membership and presence). The whole remaining body runs inside this
    // block so every one of its early `return`/`?` exits still reaches the
    // single disconnect call below - matching agent.rs's Agent turnGuard
    // pattern for a guaranteed exit action without async work in Drop.
    let connection_id = game.connect(&member).await?;
    let result = play_connected(&mut socket, &game, stream, &member, after_message_id).await;
    game.disconnect(&member, connection_id)
        .await
        .context("releasing player chat connection")?;
    result
}

async fn play_connected<B: Backend + Send + Sync + 'static>(
    socket: &mut WebSocket,
    game: &Arc<Game<B>>,
    stream: OpenStream,
    member: &PlayerAgent,
    after_message_id: Option<i64>,
) -> Result<()> {
    match PlaySession::open(socket, game, stream, member, after_message_id).await? {
        Some(session) => session.run().await,
        None => Ok(()),
    }
}

/// One browser's live view of a player's chat: the socket, what it has been
/// shown, and the turn it submitted, if one is running.
struct PlaySession<'a, B> {
    socket: &'a mut WebSocket,
    game: &'a Arc<Game<B>>,
    member: &'a PlayerAgent,
    stream: OpenStream,
    broadcasts: tokio::sync::broadcast::Receiver<crate::world::ChatChange>,
    hands_changed: watch::Receiver<u64>,
    /// The newest chat entry already sent.
    cursor: Option<i64>,
    /// Where the result of the turn this connection submitted will arrive,
    /// awaited alongside the socket so a control event (Interrupt) is read while
    /// the turn runs. The world's worker owns the turn: closing this connection
    /// drops only the wait.
    turn: Option<tokio::sync::oneshot::Receiver<Result<crate::llm::Response>>>,
    shown_hand: bool,
}

/// Players can enter a world that is still being created; nothing starts until
/// it is ready.
async fn wait_for_world<B: Backend + Send + Sync + 'static>(
    socket: &mut WebSocket,
    game: &Arc<Game<B>>,
    world_id: i64,
) -> Result<()> {
    while !game.world_is_ready(world_id).await? {
        send_event(
            socket,
            &ServerEvent::Activity {
                activity: ChatActivity::WorldBeingCreated,
            },
        )
        .await?;
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    Ok(())
}

/// What woke a session.
enum Wake {
    Stopped,
    Browser(Option<Result<WebSocketMessage, axum::Error>>),
    TurnFinished(Result<Result<crate::llm::Response>, tokio::sync::oneshot::error::RecvError>),
    HandsChanged(Result<(), watch::error::RecvError>),
    Broadcast(Result<crate::world::ChatChange, tokio::sync::broadcast::error::RecvError>),
}

impl<'a, B: Backend + Send + Sync + 'static> PlaySession<'a, B> {
    /// Bring the browser up to date and ready for input. A failure the player
    /// should read ends the connection after the browser is told, not as an
    /// error of the connection itself.
    async fn open(
        socket: &'a mut WebSocket,
        game: &'a Arc<Game<B>>,
        stream: OpenStream,
        member: &'a PlayerAgent,
        after_message_id: Option<i64>,
    ) -> Result<Option<Self>> {
        let broadcasts = match game.subscribe(member).await {
            Ok(broadcasts) => broadcasts,
            Err(error) => return Self::refuse(socket, error).await,
        };
        wait_for_world(socket, game, member.world_id).await?;
        match game.opening_complete(member).await {
            Ok(true) => {}
            Ok(false) => {
                send_event(
                    socket,
                    &ServerEvent::Activity {
                        activity: ChatActivity::PreparingOpening,
                    },
                )
                .await?
            }
            Err(error) => return Self::refuse(socket, error).await,
        }
        if let Err(error) = ensure_opening(game, member.clone()).await {
            return Self::refuse(socket, error).await;
        }
        Self::start(socket, game, stream, member, broadcasts, after_message_id)
            .await
            .map(Some)
    }

    /// Send the stored chat the browser has not seen, and tell it the player
    /// may act.
    async fn start(
        socket: &'a mut WebSocket,
        game: &'a Arc<Game<B>>,
        stream: OpenStream,
        member: &'a PlayerAgent,
        broadcasts: tokio::sync::broadcast::Receiver<crate::world::ChatChange>,
        after_message_id: Option<i64>,
    ) -> Result<Self> {
        let cursor = send_new_entries(socket, game, member, after_message_id).await?;
        send_event(socket, &ServerEvent::CanAct { value: true }).await?;
        tracing::info!(
            world_id = member.world_id,
            user_id = member.user_id,
            "player chat is ready for input"
        );
        let shown_hand = game.hand_raised(member).await?;
        send_event(
            socket,
            &ServerEvent::Control {
                hand_raised: shown_hand,
            },
        )
        .await?;
        Ok(Self {
            hands_changed: game.hands_changed(member)?,
            socket,
            game,
            member,
            stream,
            broadcasts,
            cursor,
            turn: None,
            shown_hand,
        })
    }

    async fn refuse(socket: &mut WebSocket, error: anyhow::Error) -> Result<Option<Self>> {
        send_event(
            socket,
            &ServerEvent::Error {
                message: format!("{error:#}"),
            },
        )
        .await?;
        Ok(None)
    }

    async fn run(mut self) -> Result<()> {
        loop {
            match self.next_wake().await {
                Wake::Stopped => return self.send(ServerEvent::Stopping).await,
                Wake::Browser(None) => return Ok(()),
                Wake::Browser(Some(message)) => {
                    let message = message.context("receiving browser websocket message")?;
                    self.on_browser_message(message).await?;
                }
                Wake::TurnFinished(result) => self.on_turn_finished(result).await?,
                Wake::HandsChanged(Err(_)) => return Ok(()),
                Wake::HandsChanged(Ok(())) => self.on_hands_changed().await?,
                Wake::Broadcast(change) => {
                    if self.on_broadcast(change).await?.is_break() {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn next_wake(&mut self) -> Wake {
        tokio::select! {
            // Checked between messages: a turn this connection already
            // submitted finishes and is sent before the stop is noticed. An
            // accepted turn never depends on this connection staying open.
            _ = self.stream.stopped() => Wake::Stopped,
            incoming = self.socket.recv() => Wake::Browser(incoming),
            result = async { self.turn.as_mut().expect("guarded by the branch condition").await }, if self.turn.is_some() => {
                Wake::TurnFinished(result)
            }
            changed = self.hands_changed.changed() => Wake::HandsChanged(changed),
            change = self.broadcasts.recv() => Wake::Broadcast(change),
        }
    }

    async fn send(&mut self, event: ServerEvent) -> Result<()> {
        send_event(self.socket, &event).await
    }

    async fn send_error(&mut self, message: impl Into<String>) -> Result<()> {
        self.send(ServerEvent::Error {
            message: message.into(),
        })
        .await
    }

    async fn on_browser_message(&mut self, message: WebSocketMessage) -> Result<()> {
        let WebSocketMessage::Text(text) = message else {
            return Ok(());
        };
        let event = match serde_json::from_str(&text) {
            Ok(event) => event,
            Err(error) => {
                return self
                    .send_error(format!("invalid browser chat message: {error}"))
                    .await;
            }
        };
        match event {
            ClientEvent::Interrupt => match self.game.interrupt(self.member).await {
                Ok(()) => Ok(()),
                Err(error) => self.send_error(format!("{error:#}")).await,
            },
            ClientEvent::NeverMind => match self.game.never_mind(self.member) {
                Ok(()) => Ok(()),
                Err(error) => self.send_error(format!("{error:#}")).await,
            },
            ClientEvent::Message { text } => self.submit_message(&text).await,
        }
    }

    async fn submit_message(&mut self, text: &str) -> Result<()> {
        if self.turn.is_some() {
            return self
                .send_error("wait for the current reply before sending another message")
                .await;
        }
        if text.trim().is_empty() {
            return self
                .send_error("browser chat message cannot be empty")
                .await;
        }
        match self
            .game
            .queue_player_message(self.member.clone(), text)
            .await
        {
            Ok(receiver) => {
                self.turn = Some(receiver);
                self.send(ServerEvent::Activity {
                    activity: ChatActivity::Responding,
                })
                .await?;
                self.send(ServerEvent::CanAct { value: false }).await
            }
            Err(error) => {
                self.send_error(format!("{error:#}")).await?;
                self.send(ServerEvent::CanAct { value: true }).await
            }
        }
    }

    async fn on_turn_finished(
        &mut self,
        result: Result<Result<crate::llm::Response>, tokio::sync::oneshot::error::RecvError>,
    ) -> Result<()> {
        self.turn = None;
        let result = result.context("world stopped processing player message")?;
        self.cursor = send_ready_broadcasts(
            self.socket,
            self.game,
            self.member,
            &mut self.broadcasts,
            self.cursor,
        )
        .await?;
        if let Err(error) = result {
            // A recorded failure was just delivered from storage with the
            // turn's entries; anything else (a refused request) was not.
            let delivered = match error.downcast_ref::<crate::game::FailedTurn>() {
                Some(failed) => self
                    .game
                    .player_chat_error(self.member, failed.chat_turn_id)
                    .await?
                    .is_some(),
                None => false,
            };
            if !delivered {
                self.send_error(format!("{error:#}")).await?;
            }
        }
        self.send(ServerEvent::CanAct { value: true }).await
    }

    async fn on_hands_changed(&mut self) -> Result<()> {
        let raised = self.game.hand_raised(self.member).await?;
        if raised != self.shown_hand {
            self.shown_hand = raised;
            self.send(ServerEvent::Control {
                hand_raised: raised,
            })
            .await?;
        }
        Ok(())
    }

    /// Break when the connection is over.
    async fn on_broadcast(
        &mut self,
        change: Result<crate::world::ChatChange, tokio::sync::broadcast::error::RecvError>,
    ) -> Result<std::ops::ControlFlow<()>> {
        use tokio::sync::broadcast::error::RecvError;
        match change {
            Ok(crate::world::ChatChange::Away { character_id })
                if character_id == self.member.character_id =>
            {
                self.send(ServerEvent::Away).await?;
                Err(AwayDisconnect.into())
            }
            Ok(change) => {
                send_chat_failure(self.socket, self.game, self.member, change, self.cursor).await?;
                self.cursor = send_ready_broadcasts(
                    self.socket,
                    self.game,
                    self.member,
                    &mut self.broadcasts,
                    self.cursor,
                )
                .await?;
                Ok(std::ops::ControlFlow::Continue(()))
            }
            Err(RecvError::Lagged(skipped)) => {
                self.cursor =
                    send_new_entries(self.socket, self.game, self.member, self.cursor).await?;
                self.send_error(format!(
                    "{skipped} live notifications were missed; stored chat has been recovered, but error notifications may have been missed."
                ))
                .await?;
                Ok(std::ops::ControlFlow::Continue(()))
            }
            Err(RecvError::Closed) => Ok(std::ops::ControlFlow::Break(())),
        }
    }
}

/// Forwards every stored chat entry after `cursor` as a real `ServerEvent::Entry`
/// (its durable id and inspection chat turn id included, unlike a raw broadcast
/// string), and returns the new cursor. Reuses the same query SSR and page
/// reconnect use, so a live turn is inspectable immediately, not only after a
/// reload re-resolves it.
async fn send_new_entries<B: Backend + Send + Sync + 'static>(
    socket: &mut WebSocket,
    game: &Arc<Game<B>>,
    member: &PlayerAgent,
    cursor: Option<i64>,
) -> Result<Option<i64>> {
    let mut cursor = cursor;
    for entry in player_chat_entries(game.player_chat_after(member, cursor).await?) {
        cursor = entry.id;
        send_event(
            socket,
            &ServerEvent::Entry {
                role: entry.role,
                text: entry.text,
                speaker: entry.speaker,
                mine: entry.mine,
                whispered: entry.whispered,
                id: entry.id,
                chat_turn_id: entry.chat_turn_id,
            },
        )
        .await?;
    }
    Ok(cursor)
}

/// Wait for the one stored opening turn, if this blank Adventurer has not
/// already received it. A reconnect is only a viewer and never creates a
/// second game event.
async fn ensure_opening<B>(game: &Arc<Game<B>>, member: PlayerAgent) -> Result<()>
where
    B: Backend + Send + Sync + 'static,
{
    tracing::info!(
        world_id = member.world_id,
        user_id = member.user_id,
        "waiting for server-owned player agent opening turn"
    );
    game.wait_for_opening(member).await
}

async fn send_ready_broadcasts<B: Backend + Send + Sync + 'static>(
    socket: &mut WebSocket,
    game: &Arc<Game<B>>,
    member: &PlayerAgent,
    broadcasts: &mut tokio::sync::broadcast::Receiver<crate::world::ChatChange>,
    cursor: Option<i64>,
) -> Result<Option<i64>> {
    let mut missed = 0;
    loop {
        match broadcasts.try_recv() {
            Ok(crate::world::ChatChange::Away { character_id })
                if character_id == member.character_id =>
            {
                send_event(socket, &ServerEvent::Away).await?;
                return Err(AwayDisconnect.into());
            }
            Ok(change) => {
                send_chat_failure(socket, game, member, change, cursor).await?;
            }
            Err(
                tokio::sync::broadcast::error::TryRecvError::Empty
                | tokio::sync::broadcast::error::TryRecvError::Closed,
            ) => break,
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                missed += skipped;
            }
        }
    }
    let cursor = send_new_entries(socket, game, member, cursor).await?;
    if missed > 0 {
        send_event(socket, &ServerEvent::Error {
            message: format!("{missed} live notifications were missed; stored chat has been recovered, but error notifications may have been missed."),
        }).await?;
    }
    Ok(cursor)
}

/// Show a failed chat turn's stored error entry. One whose trigger is newer than
/// `cursor` is left for the caller's `send_new_entries`; sending it here too
/// would show it twice.
async fn send_chat_failure<B: Backend + Send + Sync + 'static>(
    socket: &mut WebSocket,
    game: &Arc<Game<B>>,
    member: &PlayerAgent,
    change: crate::world::ChatChange,
    cursor: Option<i64>,
) -> Result<()> {
    if let crate::world::ChatChange::Failed { chat_turn_id } = change
        && let Some(entry) = game.player_chat_error(member, chat_turn_id).await?
        && entry.id <= cursor.unwrap_or_default()
    {
        send_event(
            socket,
            &ServerEvent::Error {
                message: entry.text,
            },
        )
        .await?;
    }
    Ok(())
}

async fn send_event(socket: &mut WebSocket, event: &ServerEvent) -> Result<()> {
    if let ServerEvent::Error { message } = event {
        tracing::error!(error = message, "reporting player chat failure to browser");
    }
    let event = serde_json::to_string(event).context("encoding browser websocket event")?;
    socket
        .send(WebSocketMessage::Text(event.into()))
        .await
        .context("sending browser websocket event")
}

#[component]
fn Page(title: &'static str, hydrate: bool, children: Children) -> impl IntoView {
    let hydration = hydrate.then(hydration_options);
    view! {
        <html lang="en" data-theme="forest">
            <head>
                <meta charset="utf-8"/>
                <meta name="viewport" content="width=device-width, initial-scale=1"/>
                <title>{title}</title>
                <link rel="stylesheet" href="/pkg/cairnworld.css"/>
                {move || hydration.clone().map(|options| view! { <HydrationScripts options islands=true/> })}
            </head>
            <body>
                {move || hydrate.then(|| view! {
                    <noscript>
                        <p class="alert alert-error m-4">
                            "Cairnworld's live chat requires JavaScript. Enable it and reload this page."
                        </p>
                    </noscript>
                })}
                {children()}
            </body>
        </html>
    }
}

fn hydration_options() -> LeptosOptions {
    LeptosOptions::builder()
        .output_name("cairnworld")
        .site_root("target/site")
        .site_pkg_dir("pkg")
        .build()
}

fn render_page<IV: IntoView + 'static>(
    title: &'static str,
    hydrate: bool,
    content: impl FnOnce() -> IV + Send + 'static,
) -> String {
    let owner = Owner::new_root(Some(Arc::new(SsrSharedContext::new())));
    let content = owner.with(|| view! { <Page title hydrate>{content()}</Page> }.to_html());
    format!("<!doctype html>{}", content)
}

#[component]
fn Landing(user: Option<crate::store::User>, worlds: Vec<World>) -> impl IntoView {
    let account = user.map(|user| user.display_name);
    view! {
        <main class="min-h-dvh bg-base-200 px-4 py-8 sm:px-8 lg:px-12">
            <section class="hero mx-auto max-w-6xl overflow-hidden rounded-box bg-base-100 shadow-2xl">
                <div class="hero-content grid gap-8 p-0 lg:grid-cols-2">
                    <img class="h-full min-h-64 w-full object-cover" src="/media/banner.png" alt="Cairnworld adventurers"/>
                    <div class="p-6 sm:p-10">
                        <h1 class="text-4xl font-bold sm:text-5xl">"Cairnworld"</h1>
                        <p class="py-5 text-lg text-base-content/80">"A small shared RPG world, played by chatting."</p>
            {match account {
                Some(name) => view! {
                    <p class="mb-5">{format!("Signed in as {name}.")}</p>
                    <form class="join mb-5" action="/profile" method="post">
                        <input class="input join-item w-full" name="display_name" value=name.clone() aria-label="Display name"/>
                        <button class="btn join-item" type="submit">"Save name"</button>
                    </form>
                    <form class="mb-5" action="/worlds/generate" method="post">
                        <textarea class="textarea textarea-bordered w-full" name="seed" rows="3" placeholder="Optional seed prompt for a new world" aria-label="Seed prompt"></textarea>
                        <button class="btn btn-primary mt-2" type="submit">"Create world"</button>
                    </form>
                    <form class="mb-5" action="/worlds" method="post"><button class="btn" type="submit">"Create Bread Thief world"</button></form>
                    <LandingWorlds worlds=world_links(worlds)/>
                    <form action="/logout" method="post"><button class="btn btn-ghost btn-sm" type="submit">"Log out"</button></form>
                }.into_any(),
                None => view! { <a class="btn btn-primary" href="/auth/google">"Log in with Google"</a> }.into_any(),
            }}
                    </div>
                </div>
            </section>
        </main>
    }
}

/// A world's page: the frame around what `WorldPageLive` keeps up to date, the generation progress while the world is
/// being made, and the developer pane when the world has Developer Mode on.
#[component]
fn WorldDetail(
    page: cairnworld::world_page::WorldPage,
    /// Where the world has got; shown to every member while it is being made.
    progress: crate::inspection::GenerationProgress,
) -> impl IntoView {
    let world_id = page.id;
    let making = !page.ready && page.failure.is_none();
    let developer_mode = page.developer_mode;
    view! {
        <main class="flex min-h-dvh flex-wrap items-start justify-center gap-4 bg-base-200 p-4 sm:p-8 lg:flex-nowrap">
            <section class="card w-full min-w-0 max-w-5xl bg-base-100 shadow-xl"><div class="card-body gap-6">
                <WorldPageLive page>
                    {making.then(|| view! { <GenerationProgressPanel world_id progress=library_progress(progress)/> })}
                </WorldPageLive>
            </div></section>
            // The island element itself takes no box, so the panel it shows is the flex item.
            <div class="contents [&>leptos-island]:contents"><WorldInspector world_id developer_mode/></div>
        </main>
    }
}

#[component]
fn InvitationPage(
    token: String,
    status: cairnworld::world_page::InvitationStatus,
    user: Option<crate::store::User>,
) -> impl IntoView {
    let user_name = user.map(|user| user.display_name);
    view! { <main class="min-h-dvh bg-base-200 p-4 sm:p-8"><section class="card mx-auto max-w-xl bg-base-100 shadow-xl"><div class="card-body">
        <h1 class="card-title text-3xl">"Cairnworld invitation"</h1>
        <InvitationLive token status user_name/>
    </div></section></main> }
}

#[component]
fn GamePage(
    world_id: i64,
    character_id: i64,
    history: Vec<PlayerChatEntry>,
    #[prop(default = false)] developer_mode: bool,
) -> impl IntoView {
    let after_message_id = history.last().map(|entry| entry.id);
    let history = player_chat_entries(history);
    view! {
        <PlayerChat world_id character_id after_message_id developer_mode>
            <ChatTranscript history developer_mode/>
        </PlayerChat>
    }
}

fn player_chat_entries(history: Vec<PlayerChatEntry>) -> Vec<ChatEntry> {
    history
        .into_iter()
        .map(|entry| ChatEntry {
            role: match entry.role {
                crate::llm::Role::User => ChatRole::User,
                crate::llm::Role::Assistant => ChatRole::Assistant,
                crate::llm::Role::Narration => ChatRole::Narration,
                crate::llm::Role::Speech => ChatRole::Speech,
                crate::llm::Role::System => ChatRole::Notice,
                crate::llm::Role::Tool => {
                    unreachable!("player chat entries are messages or system errors")
                }
            },
            text: entry.text,
            speaker: entry.speaker,
            mine: entry.mine,
            whispered: entry.whispered,
            id: Some(entry.id),
            chat_turn_id: entry.chat_turn_id,
        })
        .collect()
}

struct WebError {
    status: StatusCode,
    error: anyhow::Error,
}

impl WebError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            error: anyhow::anyhow!(message.into()),
        }
    }

    fn unauthenticated(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            error: anyhow::anyhow!(message.into()),
        }
    }

    fn forbidden(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            error: anyhow::anyhow!(message.into()),
        }
    }
}

impl<E> From<E> for WebError
where
    E: Into<anyhow::Error>,
{
    fn from(error: E) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error: error.into(),
        }
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> axum::response::Response {
        tracing::error!(status = %self.status, error = %format!("{:#}", self.error), "web request failed");
        (self.status, format!("{:#}", self.error)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Node script run for a browser check. Its temporary files (Chrome's
    /// profile) go under the project's scratch directory, not the system's.
    fn node_command(script: &str) -> tokio::process::Command {
        let scratch = crate::store::test_scratch_dir().join("browser-tests");
        std::fs::create_dir_all(&scratch).unwrap();
        let mut command = tokio::process::Command::new("node");
        command
            .arg(script)
            .env("TMPDIR", &scratch)
            .env("TEMP", &scratch)
            .env("TMP", &scratch)
            .kill_on_drop(true);
        command
    }

    /// A world whose graph is wider than the inspector pane: one chat with `children` made one after another, so the
    /// lines to them are all open at once. For check_chat_graph_wide.cjs. Returns the world and its chats, root first.
    async fn wide_graph_world(
        store: &Store,
        owner: &crate::store::User,
        scenario: &Scenario,
        game_load: &GameLoad,
        children: usize,
    ) -> (i64, Vec<i64>) {
        let world_id = store
            .install_scenario(owner, scenario)
            .await
            .unwrap()
            .world_id;
        crate::world::World::install(&game_load.worlds, world_id);
        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();
        let root = crate::store::add_test_chat(store, world_id, "wide root", &[]).await;
        let mut chats = vec![root];
        for number in 0..children {
            chats.push(
                crate::store::add_test_chat(
                    store,
                    world_id,
                    &format!("wide child {number}"),
                    &[(root, 0)],
                )
                .await,
            );
        }
        (world_id, chats)
    }

    /// Starts the Chrome the browser checks share (scripts/browser_server.cjs), which closes when the returned
    /// process's input is closed. Returns it with the address checks connect to.
    async fn shared_browser() -> (tokio::process::Child, String) {
        use tokio::io::AsyncBufReadExt;
        let mut server = node_command("scripts/browser_server.cjs")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let output = tokio::io::BufReader::new(server.stdout.take().unwrap());
        let address = output
            .lines()
            .next_line()
            .await
            .unwrap()
            .expect("the shared browser printed no address");
        (server, address)
    }

    /// Runs the browser checks of `scripts` in order; the first that fails ends the list with its output. Naming
    /// scripts in CAIRNWORLD_BROWSER_ONLY (comma separated) runs just those.
    async fn run_browser_scripts(scripts: &[&str], fixture: &str) -> Result<(), String> {
        let only = std::env::var("CAIRNWORLD_BROWSER_ONLY").ok();
        for &script in scripts.iter().filter(|script| {
            only.as_ref()
                .is_none_or(|only| only.split(',').any(|name| name == **script))
        }) {
            let started = std::time::Instant::now();
            let output = node_command(&format!("scripts/{script}"))
                .env("CAIRNWORLD_BROWSER_FIXTURE", fixture)
                .output()
                .await
                .unwrap();
            println!(
                "{script}: {} in {:.1}s",
                output.status,
                started.elapsed().as_secs_f32()
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            if ["check_presence_chat.cjs", "check_chat_graph_scale.cjs"].contains(&script) {
                println!("{stdout}");
            }
            if !output.status.success() {
                return Err(format!(
                    "{script}: {stdout}\n{}",
                    String::from_utf8_lossy(&output.stderr)
                ));
            }
        }
        Ok(())
    }

    /// The hydration check once for each way a page can fail, with that failure injected.
    async fn injected_browser_errors(fixture: &str) -> Vec<(&'static str, std::process::Output)> {
        let run = |kind: &'static str| async move {
            let output = node_command("scripts/check_hydration.cjs")
                .env("CAIRNWORLD_BROWSER_FIXTURE", fixture)
                .env("CAIRNWORLD_INJECT_BROWSER_ERROR", kind)
                .output()
                .await
                .unwrap();
            (kind, output)
        };
        let (exception, console, resource) =
            tokio::join!(run("exception"), run("console"), run("resource"));
        vec![exception, console, resource]
    }

    /// Very long histories, only when CAIRNWORLD_GRAPH_SCALE_CHATS says how long, with a baseline to compare it with:
    /// for check_chat_graph_scale.cjs, which scrolls, jumps and makes chats in a browser at both sizes.
    async fn scale_histories(
        store: &Store,
        owner: &crate::store::User,
        scenario: &Scenario,
        game_load: &GameLoad,
    ) -> serde_json::Value {
        let Some(chats) = std::env::var("CAIRNWORLD_GRAPH_SCALE_CHATS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
        else {
            return serde_json::Value::Null;
        };
        let mut histories = Vec::new();
        for size in [10_000, chats] {
            histories.push(scale_history(store, owner, scenario, game_load, size).await);
        }
        histories.into()
    }

    /// A world with a history of `chats` GM chats, interleaved with as many of another world, for
    /// check_chat_graph_scale.cjs.
    async fn scale_history(
        store: &Store,
        owner: &crate::store::User,
        scenario: &Scenario,
        game_load: &GameLoad,
        chats: usize,
    ) -> serde_json::Value {
        let mut worlds = Vec::new();
        for _ in 0..2 {
            let installed = store.install_scenario(owner, scenario).await.unwrap();
            crate::world::World::install(&game_load.worlds, installed.world_id);
            worlds.push(installed);
        }
        let world = &worlds[0];
        let world_id = world.world_id;
        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();
        let camp = store
            .character_interaction_group_id(world.member.character_id)
            .await
            .unwrap();
        let [stays, moves]: [i64; 2] = store
            .interaction_group_npc_ids(camp)
            .await
            .unwrap()
            .try_into()
            .expect("the hut has two NPCs");
        store
            .split_interaction_group_for_test(camp, None, vec![stays], ("Camp", "Trail"))
            .await
            .unwrap();
        let trail = store.character_interaction_group_id(stays).await.unwrap();
        let mut history = crate::store::graph_acceptance::History::new();
        history
            .grow(store, world_id, worlds[1].world_id, chats)
            .await;
        // The generated chats supply the old graph. Only the two groups with characters are still active.
        sqlx::query("UPDATE interaction_group SET retired_at = CURRENT_TIMESTAMP WHERE world_id = ? AND id NOT IN (?, ?)")
            .bind(world_id)
            .bind(camp)
            .bind(trail)
            .execute(&store.pool())
            .await
            .unwrap();
        serde_json::json!({
            "world_id": world_id,
            "count": history.chats.len(),
            "oldest": history.chats[0],
            "middle": history.chats[history.chats.len() / 2],
            "character": moves,
            "groups": [camp, trail],
        })
    }

    async fn move_scale_character(
        store: Store,
        Json((character, [camp, trail])): Json<(i64, [i64; 2])>,
    ) -> Json<i64> {
        let source = store
            .character_interaction_group_id(character)
            .await
            .unwrap();
        let (target, names) = if source == camp {
            (trail, ("Camp", "Trail"))
        } else {
            assert_eq!(source, trail);
            (camp, ("Trail", "Camp"))
        };
        store
            .split_interaction_group_for_test(source, Some(target), vec![character], names)
            .await
            .unwrap();
        let from = store.interaction_group_chat(source).await.unwrap();
        let to = store.interaction_group_chat(target).await.unwrap();
        Json(from.chat_id().max(to.chat_id()))
    }

    /// Browser fixtures use the production page shell, GamePage, generated
    /// island loader, assets, and authorized inspection routes. Only model/chat
    /// events are scripted in Node, so these UI checks need neither GPU nor OAuth.
    #[tokio::test]
    #[ignore = "requires built frontend and Chrome; run npm run test:hydration"]
    async fn browser_checks() {
        use crate::llm::{Content, Message, Response, Role, Sampling, Usage};
        use crate::store::{InferenceInput, InferenceOutcome};
        use std::{collections::VecDeque, sync::Mutex};

        std::fs::create_dir_all("target/browser-tests").unwrap();
        struct ScriptedBackend {
            responses: Arc<Mutex<VecDeque<Response>>>,
            /// The answer to the compaction summary request, given to that
            /// request whenever it arrives rather than in turn, since which of
            /// two waiting requests reaches the backend first is a race.
            summary: Mutex<Option<Response>>,
            requests: Arc<Mutex<Vec<crate::llm::Request>>>,
        }

        impl ScriptedBackend {
            fn new(
                responses: impl IntoIterator<Item = Response>,
            ) -> (Self, Arc<Mutex<Vec<crate::llm::Request>>>) {
                let requests = Arc::new(Mutex::new(Vec::new()));
                (
                    Self {
                        responses: Arc::new(Mutex::new(responses.into_iter().collect())),
                        summary: Mutex::new(None),
                        requests: Arc::clone(&requests),
                    },
                    requests,
                )
            }
        }

        impl crate::llm::Backend for ScriptedBackend {
            async fn complete(
                &self,
                request: crate::llm::Request,
                _on_token: impl FnMut(&str) + Send,
            ) -> Result<Response> {
                let asks_for_a_summary = request.messages.last().is_some_and(|message| {
                    matches!(&message.content, crate::llm::MessageContent::Text(text)
                        if *text == crate::prompts::current().unwrap().compaction.summary_request)
                });
                self.requests.lock().unwrap().push(request);
                if asks_for_a_summary && let Some(summary) = self.summary.lock().unwrap().take() {
                    return Ok(summary);
                }
                self.responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .context("browser fixture received an unexpected inference")
            }
        }

        #[derive(Deserialize)]
        struct BrowserPage {
            history: Vec<ChatEntry>,
            developer_mode: bool,
            world_id: i64,
        }

        async fn render_browser_page(Json(page): Json<BrowserPage>) -> Html<String> {
            let history = page
                .history
                .into_iter()
                .enumerate()
                .map(|(index, entry)| PlayerChatEntry {
                    id: entry.id.unwrap_or(index as i64 + 1),
                    role: match entry.role {
                        ChatRole::User => Role::User,
                        ChatRole::Assistant => Role::Assistant,
                        ChatRole::Narration => Role::Narration,
                        ChatRole::Speech => Role::Speech,
                        ChatRole::Notice => panic!("fixture notices must use the chat event path"),
                    },
                    text: entry.text,
                    speaker: entry.speaker,
                    mine: entry.mine,
                    whispered: entry.whispered,
                    chat_turn_id: entry.chat_turn_id,
                })
                .collect();
            Html(render_page("Cairnworld", true, move || {
                view! {
                    <GamePage world_id=page.world_id character_id=2 history developer_mode=page.developer_mode/>
                }
            }))
        }

        let (app, store, _db, game_load) = test_app_with_game().await;
        let owner = store
            .find_or_create_user("browser@example.test", "Browser owner")
            .await
            .unwrap();
        let scenario = Scenario::hut();
        let installed = store.install_scenario(&owner, &scenario).await.unwrap();
        let world_id = installed.world_id;
        crate::world::World::install(&game_load.worlds, world_id);
        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();
        // A second, separately owned world that starts with Developer Mode
        // off, so check_world_detail.cjs can exercise the real enable flow
        // (the shared world above already has it on for the other checks).
        let modal_world_id = store
            .install_scenario(&owner, &scenario)
            .await
            .unwrap()
            .world_id;
        crate::world::World::install(&game_load.worlds, modal_world_id);
        // A world with a chain of GM chats longer than the graph's window, for check_chat_graph_window.cjs.
        let long_graph_world_id = store
            .install_scenario(&owner, &scenario)
            .await
            .unwrap()
            .world_id;
        crate::world::World::install(&game_load.worlds, long_graph_world_id);
        store
            .set_developer_mode(owner.id, long_graph_world_id, true)
            .await
            .unwrap();
        let mut long_graph_chats: Vec<i64> = Vec::new();
        for number in 0..400 {
            let sources: Vec<(i64, i64)> = long_graph_chats
                .last()
                .map(|&chat| (chat, 0))
                .into_iter()
                .collect();
            long_graph_chats.push(
                crate::store::add_test_chat(
                    &store,
                    long_graph_world_id,
                    &format!("long chain {number}"),
                    &sources,
                )
                .await,
            );
        }
        let mut wide_graphs = Vec::new();
        for lanes in [29, 300] {
            let (world_id, chats) =
                wide_graph_world(&store, &owner, &scenario, &game_load, lanes).await;
            wide_graphs.push(serde_json::json!({ "world_id": world_id, "chats": chats }));
        }
        let scale_graph = scale_histories(&store, &owner, &scenario, &game_load).await;
        // Logged from here: the presence check counts the queries it causes, and building long histories logs
        // hundreds of megabytes that nothing reads.
        tracing_subscriber::fmt()
            .with_env_filter("sqlx::query=debug")
            .with_ansi(false)
            .with_writer(Mutex::new(
                std::fs::File::create("target/browser-tests/presence-sql.log").unwrap(),
            ))
            .try_init()
            .unwrap();
        // A late child of the oldest chat: its edge runs the whole length of the chain, for the check that a long edge
        // shows through a window with neither end in it.
        let long_graph_late = crate::store::add_test_chat(
            &store,
            long_graph_world_id,
            "long late",
            &[(long_graph_chats[0], 0)],
        )
        .await;
        // A second, non-owner active member of the shared world: real
        // membership/access revocation (a live ban) has an owner and a
        // removable target, and only the owner may call set_developer_mode
        // or remove_member, so check_developer_mode.cjs's live revocation
        // checks need a distinct session from `owner`'s.
        let viewer = store
            .find_or_create_user("browser-viewer@example.test", "Browser viewer")
            .await
            .unwrap();
        let invitation = store
            .create_invitation(owner.id, world_id, None)
            .await
            .unwrap();
        store
            .accept_invitation(&viewer, &invitation.token)
            .await
            .unwrap();
        // Belongs to no world, so using up an invitation is possible: check_invitation_page.cjs.
        let joiner = store
            .find_or_create_user("browser-joiner@example.test", "Browser joiner")
            .await
            .unwrap();

        // A real split, so check_developer_mode.cjs can exercise the GM's
        // chat-graph DAG view (D6), not just the trivial one-chat case
        // every other agent still uses.
        let original_interaction_group_id = store
            .character_interaction_group_id(installed.member.character_id)
            .await
            .unwrap();
        let toma_id: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Toma'")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        let mara_id: i64 = sqlx::query_scalar("SELECT id FROM character WHERE name = 'Mara'")
            .fetch_one(&store.pool())
            .await
            .unwrap();
        let gm_history = store
            .interaction_group_chat(original_interaction_group_id)
            .await
            .unwrap();
        let split_trigger = store
            .begin_chat_turn(world_id, "browser inspection split fixture")
            .await
            .unwrap();
        let split_agent_turn = store
            .start_agent_turn(
                Some(split_trigger.id),
                store.chat(gm_history.chat_id()).await.unwrap(),
                None,
                None,
            )
            .await
            .unwrap();
        let split_inference = store
            .start_inference(InferenceInput {
                agent_id: gm_history.agent_id(),
                chat_turn_id: Some(split_trigger.id),
                agent_turn_id: split_agent_turn,
                prompt_parts: &[],
                request: &crate::llm::Request {
                    messages: vec![Message::text(Role::User, "split")],
                    tools: Vec::new(),
                    sampling: Sampling::default(),
                },
                model: "browser-test",
            })
            .await
            .unwrap();
        // The inference finishes, so it does not show as running in every chat that continues this one.
        store
            .finish_chat_inference(
                split_inference,
                gm_history.agent_id(),
                crate::store::InferenceOutcome::Response(crate::llm::Response {
                    content: crate::llm::Content::Text("The group splits.".to_string()),
                    reasoning: String::new(),
                    usage: crate::llm::Usage {
                        input_tokens: 1,
                        output_tokens: 1,
                    },
                }),
                1,
                crate::store::CompactionPolicy {
                    chat_turn_id: Some(split_trigger.id),
                    compact_before_next_input_tokens: usize::MAX,
                    sampling: &Sampling::default(),
                    model: "browser-test",
                    ending_tools: &[],
                },
            )
            .await
            .unwrap();
        let split_executions = store
            .create_tool_executions(split_inference, 1)
            .await
            .unwrap();
        let changes = store
            .resolve_membership_changes(
                split_inference,
                vec![(
                    "split-1".to_string(),
                    split_executions[0],
                    crate::tools::MembershipChange {
                        interaction_group_id: original_interaction_group_id,
                        target_interaction_group_id: None,
                        split: crate::tools::SplitInteractionGroup {
                            character_ids: vec![toma_id],
                            current_name: "player side".into(),
                            target_name: "Toma side".into(),
                            continue_with_character_id: Some(installed.member.character_id),
                        },
                    },
                )],
            )
            .await
            .unwrap();
        store
            .apply_membership_for_test(changes, installed.world_id)
            .await
            .unwrap();
        // This fixture used to construct an inference, tool execution and
        // reply directly in Store. E2 must inspect the records normal play
        // creates, so exercise Game's ordinary player-message loop instead.
        // These responses were captured from one local configured-model run
        // with forced compaction (the GM's opening is now its two narrate
        // calls, one carrying the captured prose). Replaying them keeps this browser test
        // repeatable while request assembly, tool execution, result delivery
        // and recording stay in production code.
        let browser_limits = crate::settings::Limits {
            // The recorded scene narration exceeds this threshold and
            // creates one deferred summary. The short entrance narration and
            // post-tool reply do not, so this fixture is one complete turn rather than a chain
            // of summaries of summaries.
            compact_before_next_input_tokens: 700,
            keep_raw_messages: 1,
            ..Default::default()
        };
        let mut responses: Vec<Response> =
            serde_json::from_str(include_str!("../testdata/real_model_creation_round.json"))
                .unwrap();
        // The captured opening had both NPCs listening. This fixture split
        // Toma into another interaction group, so only Mara answers the opening here.
        responses.pop().expect("the captured Toma response");
        // The third recorded response answered the compaction summary request.
        let summary = responses.remove(2);
        let (backend, captured_requests) = ScriptedBackend::new(responses);
        *backend.summary.lock().unwrap() = Some(summary);
        let chat_responses = Arc::clone(&backend.responses);
        let scheduler = crate::inference::InferenceScheduler::new(backend, browser_limits).unwrap();
        let game = Game::new(
            store.clone(),
            game_load.worlds(),
            scheduler.foreground(),
            browser_limits,
            "browser-test".into(),
            Sampling::default(),
        );
        let creation = store
            .begin_chat_turn(world_id, "browser completed creation")
            .await
            .unwrap();
        store
            .roll_hit_protection(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&installed.member, creation.id, None)
            .await
            .unwrap();
        game.player_message(
            installed.member.clone(),
            "The required rolls are complete. Begin play now.",
        )
        .await
        .unwrap();
        // An NPC may already be responding, so the player's turn is found by what started it.
        let chat_turn = store
            .world_chat_turns(owner.id, world_id, None, 10)
            .await
            .unwrap()
            .into_iter()
            .find(|chat_turn| chat_turn.trigger == "player message")
            .unwrap();
        let nodes = store
            .chat_turn_tree(owner.id, world_id, chat_turn.id)
            .await
            .unwrap();
        let inference_id = nodes[0].inference.id;
        let recorded_request = nodes[0].inference.request.clone();
        assert_eq!(
            recorded_request,
            captured_requests.lock().unwrap()[0],
            "the inspection record must preserve the request Game sent to the model"
        );
        let agent_id = installed.member.agent_id;
        // These viewers exercise the production websocket body with scripted
        // model output, keeping delivery tests independent of model decisions.
        let mut chat_viewers = Vec::new();
        for _ in 0..2 {
            let member = store
                .create_player_character(owner.id, world_id)
                .await
                .unwrap();
            store
                .roll_hit_protection(&member, creation.id, None)
                .await
                .unwrap();
            store
                .roll_attributes(&member, creation.id, None)
                .await
                .unwrap();
            store
                .ready_to_begin(&member, creation.id, None)
                .await
                .unwrap();
            chat_viewers.push(member);
        }
        let chat_store = store.clone();
        let chat_members = chat_viewers.clone();
        let chat_page = move |Path(index): Path<usize>| {
            let store = chat_store.clone();
            let member = chat_members[index].clone();
            async move {
                let history = store.player_chat(&member).await.unwrap();
                Html(render_page("Cairnworld", true, move || {
                    view! {
                        <GamePage world_id character_id=member.character_id history developer_mode=false/>
                    }
                }))
            }
        };
        let chat_game = Arc::clone(&game);
        let stop_chat = game_load.clone();
        let chat_stream_source = game_load.clone();
        let chat_members = chat_viewers.clone();
        let chat_socket = move |Path(index): Path<usize>,
                                Query(cursor): Query<ChatCursor>,
                                socket: WebSocketUpgrade| {
            let game = Arc::clone(&chat_game);
            let member = chat_members[index].clone();
            let stream = chat_stream_source.open_stream();
            async move {
                socket.on_upgrade(move |socket| async move {
                    play(socket, game, stream, member, cursor.after_message_id).await;
                })
            }
        };
        let chat_game = Arc::clone(&game);
        let chat_store = store.clone();
        let actor = installed.member.clone();
        let isolated = chat_viewers[1].clone();
        let chat_action = move |Path(stage): Path<usize>| {
            let game = Arc::clone(&chat_game);
            let store = chat_store.clone();
            let actor = actor.clone();
            let isolated = isolated.clone();
            let responses = Arc::clone(&chat_responses);
            async move {
                use crate::llm::ToolCall;
                let interaction_group = store
                    .character_interaction_group_id(actor.character_id)
                    .await
                    .unwrap();
                // The split and the merge follow a move the GM approves; a regrouping needs one.
                let regrouping = stage == 0 || stage == 3;
                let approval = if regrouping {
                    (
                        "approve_move",
                        serde_json::json!({"action_id": stage + 1, "position": "by the door", "seconds": 10}),
                    )
                } else {
                    (
                        "approve_action",
                        serde_json::json!({"action_id": stage + 1, "seconds": 10}),
                    )
                };
                let mut calls = vec![ToolCall {
                    id: format!("approve-{stage}"),
                    name: approval.0.into(),
                    arguments: approval.1.to_string(),
                }];
                // The NPCs who hear the narration each decide, with nothing to add.
                let mut hearing_npcs = store
                    .interaction_group_npc_ids(interaction_group)
                    .await
                    .unwrap();
                if stage == 0 {
                    let members: Vec<i64> = store
                        .party_presence(actor.character_id)
                        .await
                        .unwrap()
                        .into_iter()
                        .map(|member| member.character_id)
                        .filter(|id| *id != mara_id && *id != isolated.character_id)
                        .collect();
                    let _ = members;
                    // Mara leaves and hears the arrival narrated to where she goes.
                    hearing_npcs.push(mara_id);
                    calls.push(ToolCall {
                        id: "split-chat".into(),
                        name: "split_group".into(),
                        arguments: serde_json::json!({
                            "character_ids": [mara_id, isolated.character_id],
                            "current_group_name": "chat players",
                            "new_group_name": "chat companions"
                        })
                        .to_string(),
                    });
                } else if stage == 3 {
                    let other = store
                        .character_interaction_group_id(isolated.character_id)
                        .await
                        .unwrap();
                    // The interaction group that joins hears the arrival too, with the interaction group it joins.
                    let arriving = hearing_npcs.clone();
                    hearing_npcs.extend(store.interaction_group_npc_ids(other).await.unwrap());
                    hearing_npcs.extend(arriving);
                    let members = store
                        .interaction_group_character_ids(interaction_group)
                        .await
                        .unwrap();
                    calls.push(ToolCall {id: "merge-chat".into(), name: "move_to_group".into(), arguments: serde_json::json!({"character_ids": members, "group_id": other, "current_group_name": "chat", "joined_group_name": "chat reunited"}).to_string()});
                }
                let narration = [
                    "Passive split narration.",
                    "Private one-viewer narration.",
                    "Private four-viewer narration.",
                    "Passive merge departure.",
                ][stage];
                // A regrouping is followed by the arrival, narrated by the GM of the interaction group arrived in.
                let arrival = [
                    Some("Passive split arrival."),
                    None,
                    None,
                    Some("Passive merge narration."),
                ][stage];
                let reply = |content| Response {
                    content,
                    reasoning: String::new(),
                    usage: Usage {
                        input_tokens: 1,
                        output_tokens: 1,
                    },
                };
                responses.lock().unwrap().extend([
                    reply(Content::ToolCalls(vec![if regrouping {
                        ToolCall {
                            id: format!("move-{stage}"),
                            name: "attempt".into(),
                            arguments: r#"{"kind":"move","description":"the room"}"#.into(),
                        }
                    } else {
                        ToolCall {
                            id: format!("look-{stage}"),
                            name: "attempt".into(),
                            arguments: r#"{"kind":"look","description":"the room"}"#.into(),
                        }
                    }])),
                    reply(Content::ToolCalls(calls)),
                    reply(Content::ToolCalls(vec![ToolCall {
                        id: format!("narrate-{stage}"),
                        name: "narrate_group".into(),
                        arguments: serde_json::json!({ "text": narration }).to_string(),
                    }])),
                ]);
                if let Some(arrival) = arrival {
                    responses
                        .lock()
                        .unwrap()
                        .push_back(reply(Content::ToolCalls(vec![ToolCall {
                            id: format!("arrive-{stage}"),
                            name: "narrate_group".into(),
                            arguments: serde_json::json!({ "text": arrival }).to_string(),
                        }])));
                }
                responses
                    .lock()
                    .unwrap()
                    .extend(hearing_npcs.iter().map(|_| {
                        reply(Content::ToolCalls(vec![ToolCall {
                            id: format!("quiet-{stage}"),
                            name: "do_nothing".into(),
                            arguments: "{}".into(),
                        }]))
                    }));
                let (actor_id, isolated_id) = (actor.character_id, isolated.character_id);
                game.player_message(actor, "Look around.").await.unwrap();
                let separated = store
                    .character_interaction_group_id(actor_id)
                    .await
                    .unwrap()
                    != store
                        .character_interaction_group_id(isolated_id)
                        .await
                        .unwrap();
                assert_eq!(
                    separated,
                    stage != 3,
                    "stage {stage}: the scripted split (stage 0) and merge (stage 3) must change who is together"
                );
                // The next stage queues its own responses, so the NPCs' must
                // be used first.
                for _ in 0..400 {
                    let open: i64 = sqlx::query_scalar(
                        "SELECT COUNT(*) FROM npc_response_collection WHERE state IN ('collecting', 'selected', 'executing')",
                    )
                    .fetch_one(&store.pool())
                    .await
                    .unwrap();
                    if open == 0 {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                StatusCode::NO_CONTENT
            }
        };
        // Live update checks drive Store's test-only event hooks one step at
        // a time. Give them their own valid, un-compacted history instead of
        // fabricating a new inference from the action above after its real
        // deferred compaction has changed the chat.
        let live_agent_id = store.create_agent(world_id).await.unwrap();
        let live_chat_turn = store
            .begin_chat_turn(world_id, "browser live inspection fixture")
            .await
            .unwrap();
        let live_message_id = store
            .append_message_with_chat_turn(
                live_agent_id,
                &Message::text(Role::User, "I am ready for a live inspection test."),
                live_chat_turn.id,
            )
            .await
            .unwrap();
        // A chat longer than the pages Developer Mode loads, for the history scroll check.
        let long_agent_id = store.create_agent(world_id).await.unwrap();
        let mut long_message_ids = Vec::new();
        for line in 1..=130 {
            long_message_ids.push(
                store
                    .append_message(
                        long_agent_id,
                        &Message::text(Role::User, format!("history line {line}")),
                    )
                    .await
                    .unwrap(),
            );
        }
        // Drives one live inference's real store writes step by step so a
        // browser check can observe the actual /inspect/events broadcast at
        // each stage (started, mid-stream tokens, completed) without a real
        // model - Store/Game/routes/broadcast are the same production code
        // either way, only what triggers them is a test fixture. Real state
        // per design.md's Live inspection protocol: not a second event
        // transport, just driving the one real one from JS at chosen points.
        #[derive(Deserialize)]
        struct LiveInferenceStep {
            agent_id: i64,
            chat_turn_id: i64,
            #[serde(default)]
            parent_tool_execution_id: Option<i64>,
            #[serde(default)]
            inference_id: Option<i64>,
            #[serde(default)]
            token: Option<String>,
            #[serde(default)]
            offset: Option<usize>,
            #[serde(default)]
            content: Option<String>,
            /// Finish with this failure instead of a reply.
            #[serde(default)]
            error: Option<String>,
        }
        let live_inferences = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        let started_inferences = Arc::clone(&live_inferences);
        let events = game_load.world(world_id).unwrap().events.clone();
        let live_store = store.clone();
        let start_live_inference = move |Json(step): Json<LiveInferenceStep>| {
            let store = live_store.clone();
            let events = events.clone();
            let live_inferences = Arc::clone(&started_inferences);
            async move {
                let prompt_parts = store
                    .live_prompt_parts(store.agent_chat(step.agent_id).await.unwrap())
                    .await
                    .unwrap();
                let request = store
                    .request_for_prompt_parts(step.agent_id, &prompt_parts, Sampling::default())
                    .await
                    .unwrap();
                let agent_turn_id = store
                    .start_agent_turn(
                        Some(step.chat_turn_id),
                        store.agent_chat(step.agent_id).await.unwrap(),
                        step.parent_tool_execution_id,
                        None,
                    )
                    .await
                    .unwrap();
                let inference = crate::context::Inference::start(
                    &store,
                    InferenceInput {
                        agent_id: step.agent_id,
                        chat_turn_id: Some(step.chat_turn_id),
                        agent_turn_id,
                        prompt_parts: &prompt_parts,
                        request: &request,
                        model: "browser-test",
                    },
                    events,
                )
                .await
                .unwrap();
                let id = inference.id;
                live_inferences.lock().await.insert(id, inference);
                Json(id)
            }
        };
        let streaming_inferences = Arc::clone(&live_inferences);
        let token_live_inference = move |Json(step): Json<LiveInferenceStep>| {
            let live_inferences = Arc::clone(&streaming_inferences);
            async move {
                live_inferences
                    .lock()
                    .await
                    .get(&step.inference_id.unwrap())
                    .unwrap()
                    .token(step.offset.unwrap(), &step.token.unwrap());
            }
        };
        let live_store = store.clone();
        let finish_live_inference = move |Json(step): Json<LiveInferenceStep>| {
            let store = live_store.clone();
            let live_inferences = Arc::clone(&live_inferences);
            async move {
                let inference = live_inferences
                    .lock()
                    .await
                    .remove(&step.inference_id.unwrap())
                    .unwrap();
                let outcome = match step.error {
                    Some(error) => InferenceOutcome::Error(error),
                    None => InferenceOutcome::Response(Response {
                        content: Content::Text(
                            step.content.unwrap_or_else(|| "Live reply.".to_string()),
                        ),
                        reasoning: String::new(),
                        usage: Usage {
                            input_tokens: 1,
                            output_tokens: 2,
                        },
                    }),
                };
                inference.finish(&store, outcome, 5).await.unwrap();
            }
        };

        // More than one object page is required to verify that an ordinary
        // browser pagination action preserves the mounted chat draft. These
        // rows are fixture-only current state, inserted after the scripted
        // game path has recorded its evidence so they cannot alter that path.
        let fixture_item_type: i64 =
            sqlx::query_scalar("SELECT id FROM item_type WHERE world_id = ? AND name = 'gear'")
                .bind(world_id)
                .fetch_one(&store.pool())
                .await
                .unwrap();
        let fixture_location: i64 =
            sqlx::query_scalar("SELECT id FROM location WHERE world_id = ? ORDER BY id LIMIT 1")
                .bind(world_id)
                .fetch_one(&store.pool())
                .await
                .unwrap();
        for number in 0..60 {
            let item_id = sqlx::query_scalar::<_, i64>(
                "INSERT INTO item (world_id, item_type_id, name, description) \
                 VALUES (?, ?, ?, '') RETURNING id",
            )
            .bind(world_id)
            .bind(fixture_item_type)
            .bind(format!("pagination fixture item {number}"))
            .fetch_one(&store.pool())
            .await
            .unwrap();
            sqlx::query("INSERT INTO item_location (item_id, location_id) VALUES (?, ?)")
                .bind(item_id)
                .bind(fixture_location)
                .execute(&store.pool())
                .await
                .unwrap();
        }

        // A world that is still being made, for check_generation_progress.cjs.
        let making_world_id = store
            .create_world_to_generate(&owner, "A fixture seed")
            .await
            .unwrap()
            .world_id;
        let making_world = crate::world::World::install(&game_load.worlds, making_world_id);
        // A chat made while a browser is already open, for the check that its identity reaches the page.
        let new_agent_store = store.clone();
        let create_agent = move || {
            let store = new_agent_store.clone();
            async move {
                let agent_id = store.create_agent(world_id).await.unwrap();
                store
                    .append_message(
                        agent_id,
                        &Message::text(Role::User, "A chat made after the inspector opened."),
                    )
                    .await
                    .unwrap();
                Json(store.agent_chat(agent_id).await.unwrap().chat_id())
            }
        };
        // A GM chat made while a browser is already open, for the check that the graph adds it as it is made.
        let new_gm_chat_store = store.clone();
        let created_gm_chats = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let create_gm_chat = move || {
            let store = new_gm_chat_store.clone();
            let number = created_gm_chats.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move {
                Json(
                    crate::store::add_test_chat(
                        &store,
                        world_id,
                        &format!("made live {number}"),
                        &[],
                    )
                    .await,
                )
            }
        };
        // A GM chat made in a given world with given sources, for the checks of how the graph shows a continuation.
        let new_gm_chat_in_store = store.clone();
        let created_chats_in = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let create_gm_chat_in = move |Json(request): Json<serde_json::Value>| {
            let store = new_gm_chat_in_store.clone();
            let number = created_chats_in.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move {
                let world_id = request["world_id"].as_i64().unwrap();
                let sources: Vec<(i64, i64)> = request["sources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|source| (source.as_i64().unwrap(), 0))
                    .collect();
                Json(
                    crate::store::add_test_chat(
                        &store,
                        world_id,
                        &format!("made in a world {number}"),
                        &sources,
                    )
                    .await,
                )
            }
        };
        // An item made, and one renamed, while a browser is already open, for the check that the object list
        // takes both in place.
        let new_item_store = store.clone();
        let create_item = move || {
            let store = new_item_store.clone();
            async move {
                let item_id: i64 = sqlx::query_scalar(
                    "INSERT INTO item (world_id, item_type_id, name, description) \
                     VALUES (?, ?, 'made while open', '') RETURNING id",
                )
                .bind(world_id)
                .bind(fixture_item_type)
                .fetch_one(&store.pool())
                .await
                .unwrap();
                sqlx::query("INSERT INTO item_location (item_id, location_id) VALUES (?, ?)")
                    .bind(item_id)
                    .bind(fixture_location)
                    .execute(&store.pool())
                    .await
                    .unwrap();
                Json(item_id)
            }
        };
        let renamed_item_store = store.clone();
        let rename_item = move |Path(item_id): Path<i64>, name: String| {
            let store = renamed_item_store.clone();
            async move {
                sqlx::query("UPDATE item SET name = ? WHERE id = ?")
                    .bind(name)
                    .bind(item_id)
                    .execute(&store.pool())
                    .await
                    .unwrap();
                StatusCode::NO_CONTENT
            }
        };
        let making_store = store.clone();
        let lag_notifications = game_load.world(world_id).unwrap().broadcasts.clone();
        let app = app
            .route("/browser/agent", post(create_agent))
            .route("/browser/gm_chat", post(create_gm_chat))
            .route("/browser/gm_chat_in", post(create_gm_chat_in))
            .route("/browser/move_scale_character", post({
                let store = store.clone();
                move |request| move_scale_character(store.clone(), request)
            }))
            .route("/browser/item", post(create_item))
            .route("/browser/item/{id}/name", post(rename_item))
            .route("/browser/chat/{index}", get(chat_page))
            .route("/browser/chat/{index}/ws", get(chat_socket))
            .route("/browser/chat/action/{stage}", post(chat_action))
            .route("/browser/chat/metrics", get(|| async {
                let log = std::fs::read_to_string("target/browser-tests/presence-sql.log").unwrap();
                Json(serde_json::json!({
                    "queries": log.matches("sqlx::query:").count(),
                    "transcript_fetches": log.matches("SELECT message.id, message.role, message.content, message.trigger_chat_turn_id").count()
                }))
            }))
            .route(
                "/browser/chat/lag",
                post(move || {
                    for _ in 0..100 {
                        let _no_live_viewers =
                            lag_notifications.send(crate::world::ChatChange::Entries);
                    }
                    async { StatusCode::NO_CONTENT }
                }),
            )
            .route(
                "/browser/stop",
                post(move || {
                    let stop_chat = stop_chat.clone();
                    async move {
                        stop_chat.shutdown().await.unwrap();
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route("/browser/render", post(render_browser_page))
            // Moves the world being made on one step and announces it, as its worker would.
            .route(
                "/browser/generation/advance",
                post(move || {
                    let store = making_store.clone();
                    let making_world = Arc::clone(&making_world);
                    async move {
                        store
                            .advance_generation(
                                making_world_id,
                                crate::store::FinishedStep::MetaQuestionsAnswered,
                                0,
                            )
                            .await
                            .unwrap();
                        making_world.publish(crate::inspection::DevEvent::Changed {
                            chat_turn_id: None,
                            inference_id: None,
                        });
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route("/browser/inference/start", post(start_live_inference))
            .route("/browser/inference/token", post(token_live_inference))
            .route("/browser/inference/finish", post(finish_live_inference))
            .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (mut chrome, chrome_address) = shared_browser().await;
        let fixture = serde_json::json!({
            "base": base, "cookie": session_cookie(&store, owner.id).await, "browser_endpoint": chrome_address,
            "viewer_id": viewer.id, "viewer_cookie": session_cookie(&store, viewer.id).await,
            "joiner_cookie": session_cookie(&store, joiner.id).await,
            "world_id": world_id, "chat_turn_id": chat_turn.id,
            "inference_id": inference_id,
            "request": recorded_request,
            "tool_call_id": "call-d95cbfac-d6c0-4d92-a5ab-58498440d128",
            "agent_id": agent_id, "chat_id": store.agent_chat(agent_id).await.unwrap().chat_id(),
            "modal_world_id": modal_world_id,
            "long_graph_world_id": long_graph_world_id,
            "long_graph_chats": long_graph_chats,
            "long_graph_late": long_graph_late,
            "wide_graphs": wide_graphs,
            "scale_graph": scale_graph,
            "making_world_id": making_world_id,
            "live_agent_id": live_agent_id, "live_chat_turn_id": live_chat_turn.id,
            "live_chat_id": store.agent_chat(live_agent_id).await.unwrap().chat_id(),
            "long_agent_id": long_agent_id,
            "long_chat_id": store.agent_chat(long_agent_id).await.unwrap().chat_id(),
            "long_message_ids": long_message_ids,
            "live_message_id": live_message_id,
            "chat_characters": chat_viewers.iter().map(|member| member.character_id).collect::<Vec<_>>(),
        })
        .to_string();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    stopped.await.unwrap();
                })
                .await
                .unwrap();
        });
        // Alone and first: only when CAIRNWORLD_GRAPH_SCALE_CHATS builds the long histories, whose times it measures.
        if std::env::var("CAIRNWORLD_GRAPH_SCALE_CHATS").is_ok() {
            run_browser_scripts(&["check_chat_graph_scale.cjs"], &fixture)
                .await
                .unwrap();
        }
        // Any write anywhere makes every open graph and inspector read again, and checks count those reads, so only
        // the checks that write nothing run beside the others.
        let (in_turn, writing_nothing, negatives) = tokio::join!(
            run_browser_scripts(
                &[
                    "check_developer_mode.cjs",
                    "check_chat_graph.cjs",
                    "check_chat_graph_window.cjs",
                    "check_chat_graph_live.cjs",
                    "check_inspector_races.cjs",
                    "check_history_scroll.cjs",
                    "check_world_detail.cjs",
                    "check_invitation_page.cjs",
                    "check_landing.cjs",
                    "check_generation_progress.cjs",
                ],
                &fixture,
            ),
            run_browser_scripts(
                &[
                    "check_hydration.cjs",
                    "check_player_chat.cjs",
                    "check_interrupt_chat.cjs",
                    // It counts no reads, so a read another check's write causes does not matter to it.
                    "check_chat_graph_wide.cjs",
                ],
                &fixture,
            ),
            injected_browser_errors(&fixture),
        );
        in_turn.unwrap();
        writing_nothing.unwrap();
        // Alone: the presence check counts the queries the server makes, and the last stops its chat sockets.
        run_browser_scripts(
            &[
                "check_presence_chat.cjs",
                "check_failed_turn_chat.cjs",
                "check_interrupt_server.cjs",
                "check_shutdown_chat.cjs",
            ],
            &fixture,
        )
        .await
        .unwrap();
        drop(chrome.stdin.take());
        assert!(chrome.wait().await.unwrap().success());
        shutdown.send(()).unwrap();
        server.await.unwrap();
        for (kind, output) in negatives {
            assert!(
                !output.status.success(),
                "injected {kind} error must fail the command"
            );
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("injected"),
                "{kind}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            println!("injected {kind} error: correctly rejected");
        }
    }

    /// The GPU test covers E2's direct model-to-browser path: it opens in a real browser
    /// the exact record written by a normal Mistral-backed Game agent turn.
    /// Ordinary browser checks remain model-free so they can run on every
    /// development machine.
    #[tokio::test]
    #[ignore = "device/browser test: needs a CUDA GPU, dev-qwen35, built frontend and Chrome"]
    async fn real_model_browser_opens_exact_inference_evidence() {
        use crate::{inference::InferenceScheduler, settings::Settings};

        let (app, store, _db, game_load) = test_app_with_game().await;
        let owner = store
            .find_or_create_user("real-browser@example.test", "Real browser")
            .await
            .unwrap();
        let scenario = Scenario::hut();
        let installed = store.install_scenario(&owner, &scenario).await.unwrap();
        crate::world::World::install(&game_load.worlds, installed.world_id);
        store
            .set_developer_mode(owner.id, installed.world_id, true)
            .await
            .unwrap();

        let settings = Settings::for_device_test("dev-qwen35").unwrap();
        let model = settings.model(None).unwrap();
        let model_path = model.path.clone();
        let sampling = crate::llm::Sampling {
            temperature: 0.0,
            ..settings.sampling(&model)
        };
        let backend = MistralRsBackend::load(
            &model.path,
            model.chat_template.as_deref(),
            model.source_model.as_deref(),
            settings.limits,
            false,
        )
        .await
        .unwrap();
        let observed_prompts = backend.observe_prompts();
        let backend = InferenceScheduler::new(backend, settings.limits)
            .unwrap()
            .foreground();
        // Every installation must receive a worker, including those completed
        // while the backend loads and those added after readiness.
        let creation_cookie = session_cookie(&store, owner.id).await;
        assert_eq!(
            request(&app, "POST", "/worlds", Some(&creation_cookie)).await,
            StatusCode::SEE_OTHER
        );
        game_load
            .finish(|| {
                Ok(Game::new(
                    store.clone(),
                    game_load.worlds(),
                    backend,
                    settings.limits,
                    model_path,
                    sampling,
                ))
            })
            .await;
        let GameAvailability::Ready(game) = game_load.availability().await else {
            panic!("game must be ready after successful model loading");
        };
        assert_eq!(
            request(&app, "POST", "/worlds", Some(&creation_cookie)).await,
            StatusCode::SEE_OTHER
        );
        for world in store.owned_worlds(owner.id).await.unwrap() {
            let (settled, processed) = tokio::sync::oneshot::channel();
            game_load
                .world(world.id)
                .unwrap()
                .sender
                .send(crate::world::WorldEvent::FinalResponse(settled))
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), processed)
                .await
                .expect("each installed world must process its queue before play")
                .unwrap();
        }
        game.wait_for_opening(installed.member.clone())
            .await
            .unwrap();

        let creation = store
            .begin_chat_turn(installed.world_id, "real-browser completed creation")
            .await
            .unwrap();
        store
            .roll_hit_protection(&installed.member, creation.id, None)
            .await
            .unwrap();
        store
            .roll_attributes(&installed.member, creation.id, None)
            .await
            .unwrap();
        for attempt in 1..=3 {
            game.player_message(
                installed.member.clone(),
                "The required rolls are complete. Begin play now.",
            )
            .await
            .unwrap_or_else(|error| panic!("creation follow-up {attempt} failed: {error:#}"));
            if store.is_ready_to_begin(&installed.member).await.unwrap() {
                break;
            }
        }
        assert!(
            store.is_ready_to_begin(&installed.member).await.unwrap(),
            "the real model did not call ready_to_begin after the completed rolls"
        );
        let chat_turn = store
            .world_chat_turns(owner.id, installed.world_id, None, 8)
            .await
            .unwrap()
            .into_iter()
            .find(|chat_turn| chat_turn.trigger == "player message")
            .unwrap();
        let nodes = store
            .chat_turn_tree(owner.id, installed.world_id, chat_turn.id)
            .await
            .unwrap();
        let prompts = crate::prompts::current().unwrap();
        let character = store
            .character_name(installed.member.character_id)
            .await
            .unwrap();
        let gm_entrance =
            crate::prompts::fill(&prompts.gm.entrance_request, &[("character", &character)])
                .unwrap();
        let gm_opening = nodes
            .iter()
            .find(|node| {
                node.inference.request.messages.iter().any(|message| {
                    message.origin == crate::inspection::MessageOrigin::Instruction
                        && matches!(&message.content, crate::llm::MessageContent::Text(text)
                            if text == &gm_entrance)
                })
            })
            .expect("the real creation chat turn must include the GM opening instruction");
        let inference_id = nodes
            .iter()
            .find(|node| {
                matches!(
                    &node.inference.outcome,
                    crate::inspection::RecordedOutcome::Response(response)
                        if matches!(&response.content, crate::llm::Content::ToolCalls(calls)
                            if calls.iter().any(|call| call.name == "ready_to_begin"))
                )
            })
            .unwrap_or_else(|| {
                panic!("creation chat turn did not record ready_to_begin: {nodes:#?}")
            })
            .inference
            .id;
        let recorded = store.reconstruct_inference(inference_id).await.unwrap();
        assert!(
            recorded
                .request
                .messages
                .iter()
                .any(|message| message.origin == crate::inspection::MessageOrigin::Instruction)
        );
        let prompt = recorded.model_prompt.clone().unwrap();
        let evidence = recorded.prompt_evidence.clone().unwrap();
        {
            let observed_prompts = observed_prompts.lock().unwrap();
            let observed = observed_prompts
                .iter()
                .find(|observed| observed.request == recorded.request)
                .unwrap_or_else(|| {
                    panic!("the captured tool inference was not observed at the model boundary")
                });
            assert_eq!(recorded.request, observed.request);
            assert_eq!(prompt, observed.prompt);
            assert_eq!(
                evidence.tokens_hash,
                crate::store::PromptEvidence::tokens_hash(&observed.tokens)
            );
        }

        // This is current world state, deliberately outside the immutable
        // prompt parts retained for a past inference. The old record must remain
        // exactly reconstructable after it changes.
        sqlx::query("UPDATE world SET gm_notes = ? WHERE id = ?")
            .bind(r#"{"changed_after_capture":true}"#)
            .bind(installed.world_id)
            .execute(&store.pool())
            .await
            .unwrap();
        assert_eq!(
            store.reconstruct_inference(inference_id).await.unwrap(),
            recorded,
            "current world notes changed a saved inference"
        );

        let after_message_id = store
            .player_chat(&installed.member)
            .await
            .unwrap()
            .last()
            .unwrap()
            .id;
        let cookie = session_cookie(&store, owner.id).await;
        assert_eq!(
            request(
                &app,
                "GET",
                &format!(
                    "/world/{}/inspect/chat_turns/{}",
                    installed.world_id, chat_turn.id
                ),
                Some(&cookie),
            )
            .await,
            StatusCode::OK,
            "the browser must be able to load the real tool chat turn"
        );
        assert_eq!(
            request(
                &app,
                "GET",
                &format!(
                    "/world/{}/inspect/inferences/{inference_id}",
                    installed.world_id
                ),
                Some(&cookie),
            )
            .await,
            StatusCode::OK,
            "the browser must be able to load the real tool inference"
        );
        let app = app.route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let fixture = serde_json::json!({
            "base": base,
            "cookie": cookie,
            "world_id": installed.world_id,
            "character_id": installed.member.character_id,
            "after_message_id": after_message_id,
            "chat_turn_id": chat_turn.id,
            "inference_id": inference_id,
            "gm_opening_inference_id": gm_opening.inference.id,
            "gm_entrance": gm_entrance,
            "player_entry": prompts.player.entered,
            "tool": "ready_to_begin",
            "request_json": serde_json::to_string(&recorded.request).unwrap(),
            "model_prompt": prompt,
            "prompt_evidence": evidence,
        })
        .to_string();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async { stopped.await.unwrap() })
                .await
                .unwrap();
        });
        let output = node_command("scripts/check_real_model_developer_evidence.cjs")
            .env("CAIRNWORLD_BROWSER_FIXTURE", fixture)
            .output()
            .await
            .unwrap();
        game_load.shutdown().await.unwrap();
        shutdown.send(()).unwrap();
        server.await.unwrap();
        assert!(
            output.status.success(),
            "real-model Developer Mode browser check: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A real router over a real store and a real session middleware, wired
    /// exactly as `serve` wires it. `Google` never talks to the network: its
    /// provider metadata is constructed offline with `ProviderMetadata::new`,
    /// the same public constructor `discover_async` itself builds on, since
    /// route tests never exercise the OAuth handlers.
    async fn test_app() -> (Router, Store, crate::store::TestDatabase) {
        let (app, store, db, _) = test_app_with_game().await;
        (app, store, db)
    }

    async fn test_app_with_game() -> (Router, Store, crate::store::TestDatabase, GameLoad) {
        test_app_with_options(false).await
    }

    /// A world owned by a new user with its one player character, and that user's cookie.
    async fn owner_with_character(app: &Router, store: &Store) -> (i64, i64, String) {
        let owner = store
            .find_or_create_user("owner@example.test", "Owner")
            .await
            .unwrap();
        let cookie = session_cookie(store, owner.id).await;
        assert_eq!(
            request(app, "POST", "/worlds", Some(&cookie)).await,
            StatusCode::SEE_OTHER
        );
        let world_id = store.owned_worlds(owner.id).await.unwrap()[0].id;
        let character_id = store.world_members(world_id).await.unwrap()[0].characters[0].id;
        (world_id, character_id, cookie)
    }

    /// The page opens whether or not the model has loaded: it is never a separate loading page.
    #[tokio::test]
    async fn the_game_page_is_the_real_page_while_the_model_is_still_loading() {
        let (app, store, _db, game) = test_app_with_game().await;
        assert!(matches!(
            game.availability().await,
            GameAvailability::Loading
        ));
        let (world_id, character_id, cookie) = owner_with_character(&app, &store).await;
        let (status, html) = page(
            &app,
            &format!("/world/{world_id}/characters/{character_id}/play"),
            &cookie,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            html.contains("id=\"chat\"") && html.contains("id=\"message\""),
            "{html}"
        );
    }

    /// One server frame of a websocket, unmasked as a server sends them; `None` once the server closes it.
    async fn websocket_text(stream: &mut tokio::net::TcpStream) -> Option<String> {
        use tokio::io::AsyncReadExt;
        let mut header = [0u8; 2];
        stream.read_exact(&mut header).await.ok()?;
        if header[0] & 0x0f == 0x8 {
            return None;
        }
        assert_eq!(header[0] & 0x0f, 0x1, "a text frame");
        let length = match header[1] & 0x7f {
            126 => {
                let mut extended = [0u8; 2];
                stream.read_exact(&mut extended).await.ok()?;
                usize::from(u16::from_be_bytes(extended))
            }
            127 => panic!("a frame this large is not expected"),
            short => usize::from(short),
        };
        let mut payload = vec![0u8; length];
        stream.read_exact(&mut payload).await.ok()?;
        Some(String::from_utf8(payload).unwrap())
    }

    /// The chat opens while the model loads: the player is told the game is starting, and told why if it never does.
    #[tokio::test]
    async fn the_game_socket_says_the_game_is_starting_then_reports_a_model_that_failed_to_load() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (app, store, _db, game) = test_app_with_game().await;
        let (world_id, character_id, cookie) = owner_with_character(&app, &store).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let handshake = [
            format!("GET /world/{world_id}/characters/{character_id}/ws HTTP/1.1"),
            format!("Host: {address}"),
            "Upgrade: websocket".to_string(),
            "Connection: Upgrade".to_string(),
            "Sec-WebSocket-Version: 13".to_string(),
            "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==".to_string(),
            format!("Cookie: {cookie}"),
            String::new(),
            String::new(),
        ]
        .join("\r\n");
        stream.write_all(handshake.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\n") {
            response.push(stream.read_u8().await.unwrap());
        }
        assert!(
            String::from_utf8_lossy(&response).starts_with("HTTP/1.1 101"),
            "the socket opens while the model loads: {}",
            String::from_utf8_lossy(&response)
        );

        let starting = websocket_text(&mut stream).await.expect("the first frame");
        assert!(
            matches!(
                serde_json::from_str::<ServerEvent>(&starting).unwrap(),
                ServerEvent::Activity {
                    activity: ChatActivity::StartingGame
                }
            ),
            "{starting}"
        );
        game.finish(|| Err(anyhow::anyhow!("model startup failed")))
            .await;
        let failure = websocket_text(&mut stream).await.expect("the failure");
        match serde_json::from_str::<ServerEvent>(&failure).unwrap() {
            ServerEvent::Error { message } => assert!(message.contains("model startup failed")),
            other => panic!("expected the model's failure, got {other:?}"),
        }
        assert!(
            websocket_text(&mut stream).await.is_none(),
            "the connection ends after saying why"
        );
    }

    #[tokio::test]
    async fn model_failure_leaves_world_inspection_notifications_available() {
        let (app, store, _db, game) = test_app_with_game().await;
        let owner = store
            .find_or_create_user("owner@example.test", "Owner")
            .await
            .unwrap();
        let cookie = session_cookie(&store, owner.id).await;
        assert_eq!(
            request(&app, "POST", "/worlds", Some(&cookie)).await,
            StatusCode::SEE_OTHER
        );
        let world_id = store.owned_worlds(owner.id).await.unwrap()[0].id;
        let mut events = game.world(world_id).unwrap().events.subscribe();
        game.finish(|| Err(anyhow::anyhow!("model startup failed")))
            .await;
        assert!(matches!(
            game.availability().await,
            GameAvailability::Failed(_)
        ));

        assert_eq!(
            form_request(
                &app,
                "POST",
                &format!("/world/{world_id}/developer-mode"),
                Some(&cookie),
                Some("enabled=true")
            )
            .await,
            StatusCode::SEE_OTHER
        );
        assert!(matches!(
            events.try_recv(),
            Ok(crate::inspection::DevEvent::DeveloperModeChanged { enabled: true })
        ));
        assert!(matches!(
            events.try_recv(),
            Ok(crate::inspection::DevEvent::AccessChanged)
        ));
        assert!(
            store
                .access_for(owner.id, world_id)
                .await
                .unwrap()
                .developer_mode
        );
    }

    #[tokio::test]
    async fn a_world_being_created_shows_its_progress_and_inspection_on_its_own_page() {
        let (app, store, _db, _game) = test_app_with_game().await;
        let owner = store
            .find_or_create_user("owner@example.test", "Owner")
            .await
            .unwrap();
        let cookie = session_cookie(&store, owner.id).await;
        assert_eq!(
            form_request(
                &app,
                "POST",
                "/worlds/generate",
                Some(&cookie),
                Some("seed=A+port+town+where+the+tide+is+wrong")
            )
            .await,
            StatusCode::SEE_OTHER
        );
        let world = store.owned_worlds(owner.id).await.unwrap().remove(0);
        assert!(!world.ready);
        assert_eq!(world.seed, "A port town where the tide is wrong");
        let path = format!("/world/{}", world.id);

        let (status, html) = page(&app, &path, &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("In progress"));
        assert!(html.contains("Seed prompt"));
        assert!(
            html.contains("Enter world") && !html.contains("Create character"),
            "players can enter, but not make a character yet"
        );
        assert!(
            !html.contains("<aside"),
            "inspection is Developer Mode only"
        );

        form_request(
            &app,
            "POST",
            &format!("{path}/developer-mode"),
            Some(&cookie),
            Some("enabled=true"),
        )
        .await;
        let (_, html) = page(&app, &path, &cookie).await;
        assert!(
            html.contains("<aside"),
            "Developer Mode puts the inspection panel on the world's own page"
        );

        // The play page opens; its chat reports the world is being created.
        let member = store.world_members(world.id).await.unwrap().remove(0);
        let play = format!("{path}/characters/{}/play", member.characters[0].id);
        let (status, _) = page(&app, &play, &cookie).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn shutdown_waits_for_open_streams_to_finish() {
        let (_app, _store, _db, game) = test_app_with_game().await;
        let mut stream = game.open_stream();
        let stopping_game = game.clone();
        let shutdown = tokio::spawn(async move { stopping_game.shutdown().await });

        stream.stopped().await;
        tokio::task::yield_now().await;
        assert!(
            !shutdown.is_finished(),
            "shutdown must not finish while a stream is still sending"
        );
        drop(stream);
        shutdown.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn shutdown_while_loading_prevents_a_later_game_from_starting() {
        let (_app, _store, _db, game) = test_app_with_game().await;
        game.shutdown().await.unwrap();
        game.finish(|| unreachable!("a stopping server must not build its game"))
            .await;
        assert!(matches!(
            game.availability().await,
            GameAvailability::Failed(error) if error.contains("stopping")
        ));
    }

    async fn test_app_with_options(
        create_character_button: bool,
    ) -> (Router, Store, crate::store::TestDatabase, GameLoad) {
        use openidconnect::{
            AuthUrl, EmptyAdditionalProviderMetadata, JsonWebKeySetUrl, ResponseTypes,
            core::{CoreJwsSigningAlgorithm, CoreResponseType, CoreSubjectIdentifierType},
        };

        let db = crate::store::TestDatabase::new("web-test");
        let store = Store::open(db.path()).await.unwrap();
        let game = GameLoad::loading(&store).await.unwrap();
        let sessions = session_store(store.pool()).await.unwrap();
        let metadata = CoreProviderMetadata::new(
            IssuerUrl::new("https://accounts.example.test".into()).unwrap(),
            AuthUrl::new("https://accounts.example.test/auth".into()).unwrap(),
            JsonWebKeySetUrl::new("https://accounts.example.test/jwks".into()).unwrap(),
            vec![ResponseTypes::new(vec![CoreResponseType::Code])],
            vec![CoreSubjectIdentifierType::Public],
            vec![CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256],
            EmptyAdditionalProviderMetadata {},
        );
        let client = CoreClient::from_provider_metadata(
            metadata,
            ClientId::new("test-client".into()),
            Some(ClientSecret::new("test-secret".into())),
        )
        .set_redirect_uri(RedirectUrl::new("https://example.test/callback".into()).unwrap());
        let google = Google {
            client,
            http: reqwest::Client::new(),
        };
        let app = router(
            App {
                store: store.clone(),
                google,
                game: game.clone(),
                create_character_button,
            },
            sessions,
            true,
        );
        (app, store, db, game)
    }

    /// A `Cookie` header selecting a real, saved session for `user_id`, so
    /// route tests exercise the same session middleware and store-backed
    /// lookup a browser request would.
    /// The world page and the landing page read what they show again through these routes whenever game data
    /// changes, so they must show a world's data to its members only, and a user's own worlds to that user.
    #[tokio::test]
    async fn a_worlds_page_data_is_for_its_members_and_the_world_list_for_its_owner() {
        let (app, store, _db, _game) = test_app_with_game().await;
        let owner = store
            .find_or_create_user("owner@example.test", "Owner")
            .await
            .unwrap();
        let stranger = store
            .find_or_create_user("stranger@example.test", "Stranger")
            .await
            .unwrap();
        let cookie = session_cookie(&store, owner.id).await;
        let stranger_cookie = session_cookie(&store, stranger.id).await;
        assert_eq!(
            request(&app, "POST", "/worlds", Some(&cookie)).await,
            StatusCode::SEE_OTHER
        );
        let world_id = store.owned_worlds(owner.id).await.unwrap()[0].id;
        let uri = format!("/world/{world_id}/page");

        let (status, body) = page(&app, &uri, &cookie).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let data: cairnworld::world_page::WorldPage = serde_json::from_str(&body).unwrap();
        assert_eq!(
            (data.id, data.viewer_id, data.is_owner),
            (world_id, owner.id, true)
        );
        assert!(data.members.iter().any(|member| member.user_id == owner.id));
        assert_eq!(
            page(&app, &uri, &stranger_cookie).await.0,
            StatusCode::FORBIDDEN,
            "a user who is not a member"
        );
        assert_eq!(
            request(&app, "GET", &uri, None).await,
            StatusCode::UNAUTHORIZED
        );

        let worlds = |cookie: String| {
            let app = app.clone();
            async move {
                let (status, body) = page(&app, "/worlds/list", &cookie).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                serde_json::from_str::<Vec<cairnworld::world_page::WorldLink>>(&body).unwrap()
            }
        };
        assert_eq!(
            worlds(cookie)
                .await
                .iter()
                .map(|world| world.id)
                .collect::<Vec<_>>(),
            [world_id]
        );
        assert!(
            worlds(stranger_cookie).await.is_empty(),
            "only the owner's own worlds"
        );
        assert_eq!(
            request(&app, "GET", "/worlds/list", None).await,
            StatusCode::UNAUTHORIZED
        );
    }

    /// An open page asks for what is new whenever game data changes, so reading a page, or the inspection routes it
    /// asks, must not itself change game data, or open pages would ask each other forever.
    #[tokio::test]
    async fn reading_pages_and_inspection_routes_changes_no_game_data() {
        let (app, store, _db, _game) = test_app_with_game().await;
        let owner = store
            .find_or_create_user("owner@example.test", "Owner")
            .await
            .unwrap();
        let cookie = session_cookie(&store, owner.id).await;
        assert_eq!(
            request(&app, "POST", "/worlds", Some(&cookie)).await,
            StatusCode::SEE_OTHER
        );
        let world_id = store.owned_worlds(owner.id).await.unwrap()[0].id;
        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();

        let changes = store.changes();
        let reported = *changes.borrow();
        for path in [
            "/".to_string(),
            format!("/world/{world_id}"),
            format!("/world/{world_id}/inspect/agents"),
            format!("/world/{world_id}/inspect/chats"),
            format!("/world/{world_id}/inspect/objects"),
        ] {
            assert_eq!(
                request(&app, "GET", &path, Some(&cookie)).await,
                StatusCode::OK,
                "{path}"
            );
        }
        assert_eq!(*changes.borrow(), reported, "reading changed game data");
    }

    async fn session_cookie(store: &Store, user_id: i64) -> String {
        let sessions = session_store(store.pool()).await.unwrap();
        let session = Session::new(None, Arc::new(sessions), None);
        session.insert(USER_ID, user_id).await.unwrap();
        session.save().await.unwrap();
        format!("id={}", session.id().unwrap())
    }

    async fn request(
        app: &Router,
        method: &str,
        uri: &str,
        cookie: Option<&str>,
    ) -> axum::http::StatusCode {
        form_request(app, method, uri, cookie, None).await
    }

    /// A page as the signed-in user's browser would receive it.
    async fn page(app: &Router, uri: &str, cookie: &str) -> (StatusCode, String) {
        use tower::ServiceExt;
        let request = axum::http::Request::builder()
            .uri(uri)
            .header("cookie", cookie)
            .body(axum::body::Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    /// `form` is sent as an `application/x-www-form-urlencoded` body, matching
    /// every POST route's real `Form<T>` extractor.
    async fn form_request(
        app: &Router,
        method: &str,
        uri: &str,
        cookie: Option<&str>,
        form: Option<&str>,
    ) -> axum::http::StatusCode {
        use tower::ServiceExt;
        let mut builder = axum::http::Request::builder().method(method).uri(uri);
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        let body = if let Some(form) = form {
            builder = builder.header("content-type", "application/x-www-form-urlencoded");
            axum::body::Body::from(form.to_string())
        } else {
            axum::body::Body::empty()
        };
        let request = builder.body(body).unwrap();
        app.clone().oneshot(request).await.unwrap().status()
    }

    /// A world with an owner, an active player, and a removed player, in one
    /// world, plus a second world the first world's owner does not own -
    /// enough identities to exercise every authorization row in the
    /// Developer Mode test matrix.
    async fn authorization_fixture(
        app: &Router,
        store: &Store,
    ) -> (
        i64,
        crate::store::User,
        crate::store::User,
        crate::store::User,
        i64,
    ) {
        let owner = store
            .find_or_create_user("owner@example.test", "Owner")
            .await
            .unwrap();
        let cookie = session_cookie(store, owner.id).await;
        assert_eq!(
            request(app, "POST", "/worlds", Some(&cookie)).await,
            StatusCode::SEE_OTHER
        );
        let world_id = store.owned_worlds(owner.id).await.unwrap()[0].id;
        let active_player = store
            .find_or_create_user("player@example.test", "Player")
            .await
            .unwrap();
        let invitation = store
            .create_invitation(owner.id, world_id, None)
            .await
            .unwrap();
        store
            .accept_invitation(&active_player, &invitation.token)
            .await
            .unwrap();
        let removed_player = store
            .find_or_create_user("removed@example.test", "Removed")
            .await
            .unwrap();
        let removed_invitation = store
            .create_invitation(owner.id, world_id, None)
            .await
            .unwrap();
        store
            .accept_invitation(&removed_player, &removed_invitation.token)
            .await
            .unwrap();
        store
            .remove_member(owner.id, world_id, removed_player.id)
            .await
            .unwrap();
        let other_world = store.create_world("other").await.unwrap();
        (world_id, owner, active_player, removed_player, other_world)
    }

    #[tokio::test]
    async fn inspect_routes_reject_every_unauthorized_case_at_the_http_boundary() {
        let (app, store, _db) = test_app().await;
        let (world_id, owner, active_player, removed_player, other_world) =
            authorization_fixture(&app, &store).await;
        let own_chat = store
            .agent_chat(store.create_agent(world_id).await.unwrap())
            .await
            .unwrap()
            .chat_id();

        let inspect_paths = [
            format!("/world/{world_id}/inspect/chat_turns"),
            format!("/world/{world_id}/inspect/agents"),
            format!("/world/{world_id}/inspect/chats"),
            format!("/world/{world_id}/inspect/history?chat={own_chat}"),
            format!("/world/{world_id}/inspect/history/linear?chat={own_chat}"),
            format!("/world/{world_id}/inspect/history/path?chat={own_chat}"),
            format!("/world/{world_id}/inspect/objects"),
        ];

        for path in &inspect_paths {
            assert_eq!(
                request(&app, "GET", path, None).await,
                StatusCode::UNAUTHORIZED,
                "unauthenticated request to {path} must be rejected"
            );
            let stranger = session_cookie(&store, 999_999).await;
            assert_eq!(
                request(&app, "GET", path, Some(&stranger)).await,
                StatusCode::UNAUTHORIZED,
                "a session naming no real user must not return data for {path}"
            );
            let active = session_cookie(&store, active_player.id).await;
            assert_eq!(
                request(&app, "GET", path, Some(&active)).await,
                StatusCode::INTERNAL_SERVER_ERROR,
                "an active member must be rejected while developer mode is off for {path}"
            );
            let removed = session_cookie(&store, removed_player.id).await;
            assert_eq!(
                request(&app, "GET", path, Some(&removed)).await,
                StatusCode::INTERNAL_SERVER_ERROR,
                "a removed member must be rejected for {path}"
            );
        }

        // A non-owner cannot enable developer mode.
        let active = session_cookie(&store, active_player.id).await;
        assert_eq!(
            form_request(
                &app,
                "POST",
                &format!("/world/{world_id}/developer-mode"),
                Some(&active),
                Some("enabled=true"),
            )
            .await,
            StatusCode::INTERNAL_SERVER_ERROR,
            "a non-owner cannot toggle developer mode"
        );
        store
            .set_developer_mode(owner.id, world_id, true)
            .await
            .unwrap();

        for path in &inspect_paths {
            let active = session_cookie(&store, active_player.id).await;
            assert_eq!(
                request(&app, "GET", path, Some(&active)).await,
                StatusCode::OK,
                "an active member must succeed once developer mode is on for {path}"
            );
            let removed = session_cookie(&store, removed_player.id).await;
            assert_eq!(
                request(&app, "GET", path, Some(&removed)).await,
                StatusCode::INTERNAL_SERVER_ERROR,
                "a removed member stays rejected even with developer mode on for {path}"
            );
        }

        // A foreign world's chat turn/inference/agent id is rejected even for
        // this world's own owner and even with developer mode on.
        let owner_session = session_cookie(&store, owner.id).await;
        let other_agent = store.create_agent(other_world).await.unwrap();
        let other_chat = store.agent_chat(other_agent).await.unwrap().chat_id();
        for form in ["", "/linear", "/path"] {
            let history = format!("/world/{world_id}/inspect/history{form}");
            assert_eq!(
                request(
                    &app,
                    "GET",
                    &format!("{history}?chat={other_chat}"),
                    Some(&owner_session),
                )
                .await,
                StatusCode::INTERNAL_SERVER_ERROR,
                "a chat from another world must be rejected for its history{form}"
            );
            for (query, what) in [
                ("", "neither a chat nor a cursor"),
                ("?chat=1&after=%7B%7D", "both a chat and a cursor"),
                ("?after=not-json", "a cursor that is not a cursor"),
            ] {
                assert_eq!(
                    request(
                        &app,
                        "GET",
                        &format!("{history}{query}"),
                        Some(&owner_session)
                    )
                    .await,
                    StatusCode::BAD_REQUEST,
                    "{what} must be a bad request for history{form}"
                );
            }
        }
    }

    #[test]
    fn game_page_renders_stored_chat_entries_with_their_visible_roles() {
        let html = render_page("Cairnworld", true, || {
            view! { <GamePage world_id=7 character_id=8 history=vec![
                PlayerChatEntry { id: 1, role: crate::llm::Role::User, text: "I look around.".into(), speaker: None, mine: false, whispered: false, chat_turn_id: Some(1) },
                PlayerChatEntry { id: 2, role: crate::llm::Role::Narration, text: "Toma watches.".into(), speaker: None, mine: false, whispered: false, chat_turn_id: None },
            ]/> }
        });
        assert!(html.contains("I look around."));
        assert!(html.contains("Toma watches."));
        assert!(html.contains("data-role=\"user\""));
        assert!(html.contains("data-role=\"narration\""));
        assert!(
            !html.contains("data-inspect-chat-turn"),
            "an ordinary player's page must never carry a chat turn id"
        );
        assert!(!html.contains("Developer Mode"));
    }

    #[test]
    fn speech_is_shown_as_authored_with_its_speaker_as_metadata() {
        let html = render_page("Cairnworld", true, || {
            view! { <GamePage world_id=7 character_id=8 history=vec![
                PlayerChatEntry { id: 1, role: crate::llm::Role::Speech, text: "(Over the din) Run!".into(), speaker: Some("Mara".into()), mine: false, whispered: false, chat_turn_id: None },
            ]/> }
        });
        assert!(html.contains("(Over the din) Run!"));
        assert!(html.contains("data-speaker=\"Mara\""));
        assert!(
            html.contains(">Mara</div>"),
            "the speaker is named above the words"
        );
        assert!(
            !html.contains("Mara says"),
            "no sentence is manufactured around the words"
        );
    }

    #[test]
    fn a_players_own_character_is_marked_apart_from_other_speakers_and_their_agent() {
        let html = render_page("Cairnworld", true, || {
            view! { <GamePage world_id=7 character_id=8 history=vec![
                PlayerChatEntry { id: 1, role: crate::llm::Role::User, text: "Whisper to Mara.".into(), speaker: None, mine: false, whispered: false, chat_turn_id: None },
                PlayerChatEntry { id: 2, role: crate::llm::Role::Speech, text: "Psst.".into(), speaker: Some("Ada".into()), mine: true, whispered: true, chat_turn_id: None },
                PlayerChatEntry { id: 3, role: crate::llm::Role::Speech, text: "Yes?".into(), speaker: Some("Mara".into()), mine: false, whispered: false, chat_turn_id: None },
            ]/> }
        });
        assert!(html.contains(">You</div>"));
        assert!(html.contains(">Ada (your character) whispers</div>"));
        assert!(html.contains(">Mara</div>"));
        assert!(
            html.contains("chat-bubble-accent"),
            "own speech has its own colour"
        );
    }

    #[test]
    fn developer_mode_game_page_exposes_inspect_links_for_entries_with_a_chat_turn() {
        let html = render_page("Cairnworld", true, || {
            view! { <GamePage world_id=7 character_id=8 developer_mode=true history=vec![
                PlayerChatEntry { id: 1, role: crate::llm::Role::User, text: "I look around.".into(), speaker: None, mine: false, whispered: false, chat_turn_id: Some(42) },
                PlayerChatEntry { id: 2, role: crate::llm::Role::Narration, text: "Toma watches.".into(), speaker: None, mine: false, whispered: false, chat_turn_id: None },
            ]/> }
        });
        assert!(
            html.contains("Developer Mode"),
            "the indicator badge is shown"
        );
        assert!(
            html.contains("data-inspect-chat-turn=\"42\""),
            "the entry with a resolved chat turn carries an inspect link"
        );
        // The narration entry has no chat turn, so it gets no inspect link -
        // its role's presence confirms it still rendered otherwise.
        assert!(html.contains("data-role=\"narration\""));
        assert_eq!(
            html.matches("data-inspect-chat-turn=\"").count(),
            1,
            "only the entry with a real chat turn id is inspectable"
        );
    }

    /// The page as it displays: without the data an island carries in its attributes to start itself from, which
    /// holds every name and link once more, before the page does.
    fn displayed(mut html: String) -> String {
        const START: &str = "data-props=\"";
        while let Some(start) = html.find(START) {
            let from = start + START.len();
            let end = html[from..]
                .find('"')
                .map_or(html.len(), |end| from + end + 1);
            html.replace_range(start..end, "");
        }
        html
    }

    fn page_member(
        user_id: i64,
        name: &str,
        access: &str,
        characters: &[(i64, &str)],
    ) -> cairnworld::world_page::PageMember {
        cairnworld::world_page::PageMember {
            user_id,
            display_name: name.into(),
            access: access.into(),
            away: false,
            characters: characters
                .iter()
                .map(|(id, name)| cairnworld::world_page::PageCharacter {
                    id: *id,
                    name: (*name).into(),
                })
                .collect(),
        }
    }

    /// World 7, owned by user 1, as user `viewer_id` sees it.
    fn world_page(
        viewer_id: i64,
        developer_mode: bool,
        ready: bool,
        members: Vec<cairnworld::world_page::PageMember>,
        invitations: Vec<cairnworld::world_page::PageInvitation>,
    ) -> cairnworld::world_page::WorldPage {
        cairnworld::world_page::WorldPage {
            id: 7,
            name: "Bread Thief".into(),
            viewer_id,
            is_owner: viewer_id == 1,
            create_character: false,
            ready,
            failure: None,
            seed: String::new(),
            developer_mode,
            members,
            invitations,
        }
    }

    #[test]
    fn world_detail_gives_each_active_viewer_their_own_entry_link() {
        fn detail(viewer_id: i64) -> String {
            render_page("Cairnworld", false, move || {
                let mut page = world_page(
                    viewer_id,
                    false,
                    true,
                    vec![
                        page_member(1, "Owner", "active", &[(8, "Rook"), (11, "Lark")]),
                        page_member(2, "Invitee", "active", &[(9, "Moth")]),
                        page_member(3, "Removed", "removed", &[(10, "Ash")]),
                    ],
                    vec![cairnworld::world_page::PageInvitation {
                        token: "invite".into(),
                        max_uses: Some(2),
                        uses: 1,
                    }],
                );
                page.create_character = true;
                view! { <WorldDetail page progress=crate::inspection::GenerationProgress { phase: "Complete".into(), inferences: 0, objects: String::new(), finished: true }/> }
            })
        }

        let owner = displayed(detail(1));
        let invitee = displayed(detail(2));
        for html in [&owner, &invitee] {
            assert!(html.contains("Owner (active)"));
            assert!(html.contains("Invitee (active)"));
            assert!(html.contains("Removed (removed)"));
            assert_eq!(
                html.matches("href=\"/world/7/characters/").count(),
                if html == &owner { 2 } else { 1 }
            );
        }
        let owner_link = owner.find("href=\"/world/7/characters/8/play\"").unwrap();
        assert!(owner.find("Rook").unwrap() < owner_link);
        assert!(owner_link < owner.find("Moth").unwrap());
        assert!(owner.contains("href=\"/world/7/characters/11/play\""));
        assert!(owner.contains("action=\"/world/7/characters\""));
        let invitee_link = invitee.find("href=\"/world/7/characters/9/play\"").unwrap();
        assert!(invitee.find("Moth").unwrap() < invitee_link);
        assert!(invitee_link < invitee.find("Ash").unwrap());
        assert!(owner.contains("action=\"/world/7/members/2\""));
        assert!(owner.contains("action=\"/world/7/invitations\""));
        assert!(owner.contains("action=\"/world/7/invitations/invite/revoke\""));
    }

    #[test]
    fn a_world_being_made_shows_its_phase_inferences_and_objects_to_every_member() {
        fn detail(ready: bool, developer_mode: bool) -> String {
            render_page("Cairnworld", true, move || {
                let page = world_page(2, developer_mode, ready, vec![], vec![]);
                view! { <WorldDetail
                    page
                    progress=crate::inspection::GenerationProgress {
                        phase: "Reviewing the objects".into(),
                        inferences: 41,
                        objects: "7 locations, 8 connections".into(),
                        finished: ready,
                    }
                /> }
            })
        }
        // Not the owner and Developer Mode off: the progress is still there.
        let making = detail(false, false);
        assert!(making.contains("Reviewing the objects"), "{making}");
        assert!(making.contains("41 inferences so far"), "{making}");
        assert!(making.contains("7 locations, 8 connections"), "{making}");
        assert!(
            !making.contains("http-equiv"),
            "the page does not reload itself"
        );
        // Once the world is ready the page shows no progress.
        assert!(!detail(true, false).contains("inferences so far"));
    }

    #[test]
    fn world_detail_hides_the_create_character_button_unless_enabled() {
        let detail = render_page("Cairnworld", false, move || {
            let page = world_page(
                1,
                false,
                true,
                vec![page_member(1, "Owner", "active", &[])],
                vec![],
            );
            view! { <WorldDetail page progress=crate::inspection::GenerationProgress { phase: "Complete".into(), inferences: 0, objects: String::new(), finished: true }/> }
        });
        assert!(!detail.contains("Create character"));
        assert!(!detail.contains("action=\"/world/7/characters\""));
    }

    #[tokio::test]
    async fn creating_a_character_needs_the_button_enabled() {
        for enabled in [false, true] {
            let (app, store, _db, _game) = test_app_with_options(enabled).await;
            let owner = store
                .find_or_create_user("owner@example.test", "Owner")
                .await
                .unwrap();
            let cookie = session_cookie(&store, owner.id).await;
            assert_eq!(
                request(&app, "POST", "/worlds", Some(&cookie)).await,
                StatusCode::SEE_OTHER
            );
            let world_id = store.owned_worlds(owner.id).await.unwrap()[0].id;
            let characters = |store: Store| async move {
                store.world_members(world_id).await.unwrap()[0]
                    .characters
                    .len()
            };
            let before = characters(store.clone()).await;
            let status = request(
                &app,
                "POST",
                &format!("/world/{world_id}/characters"),
                Some(&cookie),
            )
            .await;
            let after = characters(store.clone()).await;
            if enabled {
                assert_eq!(status, StatusCode::SEE_OTHER);
                assert_eq!(after, before + 1);
            } else {
                assert_eq!(status, StatusCode::FORBIDDEN);
                assert_eq!(after, before);
            }
        }
    }

    #[test]
    fn developer_mode_indicator_and_toggle_reflect_state_and_ownership() {
        fn detail(developer_mode: bool, viewer_id: i64) -> String {
            render_page("Cairnworld", true, move || {
                let page = world_page(viewer_id, developer_mode, true, vec![], vec![]);
                view! { <WorldDetail page progress=crate::inspection::GenerationProgress { phase: "Complete".into(), inferences: 0, objects: String::new(), finished: true }/> }
            })
        }

        // Off, owner: no indicator, sees the owner-only enable control. The
        // real <dialog>'s enable form exists in the DOM (so showModal() can
        // reveal it instantly) but the dialog itself has no `open` attribute
        // - it is not an active, already-visible control.
        let off_owner = detail(false, 1);
        assert!(!off_owner.contains("Developer Mode is on"));
        assert!(off_owner.contains("Enable Developer Mode"));
        assert!(off_owner.contains("action=\"/world/7/developer-mode\""));
        assert!(
            off_owner.contains("<dialog") && !off_owner.contains("<dialog open"),
            "the warning dialog must render closed, not already open"
        );

        // Off, non-owner: no indicator, no toggle at all.
        let off_player = detail(false, 2);
        assert!(!off_player.contains("Developer Mode is on"));
        assert!(!off_player.contains("Enable Developer Mode"));

        // On, non-owner: the indicator is visible to every active member, but
        // only the owner gets a control - a non-owner cannot disable it either.
        let on_player = detail(true, 2);
        assert!(on_player.contains("Developer Mode is on"));
        assert!(!on_player.contains("action=\"/world/7/developer-mode\""));

        // On, owner: the indicator plus a plain disable form - no warning
        // needed to turn it back off.
        let on_owner = detail(true, 1);
        assert!(on_owner.contains("Developer Mode is on"));
        assert!(on_owner.contains("action=\"/world/7/developer-mode\""));
        assert!(on_owner.contains("Disable Developer Mode"));
        assert!(!on_owner.contains("Enable Developer Mode"));
    }

    #[test]
    fn hydrated_pages_load_the_wasm_file_emitted_by_cargo_leptos() {
        let html = render_page("Cairnworld", true, || view! { <main></main> });
        assert!(html.contains("/pkg/cairnworld.wasm"));
        assert!(!html.contains("/pkg/cairnworld_bg.wasm"));
    }

    #[test]
    fn hydrated_page_explains_when_the_live_chat_cannot_start_without_javascript() {
        let html = render_page("Cairnworld", true, || view! { <main></main> });
        assert!(html.contains("Cairnworld's live chat requires JavaScript"));
    }

    #[test]
    fn socket_protocol_distinguishes_narration_from_agent_replies() {
        let event = ServerEvent::Entry {
            role: ChatRole::Narration,
            text: "Toma watches.".into(),
            speaker: None,
            mine: false,
            whispered: false,
            id: None,
            chat_turn_id: None,
        };
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            serde_json::json!({
                "type": "entry",
                "role": "narration",
                "text": "Toma watches.",
            })
        );
        let client: ClientEvent =
            serde_json::from_str(r#"{"type":"message","text":"I take the flour sack."}"#).unwrap();
        assert!(
            matches!(client, ClientEvent::Message { text } if text == "I take the flour sack.")
        );
    }

    #[test]
    fn socket_protocol_reports_server_work_separately_from_chat_entries() {
        let event = ServerEvent::Activity {
            activity: ChatActivity::Responding,
        };
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            serde_json::json!({
                "type": "activity",
                "activity": "responding",
            })
        );
    }
}
