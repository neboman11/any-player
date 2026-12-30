use super::*;
use ap_library::{
    CatalogRepository,
    transfer::{ConnectionStore, StoredConnection},
};
use ap_model::{BackendKind, QueueState, SourceType};
use ap_playback::{
    Backend, BackendEvent, BackendRun, EngineDeps, ItemKey,
    ports::{BoxError, ConnectionGate, PlaybackPersistence, PlayerSettings},
};
use async_trait::async_trait;
use axum::{
    Router,
    body::Bytes,
    extract::{
        Path, State,
        ws::{Message, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, put},
};
use indexmap::IndexMap;
use std::sync::{Mutex, atomic::AtomicI64};
use tokio::sync::{Semaphore, broadcast};

#[derive(Default)]
struct Connections(Mutex<IndexMap<SourceType, StoredConnection>>);
#[async_trait]
impl ConnectionStore for Connections {
    async fn snapshot(&self) -> ap_library::Result<IndexMap<SourceType, StoredConnection>> {
        Ok(self.0.lock().unwrap().clone())
    }
    async fn put(&self, connection: StoredConnection) -> ap_library::Result<()> {
        self.0.lock().unwrap().insert(connection.source, connection);
        Ok(())
    }
}
#[derive(Default)]
struct Memory {
    queue: Mutex<QueueState>,
    settings: Mutex<PlayerSettings>,
}
#[async_trait]
impl PlaybackPersistence for Memory {
    async fn load_queue(&self) -> std::result::Result<QueueState, BoxError> {
        Ok(self.queue.lock().unwrap().clone())
    }
    async fn save_queue_content(&self, q: &QueueState) -> std::result::Result<(), BoxError> {
        *self.queue.lock().unwrap() = q.clone();
        Ok(())
    }
    async fn save_cursor(&self, _: Option<u64>, _: u64) -> std::result::Result<(), BoxError> {
        Ok(())
    }
    async fn load_settings(&self) -> std::result::Result<PlayerSettings, BoxError> {
        Ok(self.settings.lock().unwrap().clone())
    }
    async fn save_settings(&self, s: &PlayerSettings) -> std::result::Result<(), BoxError> {
        *self.settings.lock().unwrap() = s.clone();
        Ok(())
    }
    async fn track_gain(&self, _: &str) -> Option<f32> {
        None
    }
    async fn put_track_gain(&self, _: &str, _: f32) {}
}
struct Gate(watch::Sender<()>);
impl ConnectionGate for Gate {
    fn disabled_name(&self, _: SourceType) -> Option<String> {
        None
    }
    fn subscribe(&self) -> watch::Receiver<()> {
        self.0.subscribe()
    }
}
struct FakeBackend {
    events: broadcast::Sender<BackendEvent>,
    position: AtomicI64,
}
#[async_trait]
impl Backend for FakeBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Local
    }
    fn subscribe(&self) -> broadcast::Receiver<BackendEvent> {
        self.events.subscribe()
    }
    async fn load(
        &self,
        id: u64,
        run: BackendRun,
        _: usize,
        pos: i64,
        play: bool,
        _: ChangeOrigin,
    ) {
        self.position.store(pos, Ordering::SeqCst);
        let _ = self.events.send(BackendEvent::ItemStarted {
            load_id: id,
            key: run.items[0].key(),
        });
        let _ = self.events.send(BackendEvent::PlayingChanged {
            load_id: id,
            is_playing: play,
            buffering: false,
            by_player: false,
        });
    }
    async fn update_upcoming(&self, _: u64, _: BackendRun, _: ItemKey) {}
    async fn seek_to_item(&self, _: ItemKey, pos: i64) {
        self.position.store(pos, Ordering::SeqCst);
    }
    async fn play(&self, _: ChangeOrigin) {}
    async fn pause(&self) {}
    async fn seek_to(&self, _: ItemKey, pos: i64) {
        self.position.store(pos, Ordering::SeqCst);
    }
    async fn set_volume(&self, _: i32) {}
    async fn set_repeat_one(&self, _: Option<ItemKey>) {}
    async fn stop(&self) {}
    fn position_ms(&self) -> i64 {
        self.position.load(Ordering::SeqCst)
    }
    fn duration_ms(&self) -> i64 {
        60_000
    }
}
#[derive(Clone)]
struct Server(Arc<ServerState>);
struct ServerState {
    snapshot: Mutex<String>,
    app: Mutex<Option<String>>,
    requests: Mutex<Vec<(String, String, String)>>,
    failed_push: AtomicBool,
    /// Stores playlists although the reply gets lost.
    lost_reply: AtomicBool,
    playlist_put_race: Mutex<Option<JsonElement>>,
    conditional_playlists: AtomicBool,
    not_modified: AtomicBool,
    block: AtomicBool,
    requested: Semaphore,
    release: Semaphore,
    updates: broadcast::Sender<String>,
    sockets: AtomicU64,
}
async fn snapshot(State(s): State<Server>, headers: HeaderMap, uri: Uri) -> Response {
    s.0.requests
        .lock()
        .unwrap()
        .push((uri.to_string(), authorization(&headers), String::new()));
    s.0.requested.add_permits(1);
    if s.0.block.load(Ordering::SeqCst) {
        s.0.release.acquire().await.unwrap().forget();
    }
    if s.0.not_modified.load(Ordering::SeqCst) {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    s.0.snapshot.lock().unwrap().clone().into_response()
}
async fn app(State(s): State<Server>) -> Response {
    s.0.app.lock().unwrap().clone().map_or_else(
        || StatusCode::NOT_FOUND.into_response(),
        IntoResponse::into_response,
    )
}
async fn push(
    State(s): State<Server>,
    Path(ns): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let body = std::str::from_utf8(&body).unwrap();
    s.0.requests.lock().unwrap().push((
        format!("/v1/state/{ns}"),
        authorization(&headers),
        body.into(),
    ));
    if s.0.failed_push.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if ns == "playlists" && s.0.conditional_playlists.load(Ordering::SeqCst) {
        let mut snapshot = s.0.snapshot.lock().unwrap();
        if let Some(newer) = s.0.playlist_put_race.lock().unwrap().take() {
            *snapshot = newer.to_string();
        }
        let v = field(&json(&snapshot), "version")
            .as_long_lenient()
            .unwrap();
        let push = json(body);
        if field(&push, "expected_version")
            .as_long_lenient()
            .is_some_and(|e| e != v)
        {
            return StatusCode::CONFLICT.into_response();
        }
        *snapshot = playlists_snapshot(v + 1, field(&push, "data").clone()).to_string();
        if s.0.lost_reply.load(Ordering::SeqCst) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    StatusCode::OK.into_response()
}
async fn push_app(State(s): State<Server>, headers: HeaderMap, body: Bytes) -> Response {
    push(State(s), Path("app-state".to_owned()), headers, body).await
}
fn authorization(headers: &HeaderMap) -> String {
    headers
        .get("authorization")
        .map_or("<none>", |v| v.to_str().unwrap())
        .into()
}
async fn ws(
    State(s): State<Server>,
    headers: HeaderMap,
    uri: Uri,
    upgrade: WebSocketUpgrade,
) -> Response {
    assert_eq!(headers["authorization"], "Bearer secret");
    assert!(uri.query().is_none());
    let mut events = s.0.updates.subscribe();
    upgrade.on_upgrade(move |mut socket| async move {
        s.0.sockets.fetch_add(1, Ordering::SeqCst);
        loop {
            tokio::select! {
                message=events.recv()=>{
                    let Ok(message)=message else{break};
                    if message=="CLOSE"{let _=socket.send(Message::Close(None)).await;break;}
                    if socket.send(Message::Text(message.into())).await.is_err(){break;}
                }
                message=socket.recv()=>{if message.is_none(){break;}}
            }
        }
    })
}
/// Records revalidated providers; `fail` makes the next revalidation report an error.
#[derive(Default)]
struct Revalidations {
    sources: Mutex<Vec<SourceType>>,
    fail: AtomicBool,
}
#[async_trait]
impl crate::ProviderRevalidation for Revalidations {
    async fn revalidate(&self, source: SourceType) -> std::result::Result<(), String> {
        self.sources.lock().unwrap().push(source);
        if self.fail.load(Ordering::SeqCst) {
            Err("unreachable".into())
        } else {
            Ok(())
        }
    }
}
struct Rig {
    actor: Actor,
    server: Server,
    target: SyncTarget,
    connections: Arc<Connections>,
    revalidated: Arc<Revalidations>,
    _dir: tempfile::TempDir,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Rig {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Rig {
    async fn new(domains: SyncDomains) -> Self {
        let server = Server(Arc::new(ServerState {
            snapshot: Mutex::new("{\"version\":1,\"app_state\":{}}".into()),
            app: Mutex::new(None),
            requests: Mutex::new(vec![]),
            failed_push: AtomicBool::new(false),
            lost_reply: AtomicBool::new(false),
            playlist_put_race: Mutex::new(None),
            conditional_playlists: AtomicBool::new(false),
            not_modified: AtomicBool::new(false),
            block: AtomicBool::new(false),
            requested: Semaphore::new(0),
            release: Semaphore::new(0),
            updates: broadcast::channel(32).0,
            sockets: AtomicU64::new(0),
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = SyncTarget::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            " Bearer secret ",
        );
        let router = Router::new()
            .route("/v1/snapshot", get(snapshot))
            .route("/v1/state/app-state", get(app).put(push_app))
            .route("/v1/state/{ns}", put(push))
            .route("/v1/ws", get(ws))
            .with_state(server.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("test.db")).await.unwrap();
        let settings = Arc::new(SettingsStore::open(db.clone()).await.unwrap());
        settings
            .update(|s| {
                s.sync.server_target.clone_from(&target.server_target);
                s.sync.domains = domains;
            })
            .await
            .unwrap();
        let secrets = Arc::new(Secrets::new(Arc::new(
            ap_store::secrets::MemoryBackend::new().with(SecretAccount::SyncToken, "secret"),
        )));
        secrets.load().await;
        let backend = Arc::new(FakeBackend {
            events: broadcast::channel(32).0,
            position: AtomicI64::new(0),
        });
        let engine = Engine::spawn(EngineDeps {
            backends: vec![backend],
            persistence: Arc::new(Memory::default()),
            gate: Arc::new(Gate(watch::channel(()).0)),
        });
        engine.await_restored().await;
        let catalog = CatalogRepository::new(db.clone(), vec![]).await.unwrap();
        let playlists = PlaylistRepository::new(db.clone(), catalog.clone())
            .await
            .unwrap();
        let revalidated = Arc::new(Revalidations::default());
        let connections = Arc::new(Connections::default());
        let transfer = TransferService::new(db.clone(), connections.clone());
        let deps = SyncDeps {
            engine,
            db,
            settings,
            secrets,
            transfer,
            playlists,
            catalog,
            providers: revalidated.clone(),
            network: watch::channel(false).1,
        };
        let actor = Actor::new(
            deps,
            watch::channel(SyncUiState::default()).0,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        Self {
            actor,
            server,
            target,
            connections,
            revalidated,
            _dir: dir,
            task,
        }
    }
    fn snapshot(&self, value: impl std::fmt::Display) {
        *self.server.0.snapshot.lock().unwrap() = value.to_string();
    }
    async fn start(&mut self) {
        self.actor.command(Command::Start).await.unwrap();
    }
    fn pushes(&self, namespace: &str) -> Vec<JsonElement> {
        self.server
            .0
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.0 == format!("/v1/state/{namespace}"))
            .map(|r| JsonElement::parse(&r.2).unwrap())
            .collect()
    }
    async fn queue(&mut self, id: &str) {
        self.actor
            .deps
            .engine
            .set_queue(vec![song(id)], 0, ChangeOrigin::User, false);
        self.actor.deps.engine.flush().await;
        self.actor.observed.store(true, Ordering::SeqCst);
    }
}
fn domains() -> SyncDomains {
    SyncDomains {
        app_state: true,
        playlists: false,
        settings: false,
        provider_configuration: false,
    }
}
fn song(id: &str) -> Track {
    Track {
        url: Some(format!("http://localhost/{id}")),
        duration_ms: Some(60_000),
        ..Track::new(id, id, "Artist", SourceType::Jellyfin)
    }
}
fn json(raw: &str) -> JsonElement {
    JsonElement::parse(raw).unwrap()
}
fn state(id: &str) -> JsonElement {
    object([
        (
            "current_track",
            JsonElement::parse(&serde_json::to_string(&song(id)).unwrap()).unwrap(),
        ),
        (
            "queue",
            JsonElement::Array(vec![
                JsonElement::parse(&serde_json::to_string(&song(id)).unwrap()).unwrap(),
            ]),
        ),
        ("state", JsonElement::String("paused".into())),
        ("position", JsonElement::Number("10000".into())),
        ("volume", JsonElement::Number("73".into())),
        ("repeat_mode", JsonElement::String("all".into())),
        ("shuffle", JsonElement::Bool(false)),
    ])
}

#[test]
fn merge_matrix() {
    let base = SyncSignatures {
        remote: "old".into(),
        local: "old".into(),
    };
    for (local, remote, expected) in [
        ("old", "old", Step::Unchanged),
        ("new", "old", Step::Upload),
        ("old", "new", Step::Apply),
        ("new", "new", Step::Ask),
    ] {
        assert_eq!(
            playlist_merge::merge(true, false, local, remote, Some(&base)),
            expected
        );
    }
    assert_eq!(
        playlist_merge::merge(true, true, "old", "empty", Some(&base)),
        Step::Ask
    );
    assert_eq!(
        playlist_merge::merge(true, false, "a", "b", None),
        Step::Ask
    );
    assert_eq!(
        playlist_merge::merge(false, false, "empty", "b", None),
        Step::Apply
    );
}
#[tokio::test]
async fn transport_auth_normalization_304_and_exact_numbers() {
    let rig = Rig::new(domains()).await;
    let client = SyncClient::default();
    *rig.server.0.snapshot.lock().unwrap() =
        "{\"version\":2,\"playlists\":[{\"playlist\":{\"id\":\"n\",\"n\":1e3}}]}".into();
    let response = client
        .snapshot(&rig.target, Some(17))
        .await
        .unwrap()
        .unwrap();
    assert!(response.raw.contains("1e3"));
    assert!(response.data.to_string().contains("1e3"));
    {
        let requests = rig.server.0.requests.lock().unwrap();
        assert_eq!(requests[0].0, "/v1/snapshot?since_version=17");
        assert_eq!(requests[0].1, "Bearer secret");
    }
    rig.server.0.not_modified.store(true, Ordering::SeqCst);
    assert!(client.snapshot(&rig.target, None).await.unwrap().is_none());
    *rig.server.0.app.lock().unwrap() = Some("{\"version\":3,\"data\":{\"volume\":1e1}}".into());
    let response = client.app_state(&rig.target).await.unwrap().unwrap();
    assert_eq!(
        field(field(&response.data, "app_state"), "volume"),
        &JsonElement::Number("1e1".into())
    );
}
#[tokio::test]
async fn signature_fixture_payloads_survive_transport() {
    let rig = Rig::new(domains()).await;
    let fixtures = json(include_str!("../../../../fixtures/sync_signatures.json"));
    for fixture in field(&fixtures, "playlists").as_array().unwrap() {
        let raw = text(field(fixture, "input_text")).unwrap_or("null");
        *rig.server.0.snapshot.lock().unwrap() = format!("{{\"version\":1,\"playlists\":{raw}}}");
        let response = SyncClient::default()
            .snapshot(&rig.target, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            signatures::playlists(Some(field(&response.data, "playlists"))),
            text(field(fixture, "expected")).unwrap()
        );
    }
}
#[tokio::test]
async fn connect_conflict_cancel_and_explicit_resolution() {
    let mut rig = Rig::new(domains()).await;
    rig.snapshot(object([
        ("version", JsonElement::Number("1".into())),
        ("app_state", state("remote")),
    ]));
    rig.actor.command(Command::Connect).await.unwrap();
    assert!(rig.actor.state.borrow().conflict_pending);
    assert_eq!(rig.actor.state.borrow().status, CONFLICT);
    rig.dismiss().await;
    assert!(!rig.actor.state.borrow().confirmed);
    assert_eq!(rig.actor.state.borrow().status, "Sync connect cancelled.");
    rig.queue("local").await;
    rig.actor.command(Command::Local).await.unwrap();
    rig.actor.timers().await.unwrap();
    assert_eq!(rig.pushes("app-state"), [] as [ap_model::JsonElement; 0]);
    rig.actor.command(Command::Connect).await.unwrap();
    rig.answer(false).await;
    assert_eq!(
        rig.actor
            .deps
            .engine
            .queue()
            .borrow()
            .current()
            .unwrap()
            .track
            .id,
        "remote"
    );
    assert!(!rig.actor.state.borrow().conflict_pending);
}
#[tokio::test]
async fn startup_applies_paused_state_and_echo_guard() {
    let mut rig = Rig::new(domains()).await;
    rig.snapshot(object([
        ("version", JsonElement::Number("1".into())),
        ("app_state", state("remote")),
    ]));
    rig.start().await;
    assert_eq!(
        rig.actor
            .deps
            .engine
            .queue()
            .borrow()
            .current()
            .unwrap()
            .track
            .id,
        "remote"
    );
    assert_eq!(rig.actor.deps.engine.player().borrow().volume, 73);
    assert_eq!(rig.actor.deps.engine.position_ms(), 10000);
    rig.actor.observed.store(true, Ordering::SeqCst);
    rig.actor.command(Command::Local).await.unwrap();
    assert!(rig.actor.app_due.is_none());
    assert_eq!(rig.pushes("app-state"), [] as [ap_model::JsonElement; 0]);
    rig.actor.suppress_until = Instant::now();
    rig.actor.command(Command::Local).await.unwrap();
    rig.actor.timers().await.unwrap();
    assert_eq!(rig.pushes("app-state").len(), 1);
}
#[tokio::test]
async fn startup_never_replaces_active_playback() {
    let mut rig = Rig::new(domains()).await;
    rig.queue("local").await;
    rig.actor.deps.engine.play(ChangeOrigin::User);
    rig.actor.deps.engine.flush().await;
    rig.snapshot(object([
        ("version", JsonElement::Number("1".into())),
        ("app_state", state("remote")),
    ]));
    rig.start().await;
    assert_eq!(
        rig.actor
            .deps
            .engine
            .queue()
            .borrow()
            .current()
            .unwrap()
            .track
            .id,
        "local"
    );
    assert_eq!(rig.pushes("app-state").len(), 1);
}
#[tokio::test]
async fn startup_fetch_does_not_overwrite_concurrent_local_change() {
    let mut rig = Rig::new(domains()).await;
    rig.snapshot(object([
        ("version", JsonElement::Number("1".into())),
        ("app_state", state("remote")),
    ]));
    rig.server.0.block.store(true, Ordering::SeqCst);
    let engine = rig.actor.deps.engine.clone();
    let server = rig.server.clone();
    let revisions = rig.actor.revisions.clone();
    let edit = tokio::spawn(async move {
        server.0.requested.acquire().await.unwrap().forget();
        engine.set_queue(vec![song("during")], 0, ChangeOrigin::User, false);
        engine.flush().await;
        revisions.fetch_add(1, Ordering::SeqCst);
        server.0.release.add_permits(1);
    });
    rig.start().await;
    edit.await.unwrap();
    assert_eq!(
        rig.actor
            .deps
            .engine
            .queue()
            .borrow()
            .current()
            .unwrap()
            .track
            .id,
        "during"
    );
}
#[tokio::test]
async fn empty_restore_does_not_push_but_later_clear_does() {
    let mut rig = Rig::new(domains()).await;
    rig.start().await;
    rig.actor.command(Command::Local).await.unwrap();
    assert!(rig.actor.app_due.is_none());
    rig.queue("local").await;
    rig.actor.command(Command::Local).await.unwrap();
    rig.actor.timers().await.unwrap();
    assert_eq!(rig.pushes("app-state").len(), 1);
    rig.actor
        .deps
        .engine
        .set_queue(vec![], 0, ChangeOrigin::User, false);
    rig.actor.deps.engine.flush().await;
    rig.actor.app_last = None;
    rig.actor.command(Command::Local).await.unwrap();
    rig.actor.timers().await.unwrap();
    assert_eq!(rig.pushes("app-state").len(), 2);
    assert_eq!(
        field(
            field(rig.pushes("app-state").last().unwrap(), "data"),
            "queue"
        ),
        &JsonElement::Null
    );
}
#[tokio::test]
async fn target_edits_do_not_redirect_confirmed_account() {
    let mut rig = Rig::new(domains()).await;
    rig.start().await;
    rig.actor
        .deps
        .settings
        .update(|s| s.sync.server_target = "http://127.0.0.1:1".into())
        .await
        .unwrap();
    rig.actor
        .deps
        .secrets
        .set(SecretAccount::SyncToken, Some("different".into()))
        .await
        .unwrap();
    rig.queue("local").await;
    rig.actor.command(Command::Local).await.unwrap();
    rig.actor.timers().await.unwrap();
    assert_eq!(rig.pushes("app-state").len(), 1);
    assert!(
        rig.server
            .0
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.1 == "Bearer secret")
    );
}
#[tokio::test]
async fn rollback_clears_all_bases_and_resets_cursor() {
    let mut rig = Rig::new(domains()).await;
    let target = rig.target.clone();
    rig.actor
        .record(SyncDomain::Playlists, &target, "r".into(), "l".into())
        .await
        .unwrap();
    let key = target.key();
    rig.actor
        .deps
        .db
        .call(move |c| sync_state::record_version(c, &key, 100))
        .await
        .unwrap();
    rig.actor.cursor = 100;
    rig.actor
        .apply_snapshot(&json("{\"version\":2}"), &target, Apply::default())
        .await
        .unwrap();
    assert_eq!(rig.actor.cursor, 2);
    assert!(
        rig.actor
            .base(SyncDomain::Playlists, &target)
            .await
            .unwrap()
            .is_none()
    );
}
#[tokio::test]
async fn provider_config_import_merges_url_without_secrets() {
    let mut d = domains();
    d.app_state = false;
    d.provider_configuration = true;
    let mut rig = Rig::new(d).await;
    let mut original = StoredConnection::new(SourceType::Jellyfin);
    original.token = Some("keep-secret".into());
    rig.connections.put(original).await.unwrap();
    rig.snapshot(json(
        "{\"version\":1,\"provider_configuration\":{\"jellyfin\":{\"base_url\":\"http://new\"}}}",
    ));
    rig.start().await;
    let connections = rig.connections.snapshot().await.unwrap();
    let imported = &connections[&SourceType::Jellyfin];
    assert_eq!(imported.server_url.as_deref(), Some("http://new"));
    assert_eq!(imported.token.as_deref(), Some("keep-secret"));
}
#[tokio::test]
async fn settings_three_way_conflict_and_camel_fallback() {
    let mut d = domains();
    d.app_state = false;
    d.settings = true;
    let mut rig = Rig::new(d).await;
    let target = rig.target.clone();
    rig.actor.apply_snapshot(&json("{\"version\":1,\"settings\":{\"audioNormalizationEnabled\":true,\"audioNormalizationStrictMode\":true}}"),&target,Apply::default()).await.unwrap();
    assert!(rig.actor.deps.settings.get().player.normalization_strict);
    rig.actor
        .deps
        .settings
        .update(|s| s.player.normalization_enabled = false)
        .await
        .unwrap();
    rig.actor.apply_snapshot(&json("{\"version\":2,\"settings\":{\"audio_normalization_enabled\":true,\"audio_normalization_strict_mode\":false}}"),&target,Apply{merge:true,..Apply::default()}).await.unwrap();
    assert!(rig.actor.state.borrow().conflict_pending);
    assert!(!rig.actor.deps.settings.get().player.normalization_enabled);
}
#[tokio::test]
async fn realtime_playlist_confirmation_pauses_and_cancel_keeps_pause() {
    let mut d = domains();
    d.app_state = false;
    d.playlists = true;
    let mut rig = Rig::new(d).await;
    let target = rig.target.clone();
    rig.actor
        .deps
        .playlists
        .create("Local", ap_model::PlaylistType::Standard)
        .await
        .unwrap();
    rig.actor
        .apply_snapshot(
            &json("{\"version\":1,\"playlists\":[]}"),
            &target,
            Apply {
                realtime: true,
                ..Apply::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(rig.actor.state.borrow().status, PAUSED);
    assert!(rig.actor.state.borrow().playlist_sync_paused);
    rig.dismiss().await;
    assert!(rig.actor.state.borrow().playlist_sync_paused);
    assert!(!rig.actor.state.borrow().playlist_confirmation_required);
    rig.answer(true).await;
    assert!(rig.actor.state.borrow().playlist_sync_paused);
    assert_eq!(rig.pushes("playlists"), [] as [JsonElement; 0]);
    rig.snapshot(playlists_snapshot(1, json("[]")));
    rig.actor.command(Command::Pull).await.unwrap();
    rig.answer(true).await;
    assert!(!rig.actor.state.borrow().playlist_sync_paused);
    assert_eq!(rig.pushes("playlists").len(), 1);
}
#[tokio::test]
async fn websocket_filters_messages_and_authenticates_header() {
    let rig = Rig::new(domains()).await;
    let mut socket = SyncClient::default().updates(&rig.target).await.unwrap();
    rig.server
        .0
        .updates
        .send("{\"event_type\":\"ping\",\"namespace\":\"settings\"}".into())
        .unwrap();
    rig.server
        .0
        .updates
        .send("{\"event_type\":\"state_updated\",\"namespace\":\"app_state\",\"version\":4}".into())
        .unwrap();
    assert_eq!(
        crate::client::next_update(&mut socket)
            .await
            .unwrap()
            .unwrap()
            .version,
        Some(4)
    );
}
#[tokio::test]
async fn realtime_app_fetch_falls_back_and_ignores_self_events() {
    let mut rig = Rig::new(domains()).await;
    rig.start().await;
    rig.snapshot(object([
        ("version", JsonElement::Number("2".into())),
        ("app_state", state("realtime")),
    ]));
    let event = SyncUpdate {
        namespace: "app_state".into(),
        version: Some(2),
        source_client_id: None,
    };
    rig.actor.receive(event.clone()).await.unwrap();
    assert_eq!(
        rig.actor
            .deps
            .engine
            .queue()
            .borrow()
            .current()
            .unwrap()
            .track
            .id,
        "realtime"
    );
    let count = rig.server.0.requests.lock().unwrap().len();
    rig.actor
        .receive(SyncUpdate {
            version: Some(3),
            source_client_id: Some(rig.actor.deps.settings.get().sync.client_id),
            ..event
        })
        .await
        .unwrap();
    assert_eq!(rig.server.0.requests.lock().unwrap().len(), count);
}
#[tokio::test]
async fn failed_domain_push_retries_after_snapshot_merge() {
    let mut d = domains();
    d.app_state = false;
    d.settings = true;
    let mut rig = Rig::new(d).await;
    rig.start().await;
    let target = rig.target.clone();
    rig.actor
        .deps
        .settings
        .update(|s| s.player.normalization_enabled = true)
        .await
        .unwrap();
    rig.server.0.failed_push.store(true, Ordering::SeqCst);
    assert!(!rig.actor.push_domain(1, &target, None).await.unwrap());
    assert!(rig.actor.domains[1].reconcile);
    assert!(rig.actor.domains[1].due.is_some());
    rig.server.0.failed_push.store(false, Ordering::SeqCst);
    rig.actor.domains[1].last = None;
    rig.actor.domains[1].due = Some(Instant::now());
    let (tx, rx) = watch::channel(true);
    rig.actor.deps.network = rx;
    rig.actor.socket_due = None;
    rig.actor.timers().await.unwrap();
    drop(tx);
    assert_eq!(rig.pushes("settings").len(), 2);
    assert!(!rig.actor.domains[1].reconcile);
    let requests = rig.server.0.requests.lock().unwrap();
    assert_eq!(requests[requests.len() - 2].0, "/v1/snapshot");
}
#[tokio::test(start_paused = true)]
async fn backoff_only_resets_after_stable_socket_and_is_network_gated() {
    let mut rig = Rig::new(domains()).await;
    for expected in [1, 2, 4, 8, 16, 32, 60, 60] {
        rig.actor.opened_at = Some(Instant::now());
        rig.actor.socket_failed();
        let delay = rig.actor.socket_due.unwrap() - Instant::now();
        assert!(delay >= Duration::from_millis(expected * 750));
        assert!(delay <= Duration::from_secs(expected));
    }
    rig.actor.opened_at = Some(Instant::now() - Duration::from_secs(31));
    rig.actor.socket_failed();
    assert_eq!(rig.actor.socket_backoff, Duration::from_secs(2));
    rig.actor.set_confirmed(Some(rig.target.clone()));
    rig.actor.socket_due = Some(Instant::now());
    rig.actor.timers().await.unwrap();
    assert_eq!(rig.server.0.sockets.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn app_push_throttles_exact_seek_and_pause_without_heartbeat() {
    let mut rig = Rig::new(domains()).await;
    rig.start().await;
    rig.queue("local").await;
    rig.actor.command(Command::Local).await.unwrap();
    rig.actor.timers().await.unwrap();
    assert_eq!(rig.pushes("app-state").len(), 1);
    rig.actor.deps.engine.seek(17_123, ChangeOrigin::User);
    rig.actor.deps.engine.pause(ChangeOrigin::User);
    rig.actor.deps.engine.flush().await;
    // Pause after real network/DB setup: otherwise idle HTTP timers can auto-advance while
    // the dedicated SQLite thread is completing a barrier.
    tokio::time::pause();
    rig.actor.command(Command::Local).await.unwrap();
    rig.actor.timers().await.unwrap();
    assert_eq!(rig.pushes("app-state").len(), 1);
    tokio::time::advance(MIN_PUSH).await;
    rig.actor.timers().await.unwrap();
    let pushes = rig.pushes("app-state");
    assert_eq!(pushes.len(), 2);
    assert_eq!(
        field(field(&pushes[1], "data"), "position").as_long_lenient(),
        Some(17_123)
    );
    assert_eq!(
        text(field(field(&pushes[1], "data"), "state")),
        Some("paused")
    );
    tokio::time::advance(Duration::from_secs(120)).await;
    rig.actor.timers().await.unwrap();
    assert_eq!(rig.pushes("app-state").len(), 2);
}

#[tokio::test]
async fn engine_observer_ignores_sync_restore_and_observes_remote_nonempty_queue() {
    let rig = Rig::new(domains()).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let revisions = Arc::new(AtomicU64::new(0));
    let observed = Arc::new(AtomicBool::new(false));
    let task = observe(
        &rig.actor.deps,
        tx.downgrade(),
        revisions.clone(),
        observed.clone(),
    );
    rig.actor
        .deps
        .engine
        .set_queue(vec![song("remote")], 0, ChangeOrigin::Sync, false);
    rig.actor.deps.engine.set_volume(20, ChangeOrigin::Restore);
    rig.actor.deps.engine.set_volume(21, ChangeOrigin::User);
    rig.actor.deps.engine.flush().await;
    let command = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(command, Command::Local));
    assert_eq!(revisions.load(Ordering::SeqCst), 1);
    assert!(observed.load(Ordering::SeqCst));
    assert!(rx.try_recv().is_err());
    task.abort();
}

#[tokio::test]
async fn playlist_wire_base_and_local_base_make_repeat_pull_idempotent() {
    let mut d = domains();
    d.app_state = false;
    d.playlists = true;
    let mut rig = Rig::new(d).await;
    let target = rig.target.clone();
    let fixtures = json(include_str!("../../../../fixtures/sync_signatures.json"));
    let sample = &field(&fixtures, "playlists").as_array().unwrap()[3];
    let remote = json(text(field(sample, "input_text")).unwrap());
    let snapshot = object([
        ("version", JsonElement::Number("3".into())),
        ("playlists", remote.clone()),
    ]);
    rig.actor
        .apply_snapshot(&snapshot, &target, Apply::default())
        .await
        .unwrap();
    let rows = rig.actor.deps.playlists.list().await.unwrap();
    assert_eq!(rows.len(), 1);
    let base = rig
        .actor
        .base(SyncDomain::Playlists, &target)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(base.remote, signatures::playlists(Some(&remote)));
    assert_eq!(
        base.local,
        signatures::playlists(Some(
            &rig.actor
                .deps
                .transfer
                .export_playlists_json()
                .await
                .unwrap()
        ))
    );
    rig.actor
        .apply_snapshot(&snapshot, &target, Apply::default())
        .await
        .unwrap();
    assert!(!rig.actor.state.borrow().playlist_sync_paused);
    assert_eq!(rig.actor.deps.playlists.list().await.unwrap(), rows);
    assert_eq!(rig.pushes("playlists"), [] as [ap_model::JsonElement; 0]);
}

#[tokio::test]
async fn realtime_socket_open_fetches_snapshot_before_pending_domain_retry() {
    let mut d = domains();
    d.app_state = false;
    d.settings = true;
    let mut rig = Rig::new(d).await;
    rig.start().await;
    let target = rig.target.clone();
    rig.actor
        .deps
        .settings
        .update(|s| s.player.normalization_enabled = true)
        .await
        .unwrap();
    rig.server.0.failed_push.store(true, Ordering::SeqCst);
    assert!(!rig.actor.push_domain(1, &target, None).await.unwrap());
    rig.server.0.failed_push.store(false, Ordering::SeqCst);
    rig.actor.domains[1].last = None;
    let (online, rx) = watch::channel(true);
    rig.actor.deps.network = rx;
    rig.actor.socket_due = Some(Instant::now());
    rig.actor.timers().await.unwrap();
    assert!(rig.actor.state.borrow().realtime_connected);
    assert_eq!(rig.pushes("settings").len(), 2);
    rig.server.0.updates.send("CLOSE".into()).unwrap();
    assert!(
        socket_update(&mut rig.actor.socket)
            .await
            .unwrap()
            .is_none()
    );
    rig.actor.socket_failed();
    assert!(!rig.actor.state.borrow().realtime_connected);
    rig.actor.socket_due = Some(Instant::now());
    rig.actor.timers().await.unwrap();
    assert_eq!(rig.server.0.sockets.load(Ordering::SeqCst), 2);
    assert!(rig.actor.state.borrow().realtime_connected);
    drop(online);
}

#[test]
fn target_debug_redacts_credentials() {
    assert!(
        !format!("{:?}", SyncTarget::new("example.com", "sensitive-token"))
            .contains("sensitive-token")
    );
}

#[tokio::test]
async fn provider_url_change_revalidates_once_and_publishes_import_summary() {
    let mut d = domains();
    d.app_state = false;
    d.provider_configuration = true;
    let mut rig = Rig::new(d).await;
    let mut jellyfin = StoredConnection::new(SourceType::Jellyfin);
    jellyfin.server_url = Some("http://old".into());
    jellyfin.token = Some("keep-secret".into());
    rig.connections.put(jellyfin).await.unwrap();
    rig.revalidated.fail.store(true, Ordering::SeqCst);
    let snapshot = json(
        "{\"version\":1,\"provider_configuration\":{\"jellyfin\":{\"base_url\":\"http://new\"},\"plex\":{\"base_url\":\"http://plex\"}}}",
    );
    let target = rig.target.clone();
    assert!(
        rig.actor
            .apply_snapshot(&snapshot, &target, Apply::default())
            .await
            .unwrap()
    );
    assert_eq!(
        *rig.revalidated.sources.lock().unwrap(),
        [SourceType::Jellyfin, SourceType::Plex]
    );
    let status = rig.actor.state.borrow().import_status.clone().unwrap();
    assert!(status.starts_with("Sync import complete."), "{status}");
    assert!(status.contains("Provider refresh failed: JELLYFIN: unreachable"));
    assert!(status.contains("Provider refresh failed: PLEX: unreachable"));
    // Sync status stays about transport; the import summary has its own line.
    assert_eq!(rig.actor.state.borrow().status, "Sync idle");
    rig.actor
        .apply_snapshot(&snapshot, &target, Apply::default())
        .await
        .unwrap();
    assert_eq!(rig.revalidated.sources.lock().unwrap().len(), 2);
    let connections = rig.connections.snapshot().await.unwrap();
    assert_eq!(
        connections[&SourceType::Jellyfin].token.as_deref(),
        Some("keep-secret")
    );
}

#[tokio::test]
async fn import_failure_reports_import_status_and_still_records_version() {
    let mut d = domains();
    d.app_state = false;
    d.playlists = true;
    let mut rig = Rig::new(d).await;
    rig.snapshot("{\"version\":7,\"playlists\":[{\"playlist\":{\"id\":\"broken\"}}]}");
    rig.actor.command(Command::Pull).await.unwrap();
    let status = rig.actor.state.borrow().import_status.clone().unwrap();
    assert!(status.starts_with("Sync import failed: "), "{status}");
    // Not applied: no "Sync pull complete." over the failed import.
    assert_eq!(rig.actor.state.borrow().status, "Sync idle");
    assert_eq!(
        rig.actor.deps.playlists.list().await.unwrap(),
        [] as [ap_store::playlists::PlaylistRecord; 0]
    );
    assert_eq!(rig.actor.cursor, 7);
    let key = rig.target.key();
    assert_eq!(
        rig.actor
            .deps
            .db
            .call(move |c| sync_state::version(c, &key))
            .await
            .unwrap(),
        Some(7)
    );
}

#[tokio::test]
async fn client_matches_android_transport_edge_cases() {
    let rig = Rig::new(domains()).await;
    let client = SyncClient::default();
    let anonymous = SyncTarget::new(&rig.target.server_target, "  ");
    client.snapshot(&anonymous, None).await.unwrap();
    assert_eq!(rig.server.0.requests.lock().unwrap()[0].1, "<none>");
    *rig.server.0.app.lock().unwrap() = Some("{\"version\":3,\"data\":[]}".into());
    assert!(client.app_state(&rig.target).await.unwrap().is_none());
    *rig.server.0.app.lock().unwrap() = Some("{\"data\":{\"volume\":5}}".into());
    let wrapped = client.app_state(&rig.target).await.unwrap().unwrap();
    assert_eq!(wrapped.data.to_string(), "{\"app_state\":{\"volume\":5}}");
    rig.snapshot("[]");
    assert!(matches!(
        client.snapshot(&rig.target, None).await,
        Err(SyncError::InvalidResponse)
    ));
    assert!(matches!(
        client.snapshot(&SyncTarget::new(" ", "x"), None).await,
        Err(SyncError::TargetNotSet)
    ));
    assert_eq!(
        SyncUpdate::parse(
            "{\"event_type\":\"state_updated\",\"namespace\":\"settings\",\"version\":\"5\",\"source_client_id\":9}"
        ),
        Some(SyncUpdate {
            namespace: "settings".into(),
            version: Some(5),
            source_client_id: Some("9".into()),
        })
    );
    assert_eq!(
        SyncUpdate::parse("{\"event_type\":\"state_updated\",\"namespace\":\"x\",\"version\":6.0}")
            .unwrap()
            .version,
        Some(6)
    );
    assert!(SyncUpdate::parse("{\"event_type\":\"state_updated\"}").is_none());
    assert!(SyncUpdate::parse("[1]").is_none());
}

#[tokio::test]
async fn failed_connect_keeps_previous_account_realtime() {
    let mut rig = Rig::new(domains()).await;
    rig.start().await;
    let confirmed = rig.actor.confirmed.clone();
    assert!(confirmed.is_some());
    rig.actor
        .deps
        .settings
        .update(|s| s.sync.server_target = "http://127.0.0.1:1".into())
        .await
        .unwrap();
    rig.actor.socket_due = None;
    assert!(rig.actor.command(Command::Connect).await.is_err());
    assert_eq!(rig.actor.confirmed, confirmed);
    assert!(rig.actor.socket_due.is_some());
}

#[tokio::test]
async fn realtime_fetch_and_push_failures_do_not_report_transport_status() {
    let mut rig = Rig::new(domains()).await;
    rig.start().await;
    assert_eq!(rig.actor.state.borrow().status, "Sync pull complete.");
    rig.snapshot("not json");
    rig.actor
        .receive(SyncUpdate {
            namespace: "app_state".into(),
            version: Some(9),
            source_client_id: None,
        })
        .await
        .unwrap();
    rig.server.0.failed_push.store(true, Ordering::SeqCst);
    rig.queue("local").await;
    rig.actor.command(Command::Local).await.unwrap();
    rig.actor.timers().await.unwrap();
    assert_eq!(rig.pushes("app-state").len(), 1);
    assert!(rig.actor.app_last.is_some());
    assert_eq!(rig.actor.state.borrow().status, "Sync pull complete.");
}

fn songs(ids: &[&str]) -> Vec<Track> {
    ids.iter().map(|id| song(id)).collect()
}
fn link_item(index: i64, first: (&str, &str), second: (&str, &str)) -> JsonElement {
    json(&format!(
        r#"{{"index":{index},"first_source":"{}","first_track_id":"{}","second_source":"{}","second_track_id":"{}"}}"#,
        first.0, first.1, second.0, second.1
    ))
}
fn jellyfin_link(index: i64, first: &str, second: &str) -> JsonElement {
    link_item(index, ("jellyfin", first), ("jellyfin", second))
}
/// What another device stores. `links` is left out by a client that does not know song pairs.
fn paired_state(current: &str, queue: &[&str], links: Option<Vec<JsonElement>>) -> JsonElement {
    let mut data = json(r#"{"state":"paused","shuffle":false,"repeat_mode":"off"}"#);
    if let JsonElement::Object(map) = &mut data {
        let wire = |value: String| json(&value);
        map.insert(
            "current_track".into(),
            wire(serde_json::to_string(&song(current)).unwrap()),
        );
        map.insert(
            "queue".into(),
            wire(serde_json::to_string(&songs(queue)).unwrap()),
        );
        if let Some(links) = links {
            map.insert("queue_links".into(), JsonElement::Array(links));
        }
    }
    data
}
fn app_snapshot(version: i64, app_state: JsonElement) -> JsonElement {
    object([
        ("version", JsonElement::Number(version.to_string())),
        ("app_state", app_state),
    ])
}
impl Rig {
    fn queue_state(&self) -> QueueState {
        self.actor.deps.engine.queue().borrow().clone()
    }
    async fn linked_queue(&mut self, ids: &[&str], links: &[usize]) {
        self.actor.deps.engine.set_queue_linked(
            songs(ids),
            links.iter().copied().collect(),
            0,
            ChangeOrigin::User,
            false,
        );
        self.actor.deps.engine.flush().await;
        self.actor.observed.store(true, Ordering::SeqCst);
    }
    async fn push_queue(&mut self) -> JsonElement {
        self.actor.app_last = None;
        self.actor.suppress_until = Instant::now();
        self.actor.command(Command::Local).await.unwrap();
        self.actor.timers().await.unwrap();
        field(self.pushes("app-state").last().unwrap(), "data").clone()
    }
    /// Merges `snapshot` as a reconnect or a retry does.
    async fn merge(&mut self, snapshot: &JsonElement) {
        let target = self.target.clone();
        // An echo guard or throttle must not be what keeps a push away.
        self.actor.suppress_until = Instant::now();
        self.actor.app_last = None;
        self.actor
            .apply_snapshot(
                snapshot,
                &target,
                Apply {
                    merge: true,
                    ..Apply::default()
                },
            )
            .await
            .unwrap();
    }
}

#[test]
fn queue_links_drop_items_that_do_not_match_queue() {
    let spotify = Track::new("spotify:track:s", "S", "Artist", SourceType::Spotify);
    let queue = [song("one"), song("two"), spotify, song("one")];
    let data = |links: Vec<JsonElement>| object([("queue_links", JsonElement::Array(links))]);
    let one_two = || jellyfin_link(0, "one", "two");
    let two_s = || link_item(1, ("jellyfin", "two"), ("spotify", "s"));
    let mut without_index = jellyfin_link(0, "one", "two");
    if let JsonElement::Object(map) = &mut without_index {
        map.shift_remove("index");
    }
    let links = data(vec![
        two_s(),
        one_two(),
        jellyfin_link(0, "two", "one"),
        jellyfin_link(2, "one", "two"),
        link_item(1, ("jellyfin", "two"), ("plex", "s")),
        // No next entry, and no entry at all.
        jellyfin_link(3, "one", "two"),
        jellyfin_link(9, "one", "two"),
        jellyfin_link(-1, "one", "two"),
        without_index,
        JsonElement::String("broken".into()),
    ]);
    let decode = |data: &JsonElement, queue: &[Track]| {
        queue_links::decode(data, |i| Some((i, queue.get(i)?, queue.get(i + 1)?)))
    };
    assert_eq!(decode(&links, &queue), Some([0, 1].into()));
    assert_eq!(decode(&links, &[]), Some([].into()));
    assert_eq!(
        decode(&data(vec![jellyfin_link(0, "one", "other")]), &queue),
        Some([].into())
    );
    // Missing is not the same as empty.
    assert_eq!(decode(&object([]), &queue), None);
    assert_eq!(
        decode(&object([("queue_links", JsonElement::Null)]), &queue),
        None
    );

    let state = ap_model::QueueOps::replace_linked(
        &QueueState::default(),
        queue.to_vec(),
        &[0, 1].into(),
        ap_model::queue::Start {
            index: 0,
            random: false,
            at_block_head: false,
        },
        &mut rand::rng(),
    );
    assert_eq!(
        queue_links::encode(&state).to_string(),
        JsonElement::Array(vec![one_two(), two_s()]).to_string()
    );
}
#[tokio::test]
async fn empty_queue_links_are_sent_for_unpaired_queue() {
    let mut rig = Rig::new(domains()).await;
    rig.start().await;
    rig.linked_queue(&["one", "two"], &[]).await;
    let unpaired = rig.push_queue().await;
    assert_eq!(field(&unpaired, "queue_links"), &JsonElement::Array(vec![]));
    rig.linked_queue(&["one", "two", "three"], &[1]).await;
    let paired = rig.push_queue().await;
    assert_eq!(
        field(&paired, "queue_links"),
        &JsonElement::Array(vec![jellyfin_link(1, "two", "three")])
    );
    let expected = signatures::app_state(
        Some(&song("one")),
        &songs(&["one", "two", "three"]),
        Some(false),
        "off",
        &[1],
        None,
    );
    let base = rig
        .actor
        .base(SyncDomain::AppState, &rig.target)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(base.remote, expected);
    assert_eq!(base.local, rig.actor.local_signature());
    // Without a queue there are no links to send.
    rig.linked_queue(&[], &[]).await;
    let cleared = rig.push_queue().await;
    assert!(!cleared.as_object().unwrap().contains_key("queue_links"));
}
#[tokio::test]
async fn remote_queue_with_links_is_applied_as_blocks() {
    let mut rig = Rig::new(domains()).await;
    let links = || Some(vec![jellyfin_link(0, "one", "two")]);
    let state = paired_state("two", &["one", "two", "three"], links());
    assert!(rig.actor.apply_app(&state, false).await.unwrap());
    let queue = rig.queue_state();
    assert_eq!(queue.links(), [0].into());
    // A later song of a block is resumed, not restarted from the head.
    assert_eq!(queue.cursor, 1);
    // The current song is not in the queue: it goes first and the links move with their songs.
    let state = paired_state("three", &["one", "two"], links());
    assert!(rig.actor.apply_app(&state, false).await.unwrap());
    let queue = rig.queue_state();
    assert_eq!(
        queue
            .entries
            .iter()
            .map(|e| &*e.track.id)
            .collect::<Vec<_>>(),
        ["three", "one", "two"]
    );
    assert_eq!(queue.links(), [1].into());
    assert_eq!(queue.cursor, 0);
    assert_eq!(rig.actor.local_signature(), remote_signature(&state));
}
#[tokio::test]
async fn old_client_queue_with_same_tracks_keeps_local_links() {
    let mut rig = Rig::new(domains()).await;
    rig.start().await;
    let ids = ["one", "two", "three"];
    rig.linked_queue(&ids, &[0]).await;
    rig.push_queue().await;
    let before = rig.queue_state();
    let snapshot = app_snapshot(5, paired_state("one", &ids, None));
    rig.merge(&snapshot).await;
    assert_eq!(rig.queue_state().content_version, before.content_version);
    assert_eq!(rig.queue_state().links(), [0].into());
    rig.merge(&snapshot).await;
    // Another current song moves within the same queue, so the links still hold.
    let snapshot = app_snapshot(6, paired_state("three", &ids, None));
    rig.merge(&snapshot).await;
    rig.merge(&snapshot).await;
    assert_eq!(rig.queue_state().links(), [0].into());
    assert_eq!(rig.queue_state().current().unwrap().track.id, "three");
    assert_eq!(rig.pushes("app-state").len(), 1);
    // The same songs with other details still are the same songs.
    let mut renamed = paired_state("three", &ids, None);
    if let JsonElement::Object(map) = &mut renamed {
        let mut tracks = songs(&ids);
        tracks[1].title = "Two (Remastered)".into();
        map.insert(
            "queue".into(),
            json(&serde_json::to_string(&tracks).unwrap()),
        );
    }
    rig.merge(&app_snapshot(7, renamed)).await;
    let queue = rig.queue_state();
    assert_eq!(queue.entries[1].track.title, "Two (Remastered)");
    assert_eq!(queue.links(), [0].into());
    // Other tracks have nothing to do with the local links.
    rig.merge(&app_snapshot(8, paired_state("one", &["one", "two"], None)))
        .await;
    assert_eq!(rig.queue_state().links(), [].into());
}
#[tokio::test]
async fn empty_links_for_same_tracks_removes_local_links() {
    let mut rig = Rig::new(domains()).await;
    rig.linked_queue(&["one", "two"], &[0]).await;
    let state = paired_state("one", &["one", "two"], Some(vec![]));
    assert!(rig.actor.apply_app(&state, false).await.unwrap());
    let queue = rig.queue_state();
    assert_eq!(queue.links(), [].into());
    assert_eq!(
        queue
            .entries
            .iter()
            .map(|e| &*e.track.id)
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
}
#[tokio::test]
async fn applying_linked_queue_is_not_pushed_back() {
    let mut rig = Rig::new(domains()).await;
    let snapshot = app_snapshot(
        1,
        paired_state(
            "two",
            &["one", "two"],
            Some(vec![jellyfin_link(0, "one", "two")]),
        ),
    );
    rig.snapshot(&snapshot);
    rig.start().await;
    rig.actor.observed.store(true, Ordering::SeqCst);
    let applied = rig.queue_state();
    assert_eq!(applied.links(), [0].into());
    let signature = signatures::app_state(
        Some(&song("two")),
        &songs(&["one", "two"]),
        Some(false),
        "off",
        &[0],
        None,
    );
    let base = rig
        .actor
        .base(SyncDomain::AppState, &rig.target)
        .await
        .unwrap();
    assert_eq!(
        base,
        Some(SyncSignatures {
            remote: signature.clone(),
            local: signature,
        })
    );
    rig.merge(&snapshot).await;
    assert_eq!(rig.queue_state().content_version, applied.content_version);
    assert_eq!(rig.pushes("app-state"), [] as [JsonElement; 0]);
}

#[test]
fn queue_state_fixture() {
    let fixtures = json(include_str!("../../../../fixtures/queue_state.json"));
    let cases = field(&fixtures, "cases").as_array().unwrap();
    assert_ne!(cases.len(), 0, "fixture has no cases");
    for case in cases {
        let name = text(field(case, "name")).unwrap();
        let data = json(text(field(case, "app_state_text")).unwrap());
        let queue = decode_queue(&data);
        let links = queue.links(&data).map(|links| {
            let index = |i: usize| JsonElement::Number(i.to_string());
            JsonElement::Array(links.into_iter().map(index).collect())
        });
        assert_eq!(
            links.as_ref().unwrap_or(&JsonElement::Null),
            field(case, "links"),
            "links of {name}"
        );
        let index = queue
            .current_index(&data)
            .map_or(JsonElement::Null, |i| JsonElement::Number(i.to_string()));
        assert_eq!(&index, field(case, "current_index"), "index of {name}");
        assert_eq!(
            Some(&*remote_signature(&data)),
            text(field(case, "signature")),
            "signature of {name}"
        );
    }
}
/// `paired_state` without links from a sender that names the position of the current song.
fn indexed_state(current: &str, queue: &[&str], index: usize) -> JsonElement {
    let mut state = paired_state(current, queue, Some(vec![]));
    if let JsonElement::Object(map) = &mut state {
        let index = JsonElement::Number(index.to_string());
        map.insert("current_queue_index".into(), index);
    }
    state
}
#[tokio::test]
async fn position_of_a_repeated_current_song_is_sent() {
    let mut rig = Rig::new(domains()).await;
    rig.start().await;
    rig.linked_queue(&["a", "b", "a"], &[]).await;
    let index = |payload: &JsonElement| {
        payload
            .as_object()
            .unwrap()
            .get("current_queue_index")
            .cloned()
    };
    let number = |n: &str| Some(JsonElement::Number(n.into()));
    assert_eq!(index(&rig.push_queue().await), number("0"));
    let last = rig.queue_state().entries[2].uid;
    rig.actor.deps.engine.jump_to_uid(last);
    rig.actor.deps.engine.flush().await;
    let payload = rig.push_queue().await;
    assert_eq!(index(&payload), number("2"));
    assert_eq!(rig.actor.local_signature(), remote_signature(&payload));
    let single = rig.queue_state().entries[1].uid;
    rig.actor.deps.engine.jump_to_uid(single);
    rig.actor.deps.engine.flush().await;
    assert_eq!(index(&rig.push_queue().await), None);
}
#[tokio::test]
async fn repeated_song_resumes_at_the_copy_that_plays_on_the_other_device() {
    let mut rig = Rig::new(domains()).await;
    let queue = ["a", "b", "a", "c"];
    let copy = |version, index| app_snapshot(version, indexed_state("a", &queue, index));
    rig.snapshot(copy(1, 2));
    rig.start().await;
    rig.actor.observed.store(true, Ordering::SeqCst);
    assert_eq!(rig.queue_state().cursor, 2);
    // The same songs, but another copy plays.
    let snapshot = copy(2, 0);
    rig.merge(&snapshot).await;
    let applied = rig.queue_state();
    assert_eq!(applied.cursor, 0);
    let base = rig.actor.base(SyncDomain::AppState, &rig.target).await;
    let base = base.unwrap().unwrap();
    assert_eq!(base.remote, base.local);
    rig.merge(&snapshot).await;
    assert_eq!(rig.queue_state().content_version, applied.content_version);
    assert_eq!(rig.pushes("app-state"), [] as [JsonElement; 0]);
    // An older app names no position: the first copy as before, or the one that plays already.
    let old = paired_state("a", &["x", "a", "a"], None);
    rig.merge(&app_snapshot(3, old)).await;
    assert_eq!(rig.queue_state().cursor, 1);
    let last = rig.queue_state().entries[2].uid;
    rig.actor.deps.engine.jump_to_uid(last);
    rig.actor.deps.engine.flush().await;
    let old = paired_state("a", &["x", "a", "a"], None);
    assert!(rig.actor.apply_app(&old, false).await.unwrap());
    assert_eq!(rig.queue_state().cursor, 2);
}

/// Playlist `p` with the songs a, b and c, as Android stores it.
fn playlists_payload(name: &str, pairs: &[(&str, &str)]) -> JsonElement {
    let tracks: Vec<String> = ["a", "b", "c"]
        .iter()
        .enumerate()
        .map(|(i, id)| {
            format!(
                r#"{{"id":{i},"playlist_id":"p","track_source":"jellyfin","track_id":"{id}","position":{i},"added_at":1700000000,"title":"{id}","artist":"Artist"}}"#
            )
        })
        .collect();
    let pairs = if pairs.is_empty() {
        String::new()
    } else {
        format!(r#","pairs":{}"#, pairs_json(pairs))
    };
    json(&format!(
        r#"[{{"playlist":{{"id":"p","name":"{name}","created_at":1700000000,"updated_at":1700000000,"track_count":3,"playlist_type":"standard","is_distinct":false}},"tracks":[{}],"union_sources":[]{pairs}}}]"#,
        tracks.join(",")
    ))
}
fn pairs_json(pairs: &[(&str, &str)]) -> JsonElement {
    let pairs: Vec<String> = pairs
        .iter()
        .map(|(first, second)| {
            format!(
                r#"{{"first_source":"jellyfin","first_track_id":"{first}","second_source":"jellyfin","second_track_id":"{second}"}}"#
            )
        })
        .collect();
    json(&format!("[{}]", pairs.join(",")))
}
fn playlists_snapshot(version: i64, playlists: JsonElement) -> JsonElement {
    object([
        ("version", JsonElement::Number(version.to_string())),
        ("playlists", playlists),
    ])
}
/// The name and pairs of the only playlist in a `playlists` payload.
fn name_and_pairs(playlists: &JsonElement) -> (String, JsonElement) {
    let [entry] = playlists.as_array().unwrap() else {
        panic!("one playlist expected: {playlists}");
    };
    let name = text(field(field(entry, "playlist"), "name")).unwrap();
    (name.to_owned(), field(entry, "pairs").clone())
}
impl Rig {
    async fn playlists() -> Self {
        let mut rig = Self::new(SyncDomains {
            app_state: false,
            playlists: true,
            settings: false,
            provider_configuration: false,
        })
        .await;
        rig.actor.set_confirmed(Some(rig.target.clone()));
        rig
    }
    /// A device on which the older app imported `Base` with the pair a → b, dropped the pair and
    /// recorded both copies as in sync.
    async fn synced_by_older_app() -> Self {
        let mut rig = Self::playlists().await;
        rig.merge(&playlists_snapshot(
            1,
            playlists_payload("Base", &[("a", "b")]),
        ))
        .await;
        rig.sql("DELETE FROM playlist_song_links; DELETE FROM sync_pairs_restored;")
            .await;
        let local = signatures::playlists(Some(&rig.local_playlists().await));
        let base = rig.playlists_base().await;
        let target = rig.target.clone();
        rig.actor
            .record(SyncDomain::Playlists, &target, base.remote, local)
            .await
            .unwrap();
        assert_eq!(
            name_and_pairs(&rig.local_playlists().await),
            ("Base".into(), JsonElement::Null)
        );
        rig
    }
    async fn sql(&self, sql: &'static str) {
        self.actor
            .deps
            .db
            .call(move |c| Ok(c.execute_batch(sql)?))
            .await
            .unwrap();
    }
    async fn local_playlists(&self) -> JsonElement {
        self.actor
            .deps
            .transfer
            .export_playlists_json()
            .await
            .unwrap()
    }
    async fn playlists_base(&self) -> SyncSignatures {
        self.actor
            .base(SyncDomain::Playlists, &self.target)
            .await
            .unwrap()
            .unwrap()
    }
    async fn pairs_restored(&self) -> bool {
        let key = self.target.key();
        self.actor
            .deps
            .db
            .call(move |c| sync_state::pairs_restored(c, &key))
            .await
            .unwrap()
    }
    async fn rename(&self, name: &str) {
        self.actor.deps.playlists.rename("p", name).await.unwrap();
    }
    async fn set_pairs(&self, pairs: &[(&str, &str)]) {
        let key = |id: &str| ap_model::SongKey::new(SourceType::Jellyfin, id);
        let links: Vec<_> = pairs
            .iter()
            .map(|(first, second)| ap_model::SongLink {
                first: key(first),
                second: key(second),
            })
            .collect();
        self.actor
            .deps
            .db
            .call(move |c| ap_store::song_links::replace(c, "p", &links))
            .await
            .unwrap();
    }
    fn status(&self) -> String {
        self.actor.state.borrow().status.clone()
    }
    /// The number of the question on the screen.
    fn question(&self) -> u64 {
        self.actor.state.borrow().question
    }
    /// Answers the present question.
    async fn answer(&mut self, keep_local: bool) {
        self.answer_to(self.question(), keep_local).await;
    }
    async fn answer_to(&mut self, question: u64, keep_local: bool) {
        let command = Command::Resolve(question, keep_local);
        self.actor.command(command).await.unwrap();
    }
    async fn dismiss(&mut self) {
        let command = Command::Dismiss(self.question());
        self.actor.command(command).await.unwrap();
    }
    fn asked(&self) -> bool {
        self.actor.state.borrow().playlist_confirmation_required
    }
    /// Tries an answer about all data again.
    async fn retry_choice(&mut self) {
        let (_online, rx) = watch::channel(true);
        self.actor.deps.network = rx;
        self.actor.choice.as_mut().expect("an answer waits").due = Instant::now();
        self.actor.timers().await.unwrap();
    }
    async fn retry_missed(&mut self) {
        let (_online, rx) = watch::channel(true);
        self.actor.deps.network = rx;
        for missed in self.actor.missed.iter_mut().flatten() {
            missed.due = Instant::now();
        }
        self.actor.timers().await.unwrap();
    }
    /// Runs the actor as the app does, with commands from a channel.
    fn run_actor(&mut self) -> (mpsc::UnboundedSender<Command>, tokio::task::JoinHandle<()>) {
        let new = self.new_actor();
        let actor = std::mem::replace(&mut self.actor, new);
        let (commands, rx) = mpsc::unbounded_channel();
        (commands, tokio::spawn(actor.run(rx)))
    }
    /// Closes and starts the app; what it knew only in memory is gone.
    fn restart(&mut self) {
        self.actor = self.new_actor();
    }
    fn new_actor(&self) -> Actor {
        let old = &self.actor.deps;
        let deps = SyncDeps {
            engine: old.engine.clone(),
            db: old.db.clone(),
            settings: old.settings.clone(),
            secrets: old.secrets.clone(),
            transfer: old.transfer.clone(),
            playlists: old.playlists.clone(),
            catalog: old.catalog.clone(),
            providers: old.providers.clone(),
            network: old.network.clone(),
        };
        Actor::new(
            deps,
            watch::channel(SyncUiState::default()).0,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        )
    }
    /// Both sides changed the playlists: "Desktop" here, a new pair on the server as version 2.
    async fn in_conflict() -> Self {
        let mut rig = Self::synced_playlists().await;
        rig.rename("Desktop").await;
        rig.snapshot(playlists_snapshot(
            2,
            playlists_payload("Phone", &[("a", "b")]),
        ));
        rig.receive_playlists(2).await;
        assert!(rig.asked());
        rig
    }
    /// Runs the automatic playlist upload now, as after a local edit.
    async fn upload_playlists(&mut self) {
        let (online, rx) = watch::channel(true);
        self.actor.deps.network = rx;
        self.actor.domains[0].last = None;
        self.actor.domains[0].due = Some(Instant::now());
        self.actor.timers().await.unwrap();
        drop(online);
    }
    fn pushed_playlists(&self) -> Vec<(String, JsonElement)> {
        self.pushes("playlists")
            .iter()
            .map(|push| name_and_pairs(field(push, "data")))
            .collect()
    }
    fn paths(&self) -> Vec<String> {
        let requests = self.server.0.requests.lock().unwrap();
        requests.iter().map(|r| r.0.clone()).collect()
    }
}
#[tokio::test]
async fn updated_device_restores_dropped_pairs() {
    let mut rig = Rig::synced_by_older_app().await;
    let old_base = rig.playlists_base().await;
    let snapshot = playlists_snapshot(1, playlists_payload("Base", &[("a", "b")]));
    rig.merge(&snapshot).await;
    let local = rig.local_playlists().await;
    assert_eq!(
        name_and_pairs(&local),
        ("Base".into(), pairs_json(&[("a", "b")]))
    );
    assert!(rig.pairs_restored().await);
    let base = rig.playlists_base().await;
    assert_eq!(base.remote, old_base.remote);
    assert_eq!(base.local, signatures::playlists(Some(&local)));
    rig.merge(&snapshot).await;
    rig.upload_playlists().await;
    assert_eq!(rig.paths(), [] as [&str; 0]);
    assert!(!rig.actor.state.borrow().playlist_confirmation_required);
}
#[tokio::test]
async fn updated_device_with_local_edits_restores_pairs_and_pushes_both() {
    let mut rig = Rig::synced_by_older_app().await;
    rig.rename("Edited").await;
    rig.merge(&playlists_snapshot(
        1,
        playlists_payload("Base", &[("a", "b")]),
    ))
    .await;
    let both = ("Edited".to_owned(), pairs_json(&[("a", "b")]));
    assert_eq!(rig.pushed_playlists(), std::slice::from_ref(&both));
    assert_eq!(name_and_pairs(&rig.local_playlists().await), both);
    assert!(!rig.actor.state.borrow().playlist_confirmation_required);

    // The other device takes the upload over and has nothing to send back, and neither has this one.
    let pushed = field(&rig.pushes("playlists")[0], "data").clone();
    let snapshot = playlists_snapshot(2, pushed);
    let mut other = Rig::synced_by_older_app().await;
    for rig in [&mut other, &mut rig] {
        rig.merge(&snapshot).await;
        rig.upload_playlists().await;
        assert_eq!(name_and_pairs(&rig.local_playlists().await), both);
    }
    assert_eq!(other.paths(), [] as [&str; 0]);
    assert_eq!(rig.pushes("playlists").len(), 1);
}
#[tokio::test]
async fn updated_device_with_edits_on_both_sides_still_asks() {
    let mut rig = Rig::synced_by_older_app().await;
    rig.rename("Desktop").await;
    let base = rig.playlists_base().await;
    rig.merge(&playlists_snapshot(
        2,
        playlists_payload("Phone", &[("a", "b")]),
    ))
    .await;
    assert!(rig.actor.state.borrow().playlist_confirmation_required);
    assert_eq!(rig.playlists_base().await, base);
    assert_eq!(
        name_and_pairs(&rig.local_playlists().await),
        ("Desktop".into(), pairs_json(&[("a", "b")]))
    );
    assert_eq!(rig.pushes("playlists"), [] as [JsonElement; 0]);
}
#[tokio::test]
async fn restore_runs_once_so_unpairing_sticks() {
    let mut rig = Rig::synced_by_older_app().await;
    let snapshot = playlists_snapshot(1, playlists_payload("Base", &[("a", "b")]));
    rig.merge(&snapshot).await;
    assert_eq!(
        name_and_pairs(&rig.local_playlists().await).1,
        pairs_json(&[("a", "b")])
    );
    rig.set_pairs(&[]).await;
    rig.merge(&snapshot).await;
    let unpaired = ("Base".to_owned(), JsonElement::Null);
    assert_eq!(name_and_pairs(&rig.local_playlists().await), unpaired);
    assert_eq!(rig.pushed_playlists(), [unpaired]);
}
#[tokio::test]
async fn restore_keeps_pairs_the_user_already_made() {
    let mut rig = Rig::synced_by_older_app().await;
    rig.set_pairs(&[("b", "c")]).await;
    rig.merge(&playlists_snapshot(
        1,
        playlists_payload("Base", &[("a", "b")]),
    ))
    .await;
    let own = ("Base".to_owned(), pairs_json(&[("a", "b"), ("b", "c")]));
    assert_eq!(name_and_pairs(&rig.local_playlists().await), own);
    assert_eq!(rig.pushed_playlists(), [own]);
}
#[tokio::test]
async fn first_upload_after_update_restores_before_pushing() {
    let both = ("Edited".to_owned(), pairs_json(&[("a", "b")]));
    let snapshot = playlists_snapshot(1, playlists_payload("Base", &[("a", "b")]));
    let mut rig = Rig::synced_by_older_app().await;
    rig.rename("Edited").await;
    rig.snapshot(&snapshot);
    rig.upload_playlists().await;
    assert_eq!(rig.paths(), ["/v1/snapshot", "/v1/state/playlists"]);
    assert_eq!(rig.pushed_playlists(), std::slice::from_ref(&both));
    assert!(rig.pairs_restored().await);
    // Marked: restoration is skipped, but each automatic upload still reads the server.
    rig.snapshot(playlists_snapshot(
        2,
        field(&rig.pushes("playlists")[0], "data").clone(),
    ));
    rig.rename("Again").await;
    rig.upload_playlists().await;
    assert_eq!(
        rig.paths(),
        [
            "/v1/snapshot",
            "/v1/state/playlists",
            "/v1/snapshot",
            "/v1/state/playlists"
        ]
    );

    let mut rig = Rig::synced_by_older_app().await;
    rig.rename("Edited").await;
    let base = rig.playlists_base().await;
    rig.snapshot("not json");
    rig.upload_playlists().await;
    assert_eq!(rig.paths(), ["/v1/snapshot"]);
    assert!(!rig.pairs_restored().await);
    assert_eq!(rig.playlists_base().await, base);
    assert!(rig.actor.domains[0].due.is_some());
    rig.snapshot(&snapshot);
    rig.upload_playlists().await;
    assert_eq!(
        rig.paths(),
        ["/v1/snapshot", "/v1/snapshot", "/v1/state/playlists"]
    );
    assert_eq!(rig.pushed_playlists(), [both]);
}
#[tokio::test]
async fn restore_runs_for_each_account_on_the_same_server() {
    let mut rig = Rig::synced_by_older_app().await;
    let a = rig.target.clone();
    rig.target = SyncTarget::new(&a.server_target, "account-b");
    rig.merge(&playlists_snapshot(1, playlists_payload("Base", &[])))
        .await;
    assert!(rig.pairs_restored().await);
    rig.target = a.clone();
    assert!(!rig.pairs_restored().await);

    rig.snapshot(playlists_snapshot(
        1,
        playlists_payload("Base", &[("a", "b")]),
    ));
    rig.rename("Edited").await;
    rig.actor.command(Command::Connect).await.unwrap();
    rig.answer(true).await;
    assert_eq!(
        rig.paths(),
        ["/v1/snapshot", "/v1/snapshot", "/v1/state/playlists"]
    );
    assert_eq!(
        rig.pushed_playlists(),
        [("Edited".to_owned(), pairs_json(&[("a", "b")]))]
    );
    assert!(rig.pairs_restored().await);
}
#[tokio::test]
async fn keep_local_replaces_unreadable_playlists_on_the_server() {
    let mut rig = Rig::playlists().await;
    rig.actor
        .deps
        .playlists
        .create("Local", ap_model::PlaylistType::Standard)
        .await
        .unwrap();
    rig.snapshot(
        r#"{"version":7,"playlists":[5,{"playlist":{"id":"broken"},"tracks":"broken","pairs":{}}]}"#,
    );
    rig.actor.command(Command::Connect).await.unwrap();
    assert!(rig.actor.state.borrow().conflict_pending);
    assert!(!rig.pairs_restored().await);
    rig.answer(true).await;
    assert_eq!(
        rig.pushed_playlists(),
        [("Local".to_owned(), JsonElement::Null)]
    );
    assert_eq!(
        rig.actor.state.borrow().status,
        "Pushed local data to server."
    );
}
#[tokio::test]
async fn failed_restore_leaves_nothing_behind_and_runs_again() {
    let mut rig = Rig::synced_by_older_app().await;
    let base = rig.playlists_base().await;
    let snapshot = playlists_snapshot(1, playlists_payload("Base", &[("a", "b")]));
    rig.snapshot(&snapshot);
    rig.sql(
        "CREATE TRIGGER fail_mark BEFORE INSERT ON sync_pairs_restored
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .await;
    rig.merge(&snapshot).await;
    let target = rig.target.clone();
    assert!(!rig.actor.check_playlist_upload(&target).await.unwrap());
    assert_eq!(rig.pushes("playlists"), [] as [JsonElement; 0]);
    assert!(!rig.pairs_restored().await);
    assert_eq!(rig.playlists_base().await, base);
    assert_eq!(
        name_and_pairs(&rig.local_playlists().await).1,
        JsonElement::Null
    );
    rig.sql("DROP TRIGGER fail_mark;").await;
    rig.upload_playlists().await;
    assert_eq!(
        name_and_pairs(&rig.local_playlists().await).1,
        pairs_json(&[("a", "b")])
    );
    assert!(rig.pairs_restored().await);
    assert_eq!(rig.pushes("playlists"), [] as [JsonElement; 0]);
}
impl Rig {
    async fn synced_playlists() -> Self {
        let mut rig = Self::playlists().await;
        let baseline = playlists_snapshot(1, playlists_payload("Base", &[]));
        rig.snapshot(&baseline);
        rig.merge(&baseline).await;
        rig.server
            .0
            .conditional_playlists
            .store(true, Ordering::SeqCst);
        rig
    }
    async fn receive_playlists(&mut self, version: i64) {
        self.actor
            .receive(SyncUpdate {
                namespace: "playlists".into(),
                version: Some(version),
                source_client_id: None,
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn new_pair_conflicts_with_pending_rename_with_or_without_realtime_notice() {
    for realtime in [false, true] {
        let mut rig = Rig::synced_playlists().await;
        rig.rename("Desktop").await;
        let remote = playlists_snapshot(2, playlists_payload("Base", &[("a", "b")]));
        rig.snapshot(&remote);
        if realtime {
            rig.receive_playlists(2).await;
        } else {
            rig.upload_playlists().await;
        }
        assert!(
            rig.actor.state.borrow().playlist_confirmation_required,
            "realtime: {realtime}"
        );
        assert_eq!(rig.pushed_playlists(), []);
        assert_eq!(
            name_and_pairs(field(
                &json(&rig.server.0.snapshot.lock().unwrap()),
                "playlists"
            ))
            .1,
            pairs_json(&[("a", "b")])
        );
        rig.answer(false).await;
        assert!(!rig.actor.state.borrow().playlist_sync_paused);
        rig.rename("After choosing the server").await;
        rig.upload_playlists().await;
        assert_eq!(
            rig.pushed_playlists(),
            [(
                "After choosing the server".into(),
                pairs_json(&[("a", "b")])
            )]
        );
        assert_eq!(
            field(&rig.pushes("playlists")[0], "expected_version").as_long_lenient(),
            Some(2)
        );
    }
}

#[tokio::test]
async fn playlist_write_conflict_reconciles_after_backoff_without_overwriting_pair() {
    let mut rig = Rig::synced_playlists().await;
    let baseline = rig.playlists_base().await;
    rig.rename("Desktop").await;
    *rig.server.0.playlist_put_race.lock().unwrap() = Some(playlists_snapshot(
        2,
        playlists_payload("Base", &[("a", "b")]),
    ));
    rig.upload_playlists().await;
    assert_eq!(
        rig.playlists_base().await,
        baseline,
        "a 409 cannot record the attempted write"
    );
    let attempt = rig.pushes("playlists");
    assert_eq!(attempt.len(), 1);
    assert_eq!(
        field(&attempt[0], "expected_version").as_long_lenient(),
        Some(1)
    );
    let retry = rig.actor.domains[0].due.unwrap();
    assert!(retry > Instant::now());
    rig.actor.timers().await.unwrap();
    assert_eq!(rig.pushes("playlists").len(), 1);
    rig.upload_playlists().await;
    assert!(rig.actor.state.borrow().playlist_confirmation_required);
    assert_eq!(rig.pushes("playlists").len(), 1);
}

#[tokio::test]
async fn unpaired_playlist_conflict_asks_and_devices_do_not_echo() {
    let mut rig = Rig::synced_playlists().await;
    let mut other = Rig::synced_playlists().await;
    rig.rename("Desktop").await;
    other.rename("Phone").await;
    other.upload_playlists().await;
    assert_eq!(
        other.pushed_playlists(),
        [("Phone".into(), JsonElement::Null)]
    );
    let phone = json(&other.server.0.snapshot.lock().unwrap());
    rig.snapshot(&phone);
    rig.upload_playlists().await;
    assert!(rig.asked());
    assert_eq!(rig.pushed_playlists(), []);
    rig.answer(true).await;
    assert_eq!(
        rig.pushed_playlists(),
        [("Desktop".into(), JsonElement::Null)]
    );
    assert_eq!(
        field(&rig.pushes("playlists")[0], "expected_version").as_long_lenient(),
        Some(2)
    );
    let desktop = json(&rig.server.0.snapshot.lock().unwrap());
    other.snapshot(&desktop);
    other.receive_playlists(3).await;
    for device in [&mut other, &mut rig] {
        device.upload_playlists().await;
        assert_eq!(name_and_pairs(&device.local_playlists().await).0, "Desktop");
        assert_eq!(device.pushes("playlists").len(), 1);
    }
}

#[tokio::test]
async fn failed_playlist_preflight_never_sends_a_put() {
    let mut rig = Rig::synced_playlists().await;
    rig.rename("Desktop").await;
    rig.snapshot("not json");
    rig.upload_playlists().await;
    assert_eq!(rig.paths(), ["/v1/snapshot"]);
    assert!(rig.actor.domains[0].due.is_some());
    rig.snapshot(playlists_snapshot(1, playlists_payload("Base", &[])));
    rig.upload_playlists().await;
    assert_eq!(
        rig.pushed_playlists(),
        [("Desktop".into(), JsonElement::Null)]
    );
}

#[tokio::test]
async fn syncing_continues_after_keeping_the_local_playlists() {
    let mut rig = Rig::synced_playlists().await;
    rig.rename("Desktop").await;
    rig.snapshot(playlists_snapshot(
        2,
        playlists_payload("Base", &[("a", "b")]),
    ));
    rig.upload_playlists().await;
    assert!(rig.actor.state.borrow().playlist_sync_paused);
    rig.upload_playlists().await;
    assert_eq!(rig.pushes("playlists").len(), 0);
    rig.answer(true).await;
    assert!(!rig.actor.state.borrow().playlist_sync_paused);
    rig.rename("Later").await;
    rig.upload_playlists().await;
    let versions: Vec<_> = rig
        .pushes("playlists")
        .iter()
        .map(|push| field(push, "expected_version").as_long_lenient())
        .collect();
    assert_eq!(versions, [Some(2), Some(3)]);
    assert_eq!(
        rig.pushed_playlists(),
        ["Desktop", "Later"].map(|name| (name.to_owned(), JsonElement::Null))
    );
}

#[tokio::test]
async fn keep_local_restores_pairs_only_when_the_server_can_be_read() {
    for readable in [true, false] {
        let mut rig = Rig::synced_by_older_app().await;
        rig.rename("Edited").await;
        rig.snapshot(playlists_snapshot(
            1,
            playlists_payload("Base", &[("a", "b")]),
        ));
        rig.actor.command(Command::Connect).await.unwrap();
        assert!(rig.actor.state.borrow().conflict_pending);
        assert!(
            !rig.pairs_restored().await,
            "nothing changes before the answer"
        );
        if !readable {
            rig.snapshot("not json");
        }
        rig.answer(true).await;
        assert_eq!(rig.pairs_restored().await, readable);
        if !readable {
            // Nothing is sent before the pairs could be restored, and the user sees why.
            assert_eq!(rig.pushed_playlists(), []);
            assert_eq!(rig.status(), ANSWER_WAITS);
            rig.snapshot(playlists_snapshot(
                1,
                playlists_payload("Base", &[("a", "b")]),
            ));
            rig.retry_choice().await;
        }
        assert_eq!(
            name_and_pairs(&rig.local_playlists().await),
            ("Edited".to_owned(), pairs_json(&[("a", "b")]))
        );
        assert!(rig.pairs_restored().await);
        assert_eq!(
            rig.pushed_playlists(),
            [("Edited".to_owned(), pairs_json(&[("a", "b")]))]
        );
        assert_eq!(rig.status(), KEPT_LOCAL);
    }
}

#[tokio::test]
async fn unpaired_conflict_after_a_failed_upload_or_at_startup_still_asks() {
    for startup in [false, true] {
        let mut rig = Rig::synced_playlists().await;
        rig.rename("Desktop").await;
        if !startup {
            rig.server.0.failed_push.store(true, Ordering::SeqCst);
            rig.upload_playlists().await;
            rig.server.0.failed_push.store(false, Ordering::SeqCst);
        }
        let pushes = rig.pushes("playlists").len();
        let phone = playlists_snapshot(2, playlists_payload("Phone", &[]));
        rig.snapshot(&phone);
        if startup {
            rig.merge(&phone).await;
        } else {
            rig.upload_playlists().await;
        }
        assert!(
            rig.actor.state.borrow().playlist_confirmation_required,
            "startup: {startup}"
        );
        assert_eq!(rig.pushes("playlists").len(), pushes);
    }
}

#[tokio::test]
async fn unpaired_version_conflict_asks() {
    let mut rig = Rig::synced_playlists().await;
    rig.rename("Desktop").await;
    *rig.server.0.playlist_put_race.lock().unwrap() =
        Some(playlists_snapshot(2, playlists_payload("Phone", &[])));
    rig.upload_playlists().await;
    rig.upload_playlists().await;
    assert!(rig.asked());
    let server = json(&rig.server.0.snapshot.lock().unwrap());
    assert_eq!(name_and_pairs(field(&server, "playlists")).0, "Phone");
    rig.answer(true).await;
    let server = json(&rig.server.0.snapshot.lock().unwrap());
    assert_eq!(name_and_pairs(field(&server, "playlists")).0, "Desktop");
    assert_eq!(field(&server, "version").as_long_lenient(), Some(3));
    assert!(rig.actor.domains[0].due.is_none());
}

#[tokio::test]
async fn upload_whose_answer_was_lost_is_not_repeated() {
    let mut rig = Rig::synced_playlists().await;
    rig.set_pairs(&[("a", "b")]).await;
    rig.server.0.failed_push.store(true, Ordering::SeqCst);
    rig.upload_playlists().await;
    rig.server.0.failed_push.store(false, Ordering::SeqCst);
    // The server stored the upload before the connection broke.
    let stored = field(&rig.pushes("playlists")[0], "data").clone();
    rig.snapshot(playlists_snapshot(2, stored.clone()));
    rig.upload_playlists().await;
    assert!(!rig.actor.state.borrow().playlist_confirmation_required);
    assert_eq!(rig.pushes("playlists").len(), 1);
    let agreed = signatures::playlists(Some(&stored));
    assert_eq!(
        rig.playlists_base().await,
        SyncSignatures {
            remote: agreed.clone(),
            local: agreed
        }
    );
}

#[tokio::test]
async fn playlist_upload_does_not_hide_a_settings_change() {
    let mut rig = Rig::synced_playlists().await;
    let mut domains = domains();
    domains.app_state = false;
    domains.playlists = true;
    domains.settings = true;
    rig.actor
        .deps
        .settings
        .update(|s| s.sync.domains = domains)
        .await
        .unwrap();
    let enabled = rig.actor.deps.settings.get().player.normalization_enabled;
    rig.rename("Desktop").await;
    rig.snapshot(json(&format!(
        r#"{{"version":2,"playlists":{},"settings":{{"audio_normalization_enabled":{}}}}}"#,
        playlists_payload("Base", &[]),
        !enabled
    )));
    rig.upload_playlists().await;
    assert_eq!(rig.pushes("playlists").len(), 1);
    rig.snapshot(json(&format!(
        r#"{{"version":3,"playlists":{},"settings":{{"audio_normalization_enabled":{}}}}}"#,
        playlists_payload("Desktop", &[]),
        !enabled
    )));
    rig.actor
        .receive(SyncUpdate {
            namespace: "settings".into(),
            version: Some(2),
            source_client_id: None,
        })
        .await
        .unwrap();
    let after = rig.actor.deps.settings.get().player.normalization_enabled;
    assert_eq!(after, !enabled);
}

#[tokio::test]
async fn playlist_edit_keeps_android_pairs() {
    let mut rig = Rig::playlists().await;
    let pairs = [("a", "b"), ("b", "c")];
    rig.merge(&playlists_snapshot(1, playlists_payload("Base", &pairs)))
        .await;
    rig.snapshot(playlists_snapshot(1, playlists_payload("Base", &pairs)));
    rig.rename("Renamed").await;
    rig.upload_playlists().await;
    assert_eq!(
        rig.pushed_playlists(),
        [("Renamed".to_owned(), pairs_json(&pairs))]
    );
}

fn update(namespace: &str, version: i64) -> SyncUpdate {
    SyncUpdate {
        namespace: namespace.into(),
        version: Some(version),
        source_client_id: None,
    }
}
#[tokio::test]
async fn settings_and_playlists_changed_together_both_arrive() {
    for order in [["settings", "playlists"], ["playlists", "settings"]] {
        let mut rig = Rig::synced_playlists().await;
        let mut domains = domains();
        domains.playlists = true;
        domains.settings = true;
        let settings = rig.actor.deps.settings.clone();
        settings.update(|s| s.sync.domains = domains).await.unwrap();
        let enabled = !settings.get().player.normalization_enabled;
        // Both changes are on the server before the first notice is handled.
        rig.snapshot(json(&format!(
            r#"{{"version":3,"playlists":{},"settings":{{"audio_normalization_enabled":{enabled}}},"app_state":{}}}"#,
            playlists_payload("Android", &[]),
            state("realtime"),
        )));
        for (namespace, version) in order.into_iter().zip(2..) {
            rig.actor.receive(update(namespace, version)).await.unwrap();
        }
        assert_eq!(
            settings.get().player.normalization_enabled,
            enabled,
            "{order:?}"
        );
        let name = name_and_pairs(&rig.local_playlists().await).0;
        assert_eq!(name, "Android", "{order:?}");
        rig.actor.receive(update("app_state", 3)).await.unwrap();
        assert_eq!(rig.queue_state().current().unwrap().track.id, "realtime");
        // Neither is fetched again for the same version.
        let requests = rig.paths().len();
        for namespace in order {
            rig.actor.receive(update(namespace, 3)).await.unwrap();
        }
        assert_eq!(rig.paths().len(), requests, "{order:?}");
    }
}
#[tokio::test]
async fn upload_is_retried_after_a_failed_pair_restore() {
    let mut rig = Rig::synced_by_older_app().await;
    let snapshot = playlists_snapshot(1, playlists_payload("Base", &[("a", "b")]));
    rig.snapshot(&snapshot);
    rig.rename("Desktop").await;
    rig.sql(
        "CREATE TRIGGER fail_mark BEFORE INSERT ON sync_pairs_restored
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    )
    .await;
    // Not while the user is asked something.
    rig.actor
        .state
        .send_modify(|s| s.playlist_sync_paused = true);
    rig.merge(&snapshot).await;
    assert!(rig.actor.domains[0].due.is_none());
    rig.actor
        .state
        .send_modify(|s| s.playlist_sync_paused = false);

    rig.merge(&snapshot).await;
    let first = rig.actor.domains[0].due.expect("a retry is scheduled") - Instant::now();
    assert!(first <= MIN_PUSH);
    rig.merge(&snapshot).await;
    let second = rig.actor.domains[0].due.unwrap() - Instant::now();
    assert!(second > first, "the usual backoff");
    assert_eq!(rig.pushes("playlists"), [] as [JsonElement; 0]);
    rig.sql("DROP TRIGGER fail_mark;").await;
    rig.upload_playlists().await;
    assert_eq!(
        rig.pushed_playlists(),
        [("Desktop".to_owned(), pairs_json(&[("a", "b")]))]
    );
}
#[tokio::test]
async fn restore_reports_pairs_of_an_unknown_source() {
    const WARNING: &str = "Unknown source in song pair; skipped";
    // One pair is of a source this version does not know, one conflicts with a local pair.
    let unknown = r#"{"first_source":"tidal","first_track_id":"a","second_source":"jellyfin","second_track_id":"b"}"#;
    for (with_unknown, keep_local) in [(true, false), (false, false), (true, true)] {
        let mut rig = Rig::synced_by_older_app().await;
        rig.set_pairs(&[("a", "c")]).await;
        let mut playlists = playlists_payload("Base", &[("a", "b")]).to_string();
        if with_unknown {
            playlists = playlists.replacen("\"pairs\":[", &format!("\"pairs\":[{unknown},"), 1);
            assert!(playlists.contains("tidal"));
        }
        let snapshot = playlists_snapshot(1, json(&playlists));
        rig.snapshot(&snapshot);
        if keep_local {
            rig.actor.command(Command::Connect).await.unwrap();
            rig.answer(true).await;
        } else {
            rig.merge(&snapshot).await;
        }
        assert!(rig.pairs_restored().await);
        let status = rig.actor.state.borrow().import_status.clone();
        let warned = status.as_ref().is_some_and(|s| s.contains(WARNING));
        assert_eq!(warned, with_unknown, "{status:?}");
    }
}

#[tokio::test]
async fn an_answer_is_void_once_either_side_has_changed() {
    for (keep_local, local_edit) in [(true, false), (true, true), (false, false), (false, true)] {
        let mut rig = Rig::in_conflict().await;
        if local_edit {
            rig.rename("Desktop again").await;
        } else {
            rig.snapshot(playlists_snapshot(
                3,
                playlists_payload("Phone again", &[("b", "c")]),
            ));
        }
        rig.answer(keep_local).await;
        let case = format!("keep local: {keep_local}, local edit: {local_edit}");
        assert!(rig.asked(), "{case}");
        assert_eq!(rig.pushed_playlists(), [], "{case}");
        let local = name_and_pairs(&rig.local_playlists().await).0;
        assert!(local.starts_with("Desktop"), "{case}");
        // The new question is about what is there now.
        rig.answer(keep_local).await;
        assert!(!rig.asked(), "{case}");
        assert_eq!(
            rig.status(),
            if keep_local { KEPT_LOCAL } else { PULLED },
            "{case}"
        );
        assert_eq!(rig.pushed_playlists().len(), usize::from(keep_local));
    }
}

#[tokio::test]
async fn an_answer_holds_when_only_other_data_has_changed() {
    let mut rig = Rig::in_conflict().await;
    let phone = playlists_payload("Phone", &[("a", "b")]);
    rig.snapshot(playlists_snapshot(5, phone.clone()));
    // Another change arrives between the read and the write.
    *rig.server.0.playlist_put_race.lock().unwrap() = Some(playlists_snapshot(6, phone));
    rig.answer(true).await;
    assert_eq!(rig.status(), ANSWER_WAITS);
    assert!(rig.actor.domains[0].due.is_some());
    rig.upload_playlists().await;
    assert!(!rig.asked());
    assert_eq!(rig.status(), KEPT_LOCAL);
    let versions: Vec<_> = rig
        .pushes("playlists")
        .iter()
        .map(|push| field(push, "expected_version").as_long_lenient())
        .collect();
    assert_eq!(versions, [Some(5), Some(6)]);
    let server = json(&rig.server.0.snapshot.lock().unwrap());
    assert_eq!(name_and_pairs(field(&server, "playlists")).0, "Desktop");
}

#[tokio::test]
async fn an_answer_is_tried_until_it_is_done() {
    for keep_local in [true, false] {
        for restart in [false, true] {
            for unreadable in [true, false] {
                let mut rig = Rig::in_conflict().await;
                let phone = json(&rig.server.0.snapshot.lock().unwrap());
                let pushes = usize::from(keep_local && !unreadable);
                if unreadable {
                    rig.snapshot("not json");
                } else if keep_local {
                    rig.server.0.failed_push.store(true, Ordering::SeqCst);
                } else {
                    continue;
                }
                rig.answer(keep_local).await;
                let case = format!(
                    "keep local: {keep_local}, restart: {restart}, unreadable: {unreadable}"
                );
                assert_eq!(rig.status(), ANSWER_WAITS, "{case}");
                assert!(!rig.asked(), "{case}");
                assert_eq!(rig.pushes("playlists").len(), pushes, "{case}");
                let first = rig.actor.domains[0].due.expect("a retry") - Instant::now();
                // A notice meanwhile asks nothing.
                if !unreadable {
                    rig.receive_playlists(2).await;
                    assert!(!rig.asked(), "{case}");
                }
                rig.upload_playlists().await;
                let second = rig.actor.domains[0].due.expect("a retry") - Instant::now();
                assert!(second > first, "{case}: the usual backoff");
                rig.snapshot(&phone);
                rig.server.0.failed_push.store(false, Ordering::SeqCst);
                if restart {
                    rig.restart();
                    rig.start().await;
                } else {
                    rig.upload_playlists().await;
                }
                assert!(!rig.asked(), "{case}");
                assert!(!rig.actor.state.borrow().playlist_sync_paused, "{case}");
                let server = json(&rig.server.0.snapshot.lock().unwrap());
                for playlists in [&rig.local_playlists().await, field(&server, "playlists")] {
                    let name = name_and_pairs(playlists).0;
                    assert_eq!(name, if keep_local { "Desktop" } else { "Phone" }, "{case}");
                }
                // Done: the next start has nothing to do.
                let requests = rig.pushes("playlists").len();
                rig.restart();
                rig.start().await;
                assert!(!rig.asked(), "{case}");
                assert_eq!(rig.pushes("playlists").len(), requests, "{case}");
            }
        }
    }
}

#[tokio::test]
async fn an_upload_whose_reply_was_lost_raises_no_question() {
    for (answered, restart, edited) in [
        (false, true, false),
        (true, true, false),
        (true, false, false),
        (true, true, true),
        (true, false, true),
    ] {
        let mut rig = if answered {
            Rig::in_conflict().await
        } else {
            let rig = Rig::synced_playlists().await;
            rig.set_pairs(&[("a", "b")]).await;
            rig
        };
        rig.server.0.lost_reply.store(true, Ordering::SeqCst);
        if answered {
            rig.answer(true).await;
        } else {
            rig.upload_playlists().await;
        }
        rig.server.0.lost_reply.store(false, Ordering::SeqCst);
        if edited {
            rig.rename("Later").await;
        }
        if restart {
            rig.restart();
            rig.start().await;
        } else {
            rig.upload_playlists().await;
        }
        let case = format!("answered: {answered}, restart: {restart}, edited: {edited}");
        assert!(!rig.asked(), "{case}");
        assert!(!rig.actor.state.borrow().playlist_sync_paused, "{case}");
        assert_eq!(
            rig.pushes("playlists").len(),
            1 + usize::from(edited),
            "{case}"
        );
        let local = signatures::playlists(Some(&rig.local_playlists().await));
        let base = rig.playlists_base().await;
        assert_eq!((&base.local, &base.remote), (&local, &local), "{case}");
    }
}

#[tokio::test]
async fn a_dismissed_question_comes_back_only_for_other_playlists() {
    let mut rig = Rig::in_conflict().await;
    rig.dismiss().await;
    assert!(!rig.asked());
    let phone = json(&rig.server.0.snapshot.lock().unwrap());
    // Another notice, a reconnect and a start.
    rig.receive_playlists(3).await;
    assert!(!rig.asked());
    rig.merge(&phone).await;
    assert!(!rig.asked());
    rig.restart();
    rig.start().await;
    assert!(!rig.asked());
    assert!(rig.actor.state.borrow().playlist_sync_paused);
    assert_eq!(rig.status(), PAUSED);
    // Editing on uploads nothing and asks nothing by itself.
    rig.actor.socket_due = None;
    rig.rename("Desktop again").await;
    rig.upload_playlists().await;
    assert!(!rig.asked());
    assert_eq!(rig.pushed_playlists(), []);
    // The user can bring it back.
    rig.actor.command(Command::Pull).await.unwrap();
    assert!(rig.asked());
    rig.dismiss().await;
    rig.snapshot(playlists_snapshot(
        4,
        playlists_payload("Phone again", &[("a", "b")]),
    ));
    rig.receive_playlists(4).await;
    assert!(rig.asked());
}

#[tokio::test]
async fn use_server_for_playlists_leaves_other_data_alone() {
    let mut rig = Rig::in_conflict().await;
    let mut all = domains();
    all.playlists = true;
    all.settings = true;
    all.provider_configuration = true;
    let settings = rig.actor.deps.settings.clone();
    settings.update(|s| s.sync.domains = all).await.unwrap();
    rig.queue("local").await;
    let enabled = settings.get().player.normalization_enabled;
    rig.snapshot(json(&format!(
        r#"{{"version":7,"playlists":{},"app_state":{},"settings":{{"audio_normalization_enabled":{}}},"provider_configuration":{{"plex":{{"base_url":"http://plex"}}}}}}"#,
        playlists_payload("Phone", &[("a", "b")]),
        state("remote"),
        !enabled
    )));
    rig.answer(false).await;
    assert_eq!(name_and_pairs(&rig.local_playlists().await).0, "Phone");
    assert_eq!(rig.queue_state().current().unwrap().track.id, "local");
    assert_eq!(settings.get().player.normalization_enabled, enabled);
    assert!(rig.connections.0.lock().unwrap().is_empty());
    // Their own notices still find something new.
    rig.actor.receive(update("settings", 6)).await.unwrap();
    assert_eq!(settings.get().player.normalization_enabled, !enabled);
}

#[tokio::test]
async fn answer_on_connecting_waits_for_the_server_and_blocks_other_uploads() {
    for keep_local in [true, false] {
        let mut rig = Rig::new(domains()).await;
        let mut both = domains();
        both.playlists = true;
        let settings = rig.actor.deps.settings.clone();
        settings.update(|s| s.sync.domains = both).await.unwrap();
        rig.queue("local").await;
        rig.actor
            .deps
            .playlists
            .create("Mine", ap_model::PlaylistType::Standard)
            .await
            .unwrap();
        let server = json(&format!(
            r#"{{"version":3,"playlists":{},"app_state":{}}}"#,
            playlists_payload("Phone", &[]),
            state("remote")
        ));
        rig.snapshot(&server);
        rig.actor.command(Command::Connect).await.unwrap();
        assert!(rig.actor.state.borrow().conflict_pending);
        rig.snapshot("not json");
        rig.answer(keep_local).await;
        assert_eq!(rig.status(), ANSWER_WAITS);
        // Automatic uploads would change the side that the user has just chosen.
        rig.actor.suppress_until = Instant::now();
        rig.actor.command(Command::Local).await.unwrap();
        rig.actor.command(Command::Domains).await.unwrap();
        rig.actor.timers().await.unwrap();
        assert_eq!(
            rig.pushes("app-state").len() + rig.pushes("playlists").len(),
            0
        );
        let first = rig.actor.choice.as_ref().unwrap().due;
        rig.retry_choice().await;
        assert!(rig.actor.choice.as_ref().unwrap().due > first);
        rig.snapshot(&server);
        rig.retry_choice().await;
        assert!(rig.actor.choice.is_none());
        let current = rig.queue_state().current().unwrap().track.id.clone();
        let local = name_and_pairs(&rig.local_playlists().await).0;
        if keep_local {
            assert_eq!((current.as_str(), local.as_str()), ("local", "Mine"));
            assert_eq!(rig.pushed_playlists(), [("Mine".into(), JsonElement::Null)]);
            assert_eq!(rig.pushes("app-state").len(), 1);
            assert_eq!(rig.status(), KEPT_LOCAL);
        } else {
            assert_eq!((current.as_str(), local.as_str()), ("remote", "Phone"));
            assert_eq!(rig.pushed_playlists(), []);
            assert_eq!(rig.status(), PULLED);
        }
    }
}

#[tokio::test]
async fn edits_on_both_sides_ask_when_the_agreed_playlists_had_pairs() {
    let mut rig = Rig::playlists().await;
    let paired = playlists_snapshot(1, playlists_payload("Base", &[("a", "b")]));
    rig.merge(&paired).await;
    rig.set_pairs(&[]).await;
    rig.rename("Desktop").await;
    rig.snapshot(playlists_snapshot(2, playlists_payload("Phone", &[])));
    rig.receive_playlists(2).await;
    assert!(rig.asked());
    assert_eq!(rig.pushed_playlists(), []);
}

#[tokio::test]
async fn a_failed_fetch_for_a_notice_is_repeated() {
    let mut rig = Rig::synced_playlists().await;
    let mut both = domains();
    both.playlists = true;
    both.settings = true;
    let settings = rig.actor.deps.settings.clone();
    settings.update(|s| s.sync.domains = both).await.unwrap();
    let enabled = !settings.get().player.normalization_enabled;
    rig.snapshot("not json");
    rig.receive_playlists(2).await;
    rig.actor.receive(update("settings", 3)).await.unwrap();
    let due = |rig: &Rig, i: usize| rig.actor.missed[i].as_ref().map(|m| m.due - Instant::now());
    let first = due(&rig, 1).expect("playlists are tried again");
    assert!(first <= MIN_PUSH);
    assert_eq!(rig.actor.seen(SyncDomain::Playlists), 1);
    rig.retry_missed().await;
    assert!(due(&rig, 1).unwrap() > first);
    assert_eq!(rig.actor.seen(SyncDomain::Playlists), 1);
    rig.snapshot(json(&format!(
        r#"{{"version":3,"playlists":{},"settings":{{"audio_normalization_enabled":{enabled}}}}}"#,
        playlists_payload("Phone", &[]),
    )));
    rig.retry_missed().await;
    assert_eq!(name_and_pairs(&rig.local_playlists().await).0, "Phone");
    assert_eq!(settings.get().player.normalization_enabled, enabled);
    assert!(rig.actor.missed.iter().all(Option::is_none));
    // Another account has nothing to do with it.
    rig.snapshot("not json");
    rig.receive_playlists(4).await;
    let other = SyncTarget::new(&rig.target.server_target, "other");
    rig.actor.set_confirmed(Some(other));
    assert!(rig.actor.missed.iter().all(Option::is_none));
}

/// The name and pairs of the playlists of one side.
type Side<'a> = Option<(&'a str, &'a [(&'a str, &'a str)])>;
/// An answer with the names of the local and remote playlists it was about.
type Answered<'a> = Option<(PlaylistAnswer, &'a str, &'a str)>;
/// Every row of the table in `playlist_merge`.
#[tokio::test]
async fn playlist_decision_table() {
    use PlaylistAnswer::{Dismissed, KeepLocal, UseServer};
    let (none, link): (&[_], &[_]) = (&[], &[("a", "b")]);
    // Name, base, local, remote, answer, whether connecting to an account without data, and what
    // must happen.
    #[rustfmt::skip]
    let cases: &[(&str, Side<'_>, Side<'_>, Side<'_>, Answered<'_>, bool, Step)] = &[
        ("same", Some(("B", none)), Some(("X", none)), Some(("X", none)), None, false, Step::Agreed),
        ("same, never agreed", None, Some(("X", link)), Some(("X", link)), None, false, Step::Agreed),
        ("same as base", Some(("B", none)), Some(("B", none)), Some(("B", none)), None, false, Step::Agreed),
        ("same, dismissed", Some(("B", none)), Some(("X", none)), Some(("X", none)), Some((Dismissed, "X", "Y")), false, Step::Agreed),
        ("connect to empty", None, Some(("L", none)), None, None, true, Step::Upload),
        ("connect to emptied", Some(("B", none)), Some(("B", none)), None, None, true, Step::Ask),
        ("connect to empty, dismissed", None, Some(("L", none)), None, Some((Dismissed, "L", "")), true, Step::Paused),
        ("connect to emptied, edited", Some(("B", none)), Some(("L", none)), None, None, true, Step::Ask),
        ("answered local", Some(("B", none)), Some(("L", none)), Some(("R", none)), Some((KeepLocal, "L", "R")), false, Step::Upload),
        ("answered server", Some(("B", none)), Some(("L", none)), Some(("R", none)), Some((UseServer, "L", "R")), false, Step::Apply),
        ("dismissed", Some(("B", none)), Some(("L", none)), Some(("R", none)), Some((Dismissed, "L", "R")), false, Step::Paused),
        ("answered local, never agreed", None, Some(("L", none)), Some(("R", none)), Some((KeepLocal, "L", "R")), false, Step::Upload),
        ("answered local, server empty", Some(("B", none)), Some(("L", none)), None, Some((KeepLocal, "L", "")), false, Step::Upload),
        ("upload arrived, edited since", Some(("B", none)), Some(("L2", none)), Some(("L", none)), Some((KeepLocal, "L", "R")), false, Step::Upload),
        ("server changed since the answer", Some(("B", none)), Some(("L", none)), Some(("R2", none)), Some((KeepLocal, "L", "R")), false, Step::Ask),
        ("edited since the answer", Some(("B", none)), Some(("L2", none)), Some(("R", none)), Some((UseServer, "L", "R")), false, Step::Ask),
        ("changed since the dismissal", Some(("B", none)), Some(("L", none)), Some(("R2", none)), Some((Dismissed, "L", "R")), false, Step::Ask),
        ("server back to the base", Some(("B", none)), Some(("L", none)), Some(("B", none)), Some((Dismissed, "L", "R")), false, Step::Upload),
        ("server lost all", Some(("B", none)), Some(("B", none)), None, None, false, Step::Ask),
        ("never agreed", None, Some(("L", none)), Some(("R", none)), None, false, Step::Ask),
        ("nothing here yet", None, None, Some(("R", none)), None, false, Step::Apply),
        ("unchanged", Some(("B", none)), Some(("B", none)), Some(("B", none)), None, false, Step::Agreed),
        ("local edit", Some(("B", none)), Some(("L", none)), Some(("B", none)), None, false, Step::Upload),
        ("remote edit", Some(("B", none)), Some(("B", none)), Some(("R", link)), None, false, Step::Apply),
        ("both", Some(("B", none)), Some(("L", none)), Some(("R", none)), None, false, Step::Ask),
        ("both, remote pairs", Some(("B", none)), Some(("L", none)), Some(("R", link)), None, false, Step::Ask),
        ("both, local pairs", Some(("B", none)), Some(("L", link)), Some(("R", none)), None, false, Step::Ask),
        ("both, base pairs", Some(("B", link)), Some(("L", none)), Some(("R", none)), None, false, Step::Ask),
    ];
    let rig = Rig::playlists().await;
    let key = rig.target.key();
    let payload = |side: Side<'_>| {
        side.map_or(JsonElement::Array(vec![]), |(name, pairs)| {
            // As this device writes it.
            let payload = playlists_payload(name, pairs).to_string();
            json(&payload.replace(r#","is_distinct":false"#, ""))
        })
    };
    for (name, base, local, remote, answer, seed, expected) in cases {
        let signature = |side: Side<'_>| signatures::playlists(Some(&payload(side)));
        let (local_json, remote) = (payload(*local), payload(*remote));
        let named =
            |name: &str| signature((!name.is_empty()).then_some((name, &[] as &[(&str, &str)])));
        let answer = answer.map(|(answer, local, remote)| {
            let about = SyncSignatures {
                remote: named(remote),
                local: named(local),
            };
            (about, answer)
        });
        let base = base.map(|(name, pairs)| {
            let agreed = signature(Some((name, pairs)));
            let base = SyncSignatures {
                remote: agreed.clone(),
                local: agreed,
            };
            (base, !pairs.is_empty())
        });
        let (key, seed) = (key.clone(), *seed);
        let remote = Remote::of(&object([("playlists", remote)]));
        let expected_local = signatures::playlists(Some(&local_json));
        let (step, compared, left) = rig
            .actor
            .deps
            .db
            .call(move |c| {
                c.execute_batch("DELETE FROM sync_base; DELETE FROM sync_playlist_answer;")?;
                import(c, Some(local_json), None, &[])?;
                sync_state::mark_pairs_restored(c, &key)?;
                if let Some((base, pairs)) = &base {
                    sync_state::set_playlists_base(c, &key, base, *pairs)?;
                }
                if let Some((about, answer)) = &answer {
                    sync_state::set_playlist_answer(c, &key, about, *answer)?;
                }
                let decision = playlist_merge::decide(c, &key, &remote, seed)?;
                let left = sync_state::playlist_answer(c, &key)?;
                assert_eq!(left.map(|(_, a)| a), decision.answer);
                Ok((decision.step, decision.compared, decision.answer))
            })
            .await
            .unwrap();
        assert_eq!(step, *expected, "{name}");
        assert_eq!(compared.local, expected_local, "{name}");
        assert_eq!(
            left.is_some(),
            name.starts_with("answered") || name.ends_with("dismissed") && step != Step::Agreed,
            "{name}"
        );
    }
}

const TOKEN: &str = "FAKE-TOKEN";
/// A song as Android sent it: its addresses carry the token of that device.
fn song_with_token(id: &str) -> Track {
    Track {
        url: Some(format!("http://plex/{id}?X-Plex-Token={TOKEN}")),
        image_url: Some(format!("http://plex/{id}.jpg?w=1&X-Plex-Token={TOKEN}")),
        ..Track::new(id, id, "Artist", SourceType::Plex)
    }
}
fn queue_with_tokens(ids: &[&str]) -> JsonElement {
    let song = |id: &&str| json(&serde_json::to_string(&song_with_token(id)).unwrap());
    object([
        ("current_track", song(&ids[0])),
        ("queue", JsonElement::Array(ids.iter().map(song).collect())),
        ("state", JsonElement::String("paused".into())),
    ])
}
fn playlists_with_tokens(name: &str) -> JsonElement {
    let image = format!(r#","image_url":"http://plex/i?X-Plex-Token={TOKEN}&w=1""#);
    let plain = playlists_payload(name, &[("a", "b")]).to_string();
    let plain = plain.replace(
        r#","artist":"Artist""#,
        &format!(r#","artist":"Artist"{image}"#),
    );
    let entry = format!(r#""name":"{name}""#);
    json(&plain.replace(&entry, &format!("{entry}{image}")))
}
#[tokio::test]
async fn no_request_contains_a_token_received_from_another_device() {
    let mut rig = Rig::synced_playlists().await;
    let all = SyncDomains {
        app_state: true,
        playlists: true,
        settings: true,
        provider_configuration: true,
    };
    let settings = rig.actor.deps.settings.clone();
    settings.update(|s| s.sync.domains = all).await.unwrap();
    let mut plex = StoredConnection::new(SourceType::Plex);
    plex.server_url = Some(format!("https://me:{TOKEN}@plex/?X-Plex-Token={TOKEN}"));
    plex.token = Some(TOKEN.into());
    rig.connections.put(plex).await.unwrap();
    let received = json(&format!(
        r#"{{"version":2,"playlists":{},"app_state":{},"settings":{{"audio_normalization_enabled":true}}}}"#,
        playlists_with_tokens("Phone"),
        queue_with_tokens(&["a", "b"]),
    ));
    rig.snapshot(&received);
    rig.start().await;
    assert_eq!(rig.queue_state().entries.len(), 2);
    let engine = rig.actor.deps.engine.clone();
    engine.play_next(vec![song_with_token("x")]);
    engine.flush().await;
    rig.actor.observed.store(true, Ordering::SeqCst);
    rig.push_queue().await;
    rig.rename("Desktop").await;
    rig.upload_playlists().await;
    let target = rig.target.clone();
    assert!(rig.actor.push_domain(1, &target, None).await.unwrap());
    assert!(rig.actor.push_domain(2, &target, None).await.unwrap());
    let requests = rig.server.0.requests.lock().unwrap().clone();
    for namespace in [
        "app-state",
        "playlists",
        "settings",
        "provider-configuration",
    ] {
        let path = format!("/v1/state/{namespace}");
        assert!(requests.iter().any(|r| r.0 == path), "{namespace} was sent");
    }
    for (path, _, body) in &requests {
        assert!(
            !body.contains(TOKEN) && !path.contains(TOKEN),
            "{path}: {body}"
        );
    }
    // Everything else of the addresses is still there.
    let text = |namespace: &str| rig.pushes(namespace).last().unwrap().to_string();
    assert!(text("app-state").contains("http://plex/x.jpg?w=1"));
    assert!(text("playlists").contains("http://plex/i?w=1"));
    assert!(text("provider-configuration").contains(r#""base_url":"https://plex/""#));
}
#[tokio::test]
async fn tokens_in_the_playlists_of_the_server_cause_no_question() {
    let old = playlists_with_tokens("Phone");
    // Never agreed, but the same apart from the tokens.
    let mut rig = Rig::playlists().await;
    let clean = Remote::of(&object([("playlists", old.clone())])).playlists;
    assert!(!clean.to_string().contains(TOKEN));
    rig.actor
        .deps
        .db
        .call(move |c| import(c, Some(clean), None, &[]))
        .await
        .unwrap();
    rig.merge(&playlists_snapshot(1, old.clone())).await;
    assert!(!rig.asked());
    // A base from the time when addresses were compared as received.
    let base = rig.playlists_base().await;
    let target = rig.target.clone();
    rig.actor
        .record(
            SyncDomain::Playlists,
            &target,
            signatures::playlists(Some(&old)),
            base.local,
        )
        .await
        .unwrap();
    rig.rename("Desktop").await;
    rig.merge(&playlists_snapshot(1, old)).await;
    assert!(!rig.asked());
    assert_eq!(rig.pushed_playlists().len(), 1);
}
#[tokio::test]
async fn positions_in_a_received_queue_count_songs_that_cannot_be_read() {
    let mut rig = Rig::new(domains()).await;
    let queue = ["a", "b", "a", "c"];
    let mut state = paired_state(
        "a",
        &queue,
        Some(vec![jellyfin_link(1, "b", "a"), jellyfin_link(3, "a", "c")]),
    );
    let JsonElement::Object(map) = &mut state else {
        unreachable!()
    };
    map.insert(
        "current_queue_index".into(),
        JsonElement::Number("3".into()),
    );
    let Some(JsonElement::Array(songs)) = map.get_mut("queue") else {
        unreachable!()
    };
    // a, b, ?, a, c: b and a are not next to each other any more.
    songs.insert(
        2,
        json(r#"{"id":"n","title":"N","artist":"A","source":"FUTURE"}"#),
    );
    rig.snapshot(app_snapshot(1, state));
    rig.start().await;
    let queue = rig.queue_state();
    assert_eq!(queue.entries.len(), 4);
    assert_eq!(queue.cursor, 2);
    assert_eq!(queue.links(), [2].into());
}
#[tokio::test]
async fn other_addresses_for_the_same_songs_change_nothing() {
    let mut rig = Rig::new(domains()).await;
    rig.snapshot(app_snapshot(1, paired_state("a", &["a", "b"], None)));
    rig.start().await;
    let before = rig.queue_state();
    let mut remote = paired_state("a", &["a", "b"], None).to_string();
    remote = remote.replace(r#""url":"http://localhost/a","#, "");
    remote = remote.replace("http://localhost/b", "http://elsewhere/b");
    assert!(rig.actor.apply_app(&json(&remote), false).await.unwrap());
    assert_eq!(rig.queue_state(), before);
}

#[tokio::test]
async fn an_answer_to_an_earlier_question_changes_nothing() {
    for answer in [Some(true), Some(false), None] {
        let mut rig = Rig::in_conflict().await;
        let shown = rig.question();
        // The phone changes a pair again, and its notice arrives before the click.
        rig.snapshot(playlists_snapshot(
            3,
            playlists_payload("Phone", &[("b", "c")]),
        ));
        rig.receive_playlists(3).await;
        let command = match answer {
            Some(keep_local) => Command::Resolve(shown, keep_local),
            None => Command::Dismiss(shown),
        };
        rig.actor.command(command).await.unwrap();
        assert_eq!(rig.pushed_playlists(), [], "{answer:?}");
        assert_eq!(name_and_pairs(&rig.local_playlists().await).0, "Desktop");
        assert!(rig.asked(), "{answer:?}: the present question stays");
        assert_ne!(rig.question(), shown);
        // Its own answer counts, once.
        let present = rig.question();
        rig.answer(true).await;
        assert!(!rig.asked());
        assert_eq!(rig.pushed_playlists().len(), 1);
        rig.actor.command(Command::Dismiss(present)).await.unwrap();
        assert!(rig.actor.confirmed.is_some(), "nothing is open to dismiss");
    }
}
#[tokio::test]
async fn an_answer_given_while_a_notice_is_handled_changes_nothing() {
    let mut rig = Rig::in_conflict().await;
    let shown = rig.question();
    rig.snapshot(playlists_snapshot(
        3,
        playlists_payload("Phone", &[("b", "c")]),
    ));
    // The notice is being handled: the server takes its time to answer.
    rig.server.0.block.store(true, Ordering::SeqCst);
    let (_online, network) = watch::channel(true);
    rig.actor.deps.network = network;
    rig.actor.missed[1] = Some(Missed {
        version: Some(3),
        due: Instant::now(),
        retry: MIN_PUSH,
    });
    let mut state = rig.actor.state.subscribe();
    let asked = rig.server.0.requested.available_permits();
    let (commands, actor) = rig.run_actor();
    while rig.server.0.requested.available_permits() == asked {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    commands.send(Command::Resolve(shown, true)).unwrap();
    rig.server.0.block.store(false, Ordering::SeqCst);
    rig.server.0.release.add_permits(1);
    state.wait_for(|s| s.question != shown).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(state.borrow().playlist_confirmation_required);
    assert_eq!(rig.pushed_playlists(), []);
    let present = state.borrow().question;
    commands.send(Command::Resolve(present, true)).unwrap();
    state
        .wait_for(|s| !s.playlist_confirmation_required && s.status == KEPT_LOCAL)
        .await
        .unwrap();
    assert_eq!(rig.pushed_playlists().len(), 1);
    actor.abort();
}
/// `payload` with `artwork` as the address of every song's picture.
fn with_artwork(payload: &JsonElement, artwork: &str) -> JsonElement {
    let image = format!(r#""artist":"Artist","image_url":"{artwork}""#);
    json(&payload.to_string().replace(r#""artist":"Artist""#, &image))
}
#[tokio::test]
async fn connecting_with_the_same_data_asks_nothing() {
    let paired = playlists_payload("Same", &[("a", "b")]);
    // Only the settings differ in the last case.
    for (artwork, settings, asks) in [
        (None, None, false),
        (Some("http://other/a.jpg"), None, false),
        (None, Some(false), false),
        (None, Some(true), true),
    ] {
        let mut rig = Rig::playlists().await;
        let local = paired.clone();
        rig.sql_import(local).await;
        let store = rig.actor.deps.settings.clone();
        store
            .update(|s| s.sync.domains.settings = settings.is_some())
            .await
            .unwrap();
        let player = store.get().player;
        let strict = player.normalization_strict ^ settings.unwrap_or_default();
        let remote = artwork.map_or(paired.clone(), |url| with_artwork(&paired, url));
        rig.snapshot(json(&format!(
            r#"{{"version":4,"playlists":{remote},"settings":{}}}"#,
            signatures::settings_json(player.normalization_enabled, strict)
        )));
        rig.actor.command(Command::Connect).await.unwrap();
        let case = format!("artwork: {artwork:?}, settings: {settings:?}");
        assert_eq!(rig.actor.state.borrow().conflict_pending, asks, "{case}");
        assert!(!rig.asked(), "{case}");
        assert!(rig.actor.confirmed.is_some(), "{case}");
        assert_eq!(rig.pushed_playlists(), [], "{case}");
        // Both sides agree from now on.
        let local = signatures::playlists(Some(&rig.local_playlists().await));
        assert_eq!(rig.playlists_base().await.local, local, "{case}");
        assert!(rig.pairs_restored().await, "{case}");
        if asks {
            rig.answer(false).await;
            assert_eq!(store.get().player.normalization_strict, strict);
            assert_eq!(rig.pushes("settings"), [] as [JsonElement; 0]);
        }
    }
}
#[tokio::test]
async fn connecting_still_asks_about_other_playlists() {
    let mut rig = Rig::playlists().await;
    rig.sql_import(playlists_payload("Mine", &[])).await;
    rig.snapshot(playlists_snapshot(
        4,
        playlists_payload("Theirs", &[("a", "b")]),
    ));
    rig.actor.command(Command::Connect).await.unwrap();
    assert!(rig.actor.state.borrow().conflict_pending);
    assert!(!rig.pairs_restored().await);
    rig.answer(false).await;
    assert_eq!(name_and_pairs(&rig.local_playlists().await).0, "Theirs");
}
impl Rig {
    async fn sql_import(&self, playlists: JsonElement) {
        let db = &self.actor.deps.db;
        db.call(move |c| import(c, Some(playlists), None, &[]))
            .await
            .unwrap();
    }
    /// The address and the artwork of the songs in the only playlist.
    async fn stored_addresses(&self) -> Vec<(Option<String>, Option<String>)> {
        let data = self.actor.deps.transfer.snapshot().await.unwrap();
        let tracks = data.playlist_tracks.into_iter();
        tracks.map(|t| (t.url, t.image_url)).collect()
    }
}
#[tokio::test]
async fn received_playlists_leave_the_usable_addresses_of_their_songs() {
    let mut rig = Rig::synced_playlists().await;
    let mut server = StoredConnection::new(SourceType::Jellyfin);
    server.server_url = Some("http://me:pw@home/jf".into());
    rig.connections.put(server).await.unwrap();
    rig.sql(
        "UPDATE playlist_tracks SET url='http://10.0.0.2/' || track_id,
                                    image_url='http://10.0.0.2/' || track_id || '.jpg'
         WHERE track_id <> 'c';",
    )
    .await;
    let local = |id: &str| {
        (
            Some(format!("http://10.0.0.2/{id}")),
            Some(format!("http://10.0.0.2/{id}.jpg")),
        )
    };
    let receive = async |rig: &mut Rig, version, name: &str, artwork: &str| {
        let payload = with_artwork(&playlists_payload(name, &[]), artwork);
        rig.snapshot(playlists_snapshot(version, payload));
        rig.receive_playlists(version).await;
        assert_eq!(name_and_pairs(&rig.local_playlists().await).0, name);
    };
    // What the statement above changed is no edit by the user.
    let target = rig.target.clone();
    let base = rig.playlists_base().await;
    let now = signatures::playlists(Some(&rig.local_playlists().await));
    rig.actor
        .record(SyncDomain::Playlists, &target, base.remote, now)
        .await
        .unwrap();
    let elsewhere = "http://elsewhere/x.jpg";
    receive(&mut rig, 2, "Renamed", elsewhere).await;
    let c = (None, Some(elsewhere.to_owned()));
    assert_eq!(rig.stored_addresses().await, [local("a"), local("b"), c]);
    // That is nothing to send back.
    rig.upload_playlists().await;
    assert_eq!(rig.pushed_playlists(), []);
    // One of the connected server is usable too.
    let there = "http://home/jf/Items/x?tag=2";
    receive(&mut rig, 3, "Again", there).await;
    let images: Vec<_> = rig.stored_addresses().await;
    assert_eq!(images[0].0, local("a").0);
    assert!(images.iter().all(|t| t.1.as_deref() == Some(there)));
}
#[tokio::test]
async fn received_artwork_replaces_only_what_is_worse() {
    let mut rig = Rig::new(domains()).await;
    let mut server = StoredConnection::new(SourceType::Jellyfin);
    server.server_url = Some("http://home".into());
    rig.connections.put(server).await.unwrap();
    let state = |art: &str| {
        let song = Track {
            image_url: Some(art.into()),
            ..song("a")
        };
        let song = serde_json::to_string(&song).unwrap();
        json(&format!(
            r#"{{"current_track":{song},"queue":[{song}],"state":"paused"}}"#
        ))
    };
    let apply = async |rig: &mut Rig, art: &str| {
        assert!(rig.actor.apply_app(&state(art), false).await.unwrap());
        let track = rig.queue_state().current().unwrap().track.clone();
        track.image_url.unwrap()
    };
    let lan = "http://10.0.0.2/a.jpg";
    assert_eq!(apply(&mut rig, lan).await, lan, "the first one is taken");
    assert_eq!(apply(&mut rig, "http://elsewhere/a.jpg").await, lan);
    let there = "http://home/a.jpg?tag=1";
    assert_eq!(apply(&mut rig, there).await, there);
}
#[tokio::test]
async fn no_request_contains_an_unknown_parameter_of_an_address() {
    let mut rig = Rig::synced_playlists().await;
    let store = rig.actor.deps.settings.clone();
    store
        .update(|s| s.sync.domains.app_state = true)
        .await
        .unwrap();
    let private = |id: &str| Track {
        url: Some(format!("http://files/{id}.mp3?token={TOKEN}")),
        image_url: Some(format!("http://files/{id}.jpg?w=1&foo={TOKEN}")),
        ..song(id)
    };
    let engine = rig.actor.deps.engine.clone();
    engine.set_queue(vec![private("a")], 0, ChangeOrigin::User, false);
    engine.flush().await;
    rig.actor.observed.store(true, Ordering::SeqCst);
    let playlists = rig.actor.deps.playlists.clone();
    playlists.add_tracks("p", vec![private("d")]).await.unwrap();
    rig.push_queue().await;
    rig.upload_playlists().await;
    for namespace in ["app-state", "playlists"] {
        let sent = rig.pushes(namespace).last().unwrap().to_string();
        assert!(!sent.contains(TOKEN), "{namespace}: {sent}");
        assert!(sent.contains("http://files/"), "{namespace}: {sent}");
    }
    // They keep working here.
    let queue = rig.queue_state();
    assert_eq!(queue.current().unwrap().track, private("a"));
    let stored = rig.stored_addresses().await.pop().unwrap();
    assert_eq!(stored, (private("d").url, private("d").image_url));
}

#[tokio::test]
async fn an_answered_or_dismissed_question_takes_no_other_answer() {
    // The number stays on the screen until the window has drawn again.
    for first in [None, Some(true), Some(false)] {
        for second in [None, Some(true), Some(false)] {
            let case = format!("{first:?}, then {second:?}");
            let mut rig = Rig::in_conflict().await;
            let shown = rig.question();
            let click = |answer: Option<bool>| match answer {
                Some(keep_local) => Command::Resolve(shown, keep_local),
                None => Command::Dismiss(shown),
            };
            rig.actor.command(click(first)).await.unwrap();
            let pushed = rig.pushed_playlists();
            assert_eq!(pushed.len(), usize::from(first == Some(true)), "{case}");
            let local = rig.local_playlists().await;
            rig.actor.command(click(second)).await.unwrap();
            assert_eq!(rig.pushed_playlists(), pushed, "{case}");
            assert_eq!(rig.local_playlists().await, local, "{case}");
            assert!(rig.actor.confirmed.is_some(), "{case}");
            if first.is_some() {
                continue;
            }
            // Asked again, only the new number counts.
            rig.actor.command(Command::Pull).await.unwrap();
            assert!(rig.asked(), "{case}");
            assert_ne!(rig.question(), shown, "{case}");
            rig.actor.command(click(second)).await.unwrap();
            assert!(rig.asked(), "{case}");
            assert_eq!(rig.pushed_playlists(), [], "{case}");
            assert_eq!(rig.local_playlists().await, local, "{case}");
            rig.answer(true).await;
            assert_eq!(rig.pushed_playlists().len(), 1, "{case}");
        }
    }
}
#[tokio::test]
async fn a_dismissed_question_stays_unanswerable_after_a_restart() {
    let mut rig = Rig::in_conflict().await;
    rig.dismiss().await;
    rig.restart();
    rig.start().await;
    assert!(rig.actor.state.borrow().playlist_sync_paused);
    for question in 0..=rig.question() {
        rig.answer_to(question, true).await;
        rig.answer_to(question, false).await;
    }
    assert_eq!(rig.pushed_playlists(), []);
    assert_eq!(name_and_pairs(&rig.local_playlists().await).0, "Desktop");
    // Two notices about the same playlists leave a question that is open again as it is.
    rig.actor.command(Command::Pull).await.unwrap();
    let shown = rig.question();
    rig.actor.command(Command::Pull).await.unwrap();
    assert_eq!(rig.question(), shown);
}
#[tokio::test]
async fn a_cancelled_connection_takes_no_other_answer() {
    let mut rig = Rig::playlists().await;
    rig.sql_import(playlists_payload("Mine", &[])).await;
    rig.snapshot(playlists_snapshot(4, playlists_payload("Theirs", &[])));
    rig.actor.command(Command::Connect).await.unwrap();
    let shown = rig.question();
    rig.dismiss().await;
    for keep_local in [true, false] {
        rig.answer_to(shown, keep_local).await;
        rig.answer(keep_local).await;
    }
    assert_eq!(rig.pushed_playlists(), []);
    assert_eq!(name_and_pairs(&rig.local_playlists().await).0, "Mine");
    // Connecting again asks anew.
    rig.actor.command(Command::Connect).await.unwrap();
    rig.answer_to(shown, true).await;
    assert_eq!(rig.pushed_playlists(), []);
    rig.answer(true).await;
    assert_eq!(rig.pushed_playlists().len(), 1);
}
#[tokio::test]
async fn an_answer_that_could_not_be_stored_is_asked_for_again() {
    let mut rig = Rig::in_conflict().await;
    let shown = rig.question();
    rig.sql(
        "CREATE TRIGGER refuse BEFORE INSERT ON sync_playlist_answer
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    )
    .await;
    assert!(rig.actor.command(Command::Dismiss(shown)).await.is_err());
    rig.sql("DROP TRIGGER refuse;").await;
    assert!(rig.asked(), "the user has to choose again");
    rig.answer_to(shown, true).await;
    assert_eq!(rig.pushed_playlists(), []);
    rig.answer(true).await;
    assert_eq!(rig.pushed_playlists().len(), 1);
}
#[tokio::test]
async fn songs_that_come_back_as_they_were_sent_keep_their_addresses() {
    let mut rig = Rig::new(domains()).await;
    let mut server = StoredConnection::new(SourceType::Jellyfin);
    server.server_url = Some("http://home".into());
    rig.connections.put(server).await.unwrap();
    let full = |id: &str, copy: u8| Track {
        url: Some(format!("http://home/{id}{copy}.mp3?static=true&proxy=S")),
        image_url: Some(format!("http://home/{id}{copy}.jpg?w=1&proxy=S")),
        ..song(id)
    };
    let queue = [full("a", 1), full("b", 1), full("a", 2)];
    let state = |queue: &[Track]| {
        let queue: Vec<_> = queue.iter().map(|t| t.for_sharing().into_owned()).collect();
        json(&format!(
            r#"{{"current_track":{},"queue":{},"state":"paused"}}"#,
            serde_json::to_string(&queue[0]).unwrap(),
            serde_json::to_string(&queue).unwrap()
        ))
    };
    let engine = rig.actor.deps.engine.clone();
    engine.set_queue(queue.to_vec(), 0, ChangeOrigin::User, false);
    engine.flush().await;
    let before = rig.queue_state();
    for _ in 0..2 {
        assert!(rig.actor.apply_app(&state(&queue), false).await.unwrap());
        assert_eq!(rig.queue_state(), before);
    }
    // Another picture of the connected server is taken over, for that song only.
    let mut changed = queue.clone();
    changed[2].image_url = Some("http://home/new.jpg?w=1".into());
    assert!(rig.actor.apply_app(&state(&changed), false).await.unwrap());
    let tracks = |rig: &Rig| -> Vec<Track> {
        let queue = rig.queue_state();
        queue.entries.iter().map(|e| e.track.clone()).collect()
    };
    assert_eq!(tracks(&rig), changed);
    // Songs that were added or moved before them.
    let longer = [full("b", 1), full("a", 1), full("a", 2), full("a", 3)];
    let mut sent = longer.clone();
    sent[3].url = None;
    assert!(rig.actor.apply_app(&state(&sent), false).await.unwrap());
    let now = tracks(&rig);
    assert_eq!(now[..2], longer[..2]);
    assert_eq!(now[2].url, longer[2].url);
}
#[tokio::test]
async fn copies_of_a_song_keep_their_own_picture() {
    // Without a connected server.
    let mut rig = Rig::new(domains()).await;
    let with = |id: &str, image: Option<&str>| Track {
        image_url: image.map(str::to_owned),
        ..song(id)
    };
    let one = Some("http://one/a.jpg");
    let two = Some("http://two/a.jpg");
    for queue in [
        [with("a", one), with("a", two)],
        [with("a", two), with("a", one)],
        [with("a", None), with("a", two)],
        [with("a", one), with("a", None)],
    ] {
        let engine = rig.actor.deps.engine.clone();
        engine.set_queue(queue.to_vec(), 0, ChangeOrigin::User, false);
        engine.flush().await;
        let before = rig.queue_state();
        let received = json(&format!(
            r#"{{"current_track":{},"queue":{},"state":"paused"}}"#,
            serde_json::to_string(&queue[0]).unwrap(),
            serde_json::to_string(&queue).unwrap()
        ));
        assert!(rig.actor.apply_app(&received, false).await.unwrap());
        assert_eq!(rig.queue_state(), before);
    }
}
/// The queue was edited on another device, which has only the shared form of the addresses.
#[tokio::test]
async fn copies_of_a_song_keep_their_own_picture_when_they_move() {
    let copy = |host: &str| Track {
        image_url: (!host.is_empty()).then(|| format!("http://{host}/a.jpg?w=1&proxy=LOCAL")),
        ..song("a")
    };
    for connected in [false, true] {
        // The hosts of the pictures before and after each edit. "" has none.
        for (before, after) in [
            (&["one", "two"][..], &["two"][..]),
            (&["one", "two"], &["one"]),
            (&["one", "two"], &["two", "one"]),
            (&["one", "two", "three"], &["three", "one"]),
            (&["one", "two", "one"], &["two", "one", "one"]),
            (&["", "two"], &["two", ""]),
            (&["", "two"], &["two"]),
            (&["", "two"], &[""]),
            (&["one", ""], &["", "one"]),
        ] {
            let case = format!("{connected} {before:?} {after:?}");
            let mut rig = Rig::new(domains()).await;
            if connected {
                let mut server = StoredConnection::new(SourceType::Jellyfin);
                server.server_url = Some("http://home".into());
                rig.connections.put(server).await.unwrap();
            }
            let engine = rig.actor.deps.engine.clone();
            // And back again, which starts from what the first edit left.
            for (from, to) in [(before, after), (after, before)] {
                if from.len() < to.len() {
                    continue;
                }
                let queue = from.iter().map(|host| copy(host)).collect();
                engine.set_queue(queue, 0, ChangeOrigin::User, false);
                engine.flush().await;
                let expected: Vec<_> = to.iter().map(|host| copy(host)).collect();
                let sent: Vec<_> = expected.iter().map(|t| t.for_sharing()).collect();
                let received = json(&format!(
                    r#"{{"current_track":{},"queue":{},"state":"paused"}}"#,
                    serde_json::to_string(&sent[0]).unwrap(),
                    serde_json::to_string(&sent).unwrap()
                ));
                // The same message again changes nothing.
                for _ in 0..2 {
                    assert!(rig.actor.apply_app(&received, false).await.unwrap());
                    let queue = rig.queue_state();
                    let tracks = queue.entries.iter().map(|e| e.track.clone());
                    assert_eq!(tracks.collect::<Vec<_>>(), expected, "{case}");
                }
            }
        }
    }
}
/// A device that leaves pictures out, or has its own, does not tell which copy is which.
#[tokio::test]
async fn copies_of_a_song_without_a_known_picture_are_matched_in_order() {
    let mut rig = Rig::new(domains()).await;
    let copy = |image: Option<&str>| Track {
        image_url: image.map(str::to_owned),
        ..song("a")
    };
    let (one, two) = (Some("http://one/a.jpg"), Some("http://two/a.jpg"));
    let other = Some("http://other/a.jpg");
    for (local, received, expected) in [
        ([one, two], &[None, None][..], &[one, two][..]),
        ([one, None], &[None, None], &[one, None]),
        ([None, two], &[None, None], &[None, two]),
        ([one, two], &[None], &[one]),
        ([one, None], &[None], &[one]),
        ([one, two], &[other, other], &[one, two]),
        ([one, two], &[other, one], &[two, one]),
        ([one, two], &[one, two, other], &[one, two, one]),
    ] {
        let engine = rig.actor.deps.engine.clone();
        engine.set_queue(local.map(copy).to_vec(), 0, ChangeOrigin::User, false);
        engine.flush().await;
        let sent: Vec<_> = received.iter().copied().map(copy).collect();
        let state = json(&format!(
            r#"{{"current_track":{},"queue":{},"state":"paused"}}"#,
            serde_json::to_string(&sent[0]).unwrap(),
            serde_json::to_string(&sent).unwrap()
        ));
        assert!(rig.actor.apply_app(&state, false).await.unwrap());
        let queue = rig.queue_state();
        let images = queue.entries.iter().map(|e| e.track.image_url.as_deref());
        assert_eq!(
            images.collect::<Vec<_>>(),
            expected,
            "{local:?} {received:?}"
        );
    }
}
#[tokio::test]
async fn playlists_that_come_back_as_they_were_sent_keep_their_addresses() {
    let mut rig = Rig::synced_playlists().await;
    let mut server = StoredConnection::new(SourceType::Jellyfin);
    server.server_url = Some("http://home".into());
    rig.connections.put(server).await.unwrap();
    rig.sql(
        "UPDATE playlist_tracks SET url='http://home/' || track_id || '?proxy=S',
                                    image_url='http://home/' || track_id || '.jpg?w=1&proxy=S';
         UPDATE custom_playlists SET image_url='http://home/p.jpg?w=1&proxy=S';",
    )
    .await;
    let before = rig.stored_addresses().await;
    rig.upload_playlists().await;
    // The phone renames the playlist that it has got from here.
    let sent = rig.pushes("playlists").pop().expect("an upload");
    let sent = field(&sent, "data").to_string();
    assert!(!sent.contains("proxy"), "{sent}");
    let renamed = sent.replace(r#""name":"Base""#, r#""name":"Phone""#);
    assert_ne!(renamed, sent);
    rig.snapshot(playlists_snapshot(9, json(&renamed)));
    rig.receive_playlists(9).await;
    assert_eq!(name_and_pairs(&rig.local_playlists().await).0, "Phone");
    assert_eq!(rig.stored_addresses().await, before);
    let data = rig.actor.deps.transfer.snapshot().await.unwrap();
    let cover = data.custom_playlists[0].image_url.as_deref();
    assert_eq!(cover, Some("http://home/p.jpg?w=1&proxy=S"));
}
/// The phone removes the first of two copies of a song, or swaps them.
#[tokio::test]
async fn copies_of_a_song_in_an_edited_playlist_keep_their_addresses() {
    for connected in [false, true] {
        for swap in [false, true] {
            let case = format!("{connected} {swap}");
            let mut rig = Rig::synced_playlists().await;
            if connected {
                let mut server = StoredConnection::new(SourceType::Jellyfin);
                server.server_url = Some("http://home".into());
                rig.connections.put(server).await.unwrap();
            }
            rig.sql(
                "UPDATE playlist_tracks SET track_id='a', title='a',
                     url='http://home/' || position || '?proxy=LOCAL',
                     image_url='http://home/' || position || '.jpg?w=1&proxy=LOCAL';
                 DELETE FROM playlist_tracks WHERE position = 2;",
            )
            .await;
            let before = rig.stored_addresses().await;
            rig.upload_playlists().await;
            let sent = rig.pushes("playlists").pop().expect("an upload");
            let sent = field(&sent, "data").clone();
            // The echo of that changes nothing.
            rig.snapshot(playlists_snapshot(8, sent.clone()));
            rig.receive_playlists(8).await;
            rig.go_on().await;
            assert_eq!(rig.stored_addresses().await, before, "{case}");
            assert_eq!(rig.pushes("playlists").len(), 1, "{case}");
            assert!(!rig.asked(), "{case}");

            let mut playlists: serde_json::Value = serde_json::from_str(&sent.to_string()).unwrap();
            let rows = playlists[0]["tracks"].as_array_mut().unwrap();
            let mut expected = before;
            if swap {
                rows.reverse();
                expected.reverse();
            } else {
                rows.remove(0);
                expected.remove(0);
            }
            for (i, row) in rows.iter_mut().enumerate() {
                row["position"] = i.into();
            }
            rig.snapshot(playlists_snapshot(20, json(&playlists.to_string())));
            rig.receive_playlists(20).await;
            assert_eq!(rig.stored_addresses().await, expected, "{case}");
            // That is nothing to send back or to ask about.
            let agreed = rig.playlists_base().await;
            assert_eq!(agreed.local, agreed.remote, "{case}");
            rig.go_on().await;
            assert_eq!(rig.stored_addresses().await, expected, "{case}");
            assert_eq!(rig.playlists_base().await, agreed, "{case}");
            assert_eq!(rig.pushes("playlists").len(), 1, "{case}");
            assert!(!rig.asked(), "{case}");
        }
    }
}
#[tokio::test]
async fn no_request_contains_a_password_in_an_unusual_spelling() {
    let mut rig = Rig::synced_playlists().await;
    let store = rig.actor.deps.settings.clone();
    store
        .update(|s| {
            s.sync.domains.app_state = true;
            s.sync.domains.provider_configuration = true;
        })
        .await
        .unwrap();
    let mut server = StoredConnection::new(SourceType::Jellyfin);
    server.server_url = Some(format!("http:\\\\me:{TOKEN}@home"));
    rig.connections.put(server).await.unwrap();
    let private = |id: &str| Track {
        url: Some(format!("http:/me:{TOKEN}@home/{id}.mp3")),
        image_url: Some(format!("rtsp://me:{TOKEN}@home/{id}.jpg")),
        ..song(id)
    };
    let engine = rig.actor.deps.engine.clone();
    engine.set_queue(vec![private("a")], 0, ChangeOrigin::User, false);
    engine.flush().await;
    rig.actor.observed.store(true, Ordering::SeqCst);
    let playlists = rig.actor.deps.playlists.clone();
    playlists.add_tracks("p", vec![private("d")]).await.unwrap();
    rig.push_queue().await;
    rig.upload_playlists().await;
    let target = rig.target.clone();
    assert!(rig.actor.push_domain(2, &target, None).await.unwrap());
    for namespace in ["app-state", "playlists", "provider-configuration"] {
        let sent = rig.pushes(namespace).last().unwrap().to_string();
        assert!(!sent.contains(TOKEN), "{namespace}: {sent}");
        assert!(sent.contains("//home"), "{namespace}: {sent}");
    }
}

/// An agreement as an older version left it. The signatures were recorded by running the import of
/// that version with [`old_playlists`].
#[derive(Clone, Copy, Debug)]
struct OldVersion {
    commit: &'static str,
    paired: bool,
    /// Whether it knew song pairs: it kept and restored them.
    pairs_known: bool,
    remote: &'static str,
    local: &'static str,
}
const OLD_VERSIONS: [OldVersion; 4] = [
    OldVersion {
        commit: "bc5ec48",
        paired: false,
        pairs_known: false,
        remote: "38a626c0d422a845cb05bb32789c6e1e6a7e7501333e974a3ada03ec16d33d30",
        local: "1e319646adc85fca0c17d7db1375f230a3d5b10a64f67d42641d22448ccbb9a3",
    },
    OldVersion {
        commit: "bc5ec48",
        paired: true,
        pairs_known: false,
        remote: "c67c671fa78b4da81df34fb9f0fff786435b84307acf6115d323fcf12b20b267",
        local: "1e319646adc85fca0c17d7db1375f230a3d5b10a64f67d42641d22448ccbb9a3",
    },
    OldVersion {
        commit: "3feda31",
        paired: false,
        pairs_known: true,
        remote: "38a626c0d422a845cb05bb32789c6e1e6a7e7501333e974a3ada03ec16d33d30",
        local: "1e319646adc85fca0c17d7db1375f230a3d5b10a64f67d42641d22448ccbb9a3",
    },
    OldVersion {
        commit: "3feda31",
        paired: true,
        pairs_known: true,
        remote: "8d264630f1674bcac6300b141523cfa30765ff2fecd3c0883c796346b946d0fe",
        local: "291affe49ac2d873d44d8afad3ac44dbd8c955ccfae283c76184913421c23648",
    },
];
/// What reads the server first after the upgrade.
#[derive(Clone, Copy, Debug, PartialEq)]
enum First {
    Start,
    Reconnect,
    Notice,
    Upload,
    /// Playlist sync was off at the start and is turned on now.
    TurnedOn,
}
const FIRSTS: [First; 5] = [
    First::Start,
    First::Reconnect,
    First::Notice,
    First::Upload,
    First::TurnedOn,
];
/// In the order in which the phone sent them, which is not the one of an export.
const SENT_PAIRS: [(&str, &str); 2] = [("b", "c"), ("a", "b")];

/// Playlist `p` as it is on the server, with addresses as older versions sent them.
fn old_playlists(name: &str, paired: bool) -> JsonElement {
    let plain = playlists_payload(name, if paired { &SENT_PAIRS } else { &[] }).to_string();
    let mut parts = plain.split(r#""artist":"Artist""#);
    let mut text = parts.next().unwrap().replace(
        &format!(r#""name":"{name}""#),
        &format!(r#""name":"{name}","image_url":"{}""#, old_address("p")),
    );
    for (id, rest) in ["a", "b", "c"].into_iter().zip(parts) {
        text += r#""artist":"Artist","image_url":""#;
        text += &old_address(id);
        text += "\"";
        text += rest;
    }
    json(&text)
}
fn old_address(id: &str) -> String {
    format!("http://home/Items/{id}/Images/Primary?tag=1&api_key={TOKEN}")
}
/// As a version sends them that keeps credentials to itself.
fn without_tokens(playlists: &JsonElement) -> JsonElement {
    json(
        &playlists
            .to_string()
            .replace(&format!("&api_key={TOKEN}"), ""),
    )
}

impl Rig {
    /// This version, started for the first time on the data of `old`.
    async fn upgraded(old: OldVersion, addresses: bool) -> Self {
        let mut rig = Self::playlists().await;
        let agreed = if addresses {
            old_playlists("Base", old.paired)
        } else {
            playlists_payload("Base", if old.paired { &SENT_PAIRS } else { &[] })
        };
        rig.server
            .0
            .conditional_playlists
            .store(true, Ordering::SeqCst);
        rig.snapshot(playlists_snapshot(1, agreed.clone()));
        rig.sql_import(agreed.clone()).await;
        if addresses {
            rig.sql(
                "UPDATE custom_playlists SET image_url =
                     'http://home/Items/' || id || '/Images/Primary?tag=1&api_key=FAKE-TOKEN';
                 UPDATE playlist_tracks SET image_url =
                     'http://home/Items/' || track_id || '/Images/Primary?tag=1&api_key=FAKE-TOKEN';",
            )
            .await;
        }
        let has_links = old.paired && old.pairs_known;
        if !has_links {
            rig.set_pairs(&[]).await;
        }
        let local = signatures::playlists(Some(&rig.local_playlists().await));
        let base = if addresses {
            SyncSignatures {
                remote: old.remote.into(),
                local: old.local.into(),
            }
        } else {
            SyncSignatures {
                remote: signatures::playlists(Some(&agreed)),
                local,
            }
        };
        let key = rig.target.key();
        rig.actor
            .deps
            .db
            .call(move |c| {
                sync_state::set_base(c, SyncDomain::Playlists, &key, &base.remote, &base.local)?;
                c.execute("UPDATE sync_base SET had_pairs = ?1", [has_links])?;
                sync_state::record_version(c, &key, 1)?;
                if old.pairs_known {
                    sync_state::mark_pairs_restored(c, &key)?;
                }
                Ok(())
            })
            .await
            .unwrap();
        rig.restart();
        rig
    }
    async fn turn_playlists(&mut self, on: bool) {
        let settings = self.actor.deps.settings.clone();
        settings
            .update(|s| s.sync.domains.playlists = on)
            .await
            .unwrap();
        self.actor.command(Command::Domains).await.unwrap();
    }
    /// Starts the app; the phone and the user change `remote` and the local name meanwhile.
    async fn first(&mut self, first: First, remote: &JsonElement, edit: Option<&str>) {
        if first == First::TurnedOn {
            self.turn_playlists(false).await;
            self.start().await;
            self.actor.socket_due = None;
        } else {
            self.actor.set_confirmed(Some(self.target.clone()));
        }
        let version = field(remote, "version").as_long_lenient().unwrap();
        self.snapshot(remote);
        if let Some(name) = edit {
            self.rename(name).await;
        }
        match first {
            First::Start => {
                self.start().await;
                self.actor.socket_due = None;
            }
            First::Reconnect => self.merge(remote).await,
            First::Notice => self.receive_playlists(version).await,
            First::Upload => self.upload_playlists().await,
            First::TurnedOn => {
                self.receive_playlists(version).await;
                self.turn_playlists(true).await;
                assert!(self.actor.domains[0].due.is_some());
                self.upload_playlists().await;
            }
        }
    }
    /// Whatever else reads the server, again and after a restart.
    async fn go_on(&mut self) {
        for _ in 0..2 {
            let version = field(&json(&self.server.0.snapshot.lock().unwrap()), "version")
                .as_long_lenient()
                .unwrap();
            self.upload_playlists().await;
            self.receive_playlists(version + 1).await;
            self.upload_playlists().await;
            self.restart();
            self.start().await;
            self.actor.socket_due = None;
        }
    }
    async fn agreement(&self) -> (String, bool) {
        let read = |c: &mut ap_store::rusqlite::Connection| {
            Ok(c.query_row(
                "SELECT remote_sig, had_pairs FROM sync_base WHERE domain = 'playlists'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        };
        self.actor.deps.db.call(read).await.unwrap()
    }
    /// Both sides agree in the present format, and no address with a login has left this device.
    async fn assert_agreed(&self, paired: bool, case: &str) {
        let (signature, had_pairs) = self.agreement().await;
        assert!(signature.starts_with("2:"), "{case}: {signature}");
        assert_eq!(had_pairs, paired, "{case}");
        let local = signatures::playlists(Some(&self.local_playlists().await));
        assert_eq!(self.playlists_base().await.local, local, "{case}");
        assert!(self.pairs_restored().await, "{case}");
        self.assert_no_token(case);
    }
    fn assert_no_token(&self, case: &str) {
        let requests = self.server.0.requests.lock().unwrap();
        assert!(!requests.iter().any(|r| r.2.contains(TOKEN)), "{case}");
    }
    async fn local(&self) -> (String, JsonElement) {
        name_and_pairs(&self.local_playlists().await)
    }
}
fn named(name: &str, paired: bool) -> (String, JsonElement) {
    let pairs = if paired {
        pairs_json(&[("a", "b"), ("b", "c")])
    } else {
        JsonElement::Null
    };
    (name.to_owned(), pairs)
}

#[tokio::test]
async fn after_an_upgrade_an_edit_on_the_phone_arrives() {
    for old in OLD_VERSIONS {
        for first in FIRSTS {
            for (addresses, clean) in [(true, false), (true, true), (false, false)] {
                let case = format!("{old:?} {first:?} {addresses} {clean}");
                let mut rig = Rig::upgraded(old, addresses).await;
                let mut phone = if addresses {
                    old_playlists("Phone", old.paired)
                } else {
                    playlists_payload("Phone", if old.paired { &SENT_PAIRS } else { &[] })
                };
                if clean {
                    phone = without_tokens(&phone);
                }
                let phone = playlists_snapshot(2, phone);
                rig.first(first, &phone, None).await;
                if !addresses && matches!(first, First::Upload | First::TurnedOn) {
                    // Nothing to upload, so the server is not read before the next occasion.
                    assert_eq!(rig.pushed_playlists(), [], "{case}");
                    rig.merge(&phone).await;
                }
                assert_eq!(rig.pushed_playlists(), [], "{case}");
                assert!(!rig.asked(), "{case}");
                assert_eq!(rig.local().await, named("Phone", old.paired), "{case}");
                rig.assert_agreed(old.paired, &case).await;
                rig.go_on().await;
                assert_eq!(rig.pushed_playlists(), [], "{case}");
                assert!(!rig.asked(), "{case}");
                assert_eq!(rig.local().await, named("Phone", old.paired), "{case}");
            }
        }
    }
}
#[tokio::test]
async fn after_an_upgrade_an_edit_on_this_device_is_uploaded() {
    for old in OLD_VERSIONS {
        for first in FIRSTS {
            for addresses in [true, false] {
                let case = format!("{old:?} {first:?} {addresses}");
                let mut rig = Rig::upgraded(old, addresses).await;
                let server = json(&rig.server.0.snapshot.lock().unwrap());
                rig.first(first, &server, Some("Desktop")).await;
                let desktop = [named("Desktop", old.paired)];
                assert_eq!(rig.pushed_playlists(), desktop, "{case}");
                assert!(!rig.asked(), "{case}");
                rig.assert_agreed(old.paired, &case).await;
                rig.go_on().await;
                assert_eq!(rig.pushed_playlists(), desktop, "{case}");
                assert_eq!(rig.local().await, desktop[0], "{case}");
                assert!(!rig.asked(), "{case}");
            }
        }
    }
}
#[tokio::test]
async fn after_an_upgrade_edits_on_both_sides_ask_once() {
    for old in OLD_VERSIONS {
        for first in FIRSTS {
            let case = format!("{old:?} {first:?}");
            let phone = playlists_snapshot(2, old_playlists("Phone", old.paired));
            for keep_local in [true, false] {
                let mut rig = Rig::upgraded(old, true).await;
                rig.first(first, &phone, Some("Desktop")).await;
                assert!(rig.asked(), "{case}");
                let question = rig.question();
                rig.upload_playlists().await;
                rig.receive_playlists(3).await;
                assert_eq!(rig.question(), question, "{case}");
                assert_eq!(rig.pushed_playlists(), [], "{case}");
                assert_eq!(rig.local().await, named("Desktop", old.paired), "{case}");
                rig.answer(keep_local).await;
                let kept = named(if keep_local { "Desktop" } else { "Phone" }, old.paired);
                let pushed = &[kept.clone()][..usize::from(keep_local)];
                assert_eq!(rig.pushed_playlists(), pushed, "{case}");
                rig.assert_agreed(old.paired, &case).await;
                rig.go_on().await;
                assert!(!rig.asked(), "{case}");
                assert_eq!(rig.pushed_playlists(), pushed, "{case}");
                assert_eq!(rig.local().await, kept, "{case}");
            }
            // Cancel, then restarts with every way to read the server first.
            let mut rig = Rig::upgraded(old, true).await;
            rig.first(first, &phone, Some("Desktop")).await;
            rig.dismiss().await;
            for again in FIRSTS {
                rig.restart();
                rig.first(again, &phone, None).await;
                rig.upload_playlists().await;
                assert!(!rig.asked(), "{case} {again:?}");
                assert_eq!(rig.pushed_playlists(), [], "{case} {again:?}");
                assert_eq!(rig.local().await, named("Desktop", old.paired), "{case}");
            }
            // Without an answer the next start asks, and a further edit does not upload either.
            let mut rig = Rig::upgraded(old, true).await;
            rig.first(first, &phone, Some("Desktop")).await;
            for again in FIRSTS {
                rig.restart();
                rig.first(again, &phone, Some("Desktop again")).await;
                assert!(rig.asked(), "{case} {again:?}");
                assert_eq!(rig.pushed_playlists(), [], "{case} {again:?}");
            }
        }
    }
}
#[tokio::test]
async fn after_an_upgrade_without_edits_nothing_happens() {
    for old in OLD_VERSIONS {
        for first in FIRSTS {
            // The phone can have sent the same playlists again, without logins.
            for clean in [false, true] {
                let case = format!("{old:?} {first:?} {clean}");
                let mut rig = Rig::upgraded(old, true).await;
                let mut server = json(&rig.server.0.snapshot.lock().unwrap());
                if clean {
                    server = playlists_snapshot(2, without_tokens(field(&server, "playlists")));
                }
                rig.first(first, &server, None).await;
                assert!(!rig.asked(), "{case}");
                rig.assert_agreed(old.paired, &case).await;
                let agreed = rig.agreement().await;
                rig.go_on().await;
                assert!(!rig.asked(), "{case}");
                assert_eq!(rig.pushed_playlists(), [], "{case}");
                assert_eq!(rig.local().await, named("Base", old.paired), "{case}");
                assert_eq!(rig.agreement().await, agreed, "{case}");
                // Nothing is dirty any more, so the server is not even read.
                let requests = rig.paths().len();
                rig.upload_playlists().await;
                assert_eq!(rig.paths().len(), requests, "{case}");
            }
        }
    }
}
#[tokio::test]
async fn after_an_upgrade_a_new_picture_is_still_noticed() {
    for old in OLD_VERSIONS {
        for first in FIRSTS {
            let case = format!("{old:?} {first:?}");
            let mut rig = Rig::upgraded(old, true).await;
            let server = json(&rig.server.0.snapshot.lock().unwrap());
            rig.first(first, &server, None).await;
            // One made on the phone.
            let phone = old_playlists("Base", old.paired).to_string();
            let phone = phone.replace("/p/Images/Primary?tag=1", "/p/Images/Primary?tag=2");
            rig.snapshot(playlists_snapshot(2, json(&phone)));
            rig.receive_playlists(2).await;
            assert!(!rig.asked(), "{case}");
            assert_eq!(rig.pushed_playlists(), [], "{case}");
            let local = rig.local_playlists().await.to_string();
            assert!(local.contains("/p/Images/Primary?tag=2"), "{case}: {local}");
            // One made here.
            rig.sql(
                "UPDATE custom_playlists SET image_url =
                     'http://home/Items/p/Images/Primary?tag=3&api_key=FAKE-TOKEN'",
            )
            .await;
            rig.upload_playlists().await;
            let sent = rig.pushes("playlists").pop().expect("an upload");
            assert!(
                sent.to_string().contains("/p/Images/Primary?tag=3"),
                "{case}"
            );
            assert!(!rig.asked(), "{case}");
            rig.assert_agreed(old.paired, &case).await;
        }
    }
}
/// Also without addresses that were signed differently.
#[tokio::test]
async fn after_an_upgrade_edits_on_both_sides_ask_without_logins_too() {
    for old in OLD_VERSIONS {
        for first in FIRSTS {
            let case = format!("{old:?} {first:?}");
            let mut rig = Rig::upgraded(old, false).await;
            let pairs: &[_] = if old.paired { &SENT_PAIRS } else { &[] };
            let phone = playlists_snapshot(2, playlists_payload("Phone", pairs));
            rig.first(first, &phone, Some("Desktop")).await;
            assert!(rig.asked(), "{case}");
            assert_eq!(rig.pushed_playlists(), [], "{case}");
        }
    }
}
/// The first upload after the upgrade fails, or its reply is lost, or the phone is faster.
#[tokio::test]
async fn after_an_upgrade_a_failed_upload_is_decided_again() {
    for old in OLD_VERSIONS {
        for first in FIRSTS {
            let case = format!("{old:?} {first:?}");
            let base = playlists_snapshot(1, old_playlists("Base", old.paired));
            let desktop = named("Desktop", old.paired);

            let mut rig = Rig::upgraded(old, true).await;
            rig.server.0.failed_push.store(true, Ordering::SeqCst);
            rig.first(first, &base, Some("Desktop")).await;
            rig.server.0.failed_push.store(false, Ordering::SeqCst);
            rig.restart();
            rig.first(first, &base, None).await;
            assert!(!rig.asked(), "{case}");
            assert_eq!(rig.pushed_playlists().len(), 2, "{case}");
            assert_eq!(rig.local().await, desktop, "{case}");
            rig.assert_agreed(old.paired, &case).await;

            let mut rig = Rig::upgraded(old, true).await;
            rig.server.0.lost_reply.store(true, Ordering::SeqCst);
            rig.first(first, &base, Some("Desktop")).await;
            rig.go_on().await;
            assert!(!rig.asked(), "{case}");
            assert_eq!(rig.pushed_playlists().len(), 1, "{case}");
            assert_eq!(rig.local().await, desktop, "{case}");
            rig.assert_agreed(old.paired, &case).await;

            let mut rig = Rig::upgraded(old, true).await;
            let phone = playlists_snapshot(2, old_playlists("Phone", old.paired));
            *rig.server.0.playlist_put_race.lock().unwrap() = Some(phone.clone());
            rig.first(first, &base, Some("Desktop")).await;
            assert_eq!(rig.pushed_playlists().len(), 1, "{case}");
            assert!(!rig.asked(), "{case}");
            rig.upload_playlists().await;
            assert!(rig.asked(), "{case}");
            assert_eq!(rig.pushed_playlists().len(), 1, "{case}");
            let server = json(&rig.server.0.snapshot.lock().unwrap());
            assert_eq!(server, phone, "{case}");
        }
    }
}
/// The restore of pairs and the new agreement belong together.
#[tokio::test]
async fn after_an_upgrade_a_failed_check_leaves_the_old_agreement() {
    for old in OLD_VERSIONS {
        let mut rig = Rig::upgraded(old, true).await;
        rig.actor.set_confirmed(Some(rig.target.clone()));
        rig.sql(
            "CREATE TRIGGER fail BEFORE UPDATE ON sync_base
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .await;
        let before = (rig.playlists_base().await, rig.agreement().await);
        let phone = playlists_snapshot(2, old_playlists("Phone", old.paired));
        rig.snapshot(&phone);
        rig.upload_playlists().await;
        assert_eq!(rig.pushed_playlists(), []);
        let after = (rig.playlists_base().await, rig.agreement().await);
        assert_eq!(after, before);
        assert_eq!(rig.pairs_restored().await, old.pairs_known);
        rig.sql("DROP TRIGGER fail;").await;
        rig.upload_playlists().await;
        assert_eq!(rig.local().await, named("Phone", old.paired));
        assert_eq!(rig.pushed_playlists(), []);
        rig.assert_agreed(old.paired, old.commit).await;
    }
}
/// The older version had uploaded its playlists last, so both signatures are about its export.
#[tokio::test]
async fn after_an_upgrade_an_uploaded_agreement_is_understood_too() {
    for old in OLD_VERSIONS {
        for first in FIRSTS {
            for (phone_edits, desktop_edits) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let case = format!("{old:?} {first:?} {phone_edits} {desktop_edits}");
                let paired = old.paired && old.pairs_known;
                let exported = |name| {
                    let playlists = old_playlists(name, paired).to_string();
                    json(&playlists.replace(r#","is_distinct":false"#, ""))
                };
                let old = OldVersion {
                    remote: old.local,
                    ..old
                };
                assert_eq!(signatures::playlists(Some(&exported("Base"))), old.local);
                let mut rig = Rig::upgraded(old, true).await;
                let server = if phone_edits {
                    playlists_snapshot(2, exported("Phone"))
                } else {
                    playlists_snapshot(1, exported("Base"))
                };
                rig.first(first, &server, desktop_edits.then_some("Desktop"))
                    .await;
                assert_eq!(rig.asked(), phone_edits && desktop_edits, "{case}");
                let uploads = usize::from(desktop_edits && !phone_edits);
                let desktop = [named("Desktop", paired)];
                assert_eq!(rig.pushed_playlists(), desktop[..uploads], "{case}");
                rig.go_on().await;
                assert_eq!(rig.pushed_playlists(), desktop[..uploads], "{case}");
                let name = match (phone_edits, desktop_edits) {
                    (_, true) => "Desktop",
                    (true, false) => "Phone",
                    (false, false) => "Base",
                };
                assert_eq!(rig.local().await, named(name, paired), "{case}");
                if !(phone_edits && desktop_edits) {
                    rig.assert_agreed(paired, &case).await;
                }
            }
        }
    }
}
/// An edit here can remove the only address that was signed differently.
#[tokio::test]
async fn after_an_upgrade_a_removed_picture_does_not_hide_the_old_agreement() {
    for first in FIRSTS {
        for phone_edits in [false, true] {
            let case = format!("{first:?} {phone_edits}");
            let mut rig = Rig::upgraded(OLD_VERSIONS[0], true).await;
            rig.sql(
                "UPDATE custom_playlists SET image_url = NULL;
                 UPDATE playlist_tracks SET image_url = NULL;",
            )
            .await;
            let name = if phone_edits { "Phone" } else { "Base" };
            let version = if phone_edits { 2 } else { 1 };
            let server = playlists_snapshot(version, old_playlists(name, false));
            rig.first(first, &server, None).await;
            assert_eq!(rig.asked(), phone_edits, "{case}");
            let uploads = usize::from(!phone_edits);
            assert_eq!(
                rig.pushed_playlists(),
                [named("Base", false)][..uploads],
                "{case}"
            );
        }
    }
}

/// Whatever reads the server first: edits on both sides ask, also without pairs, and again for the
/// next ones.
#[tokio::test]
async fn unpaired_edits_on_both_sides_always_ask() {
    let playlists = |name: &str| playlists_payload(name, &[]);
    for first in FIRSTS {
        for keep_local in [true, false] {
            for restart in [false, true] {
                let case = format!("{first:?} {keep_local} {restart}");
                let mut rig = Rig::synced_playlists().await;
                for round in 1..3 {
                    let (desktop, phone) = (format!("Desktop {round}"), format!("Phone {round}"));
                    rig.restart();
                    let pushed = rig.pushed_playlists().len();
                    let server = json(&rig.server.0.snapshot.lock().unwrap());
                    let version = field(&server, "version").as_long_lenient().unwrap() + 1;
                    let remote = playlists_snapshot(version, playlists(&phone));
                    rig.first(first, &remote, Some(&desktop)).await;
                    assert!(rig.asked(), "{case}");
                    let question = rig.question();
                    rig.upload_playlists().await;
                    rig.receive_playlists(version + 1).await;
                    assert_eq!(rig.question(), question, "{case}");
                    if restart {
                        rig.restart();
                        rig.first(first, &remote, None).await;
                        assert!(rig.asked(), "{case}");
                    }
                    assert_eq!(rig.pushed_playlists().len(), pushed, "{case}");
                    assert_eq!(rig.local().await, named(&desktop, false), "{case}");
                    rig.answer(keep_local).await;
                    rig.go_on().await;
                    assert!(!rig.asked(), "{case}");
                    let kept = if keep_local { &desktop } else { &phone };
                    assert_eq!(rig.local().await, named(kept, false), "{case}");
                    let sent = rig.pushed_playlists().split_off(pushed);
                    let uploads = usize::from(keep_local);
                    assert_eq!(sent, [named(&desktop, false)][..uploads], "{case}");
                }
            }
        }
        // One edit, or the same one on both sides, asks nothing.
        for (desktop, phone) in [
            (None, Some("Phone")),
            (Some("Desktop"), None),
            (Some("Same"), Some("Same")),
        ] {
            let case = format!("{first:?} {desktop:?} {phone:?}");
            let mut rig = Rig::synced_playlists().await;
            rig.restart();
            let edit = if desktop == phone {
                rig.rename("Same").await;
                None
            } else {
                desktop
            };
            let remote = match phone {
                None => playlists_snapshot(1, playlists("Base")),
                Some("Same") => playlists_snapshot(2, rig.local_playlists().await),
                Some(name) => playlists_snapshot(2, playlists(name)),
            };
            rig.first(first, &remote, edit).await;
            rig.go_on().await;
            assert!(!rig.asked(), "{case}");
            let kept = named(desktop.or(phone).unwrap(), false);
            assert_eq!(rig.local().await, kept, "{case}");
            let uploads = usize::from(phone.is_none());
            assert_eq!(rig.pushed_playlists(), [kept][..uploads], "{case}");
        }
    }
}
/// Connecting uploads to an account without playlists, but not over a deletion of all of them,
/// whether they were edited here or not.
#[tokio::test]
async fn connecting_again_asks_when_the_server_lost_the_playlists_that_were_edited_here() {
    for edited in [true, false] {
        for keep_local in [true, false] {
            let case = format!("{edited} {keep_local}");
            let mut rig = Rig::synced_playlists().await;
            if edited {
                rig.rename("Desktop").await;
            }
            let name = if edited { "Desktop" } else { "Base" };
            rig.snapshot(playlists_snapshot(2, json("[]")));
            rig.actor.command(Command::Connect).await.unwrap();
            assert!(rig.asked(), "{case}");
            assert_eq!(rig.local().await, named(name, false), "{case}");
            assert_eq!(rig.status(), PAUSED);
            assert_eq!(rig.pushed_playlists(), [], "{case}");
            rig.actor.command(Command::Connect).await.unwrap();
            assert_eq!(rig.pushed_playlists(), [], "{case}");
            assert!(rig.asked(), "{case}");
            rig.answer(keep_local).await;
            assert!(!rig.asked(), "{case}");
            if keep_local {
                assert_eq!(rig.pushed_playlists(), [named(name, false)], "{case}");
            } else {
                assert_eq!(rig.pushed_playlists(), [], "{case}");
                assert_eq!(rig.local_playlists().await, json("[]"), "{case}");
            }
        }
    }
}

/// Cancel puts the question off for everything that happens by itself, but not for the button.
#[tokio::test]
async fn connecting_again_after_cancel_brings_the_question_back() {
    for restart in [false, true] {
        for keep_local in [true, false] {
            let case = format!("{restart} {keep_local}");
            let mut rig = Rig::synced_playlists().await;
            rig.rename("Desktop").await;
            let emptied = playlists_snapshot(2, json("[]"));
            rig.snapshot(&emptied);
            rig.actor.command(Command::Connect).await.unwrap();
            assert!(rig.asked(), "{case}");
            for _ in 0..2 {
                let question = rig.question();
                rig.dismiss().await;
                for first in FIRSTS {
                    if restart {
                        rig.restart();
                    }
                    rig.first(first, &emptied, None).await;
                    rig.receive_playlists(3).await;
                    rig.upload_playlists().await;
                    rig.merge(&emptied).await;
                    assert!(!rig.asked(), "{case} {first:?}");
                }
                rig.actor.command(Command::Connect).await.unwrap();
                assert!(rig.asked(), "{case}");
                assert_eq!(rig.status(), PAUSED, "{case}");
                if !restart {
                    assert_ne!(rig.question(), question, "{case}");
                }
            }
            assert_eq!(rig.pushed_playlists(), [], "{case}");
            assert_eq!(rig.local().await, named("Desktop", false), "{case}");
            rig.answer(keep_local).await;
            assert!(!rig.asked(), "{case}");
            let kept = &[named("Desktop", false)][..usize::from(keep_local)];
            assert_eq!(rig.pushed_playlists(), kept, "{case}");
            if !keep_local {
                assert_eq!(rig.local_playlists().await, json("[]"), "{case}");
            }
        }
    }
}

#[tokio::test]
async fn connect_after_cancel_does_not_seed_an_emptied_server() {
    for paired in [false, true] {
        for edited in [false, true] {
            for keep_local in [false, true] {
                let case = format!("paired={paired} edited={edited} keep_local={keep_local}");
                let mut rig = Rig::playlists().await;
                let pairs: &[(&str, &str)] = if paired { &SENT_PAIRS } else { &[] };
                let baseline = playlists_snapshot(1, playlists_payload("Base", pairs));
                rig.snapshot(&baseline);
                rig.merge(&baseline).await;
                rig.server
                    .0
                    .conditional_playlists
                    .store(true, Ordering::SeqCst);
                let emptied = playlists_snapshot(2, json("[]"));
                rig.snapshot(&emptied);
                rig.receive_playlists(2).await;
                assert!(rig.asked(), "{case}");

                for round in 0..2 {
                    rig.dismiss().await;
                    rig.receive_playlists(3).await;
                    assert!(!rig.asked(), "{case}: notice");
                    rig.upload_playlists().await;
                    assert!(!rig.asked(), "{case}: upload check");
                    rig.merge(&emptied).await;
                    assert!(!rig.asked(), "{case}: reconnect");
                    if round == 1 {
                        rig.restart();
                        rig.start().await;
                        assert!(!rig.asked(), "{case}: restart");
                        if edited {
                            rig.rename("Edited").await;
                        }
                    }
                    rig.actor.command(Command::Connect).await.unwrap();
                    assert_eq!(rig.pushed_playlists(), [], "{case}: Connect must not seed");
                    assert!(rig.asked(), "{case}: Connect must ask");
                }

                let expected = named(if edited { "Edited" } else { "Base" }, paired);
                assert_eq!(rig.local().await, expected, "{case}");
                rig.answer(keep_local).await;
                assert!(!rig.asked(), "{case}");
                if keep_local {
                    assert_eq!(
                        rig.pushed_playlists(),
                        std::slice::from_ref(&expected),
                        "{case}"
                    );
                    assert_eq!(rig.local().await, expected, "{case}");
                } else {
                    assert_eq!(rig.pushed_playlists(), [], "{case}");
                    assert_eq!(rig.local_playlists().await, json("[]"), "{case}");
                }
            }
        }
    }
}

#[tokio::test]
async fn first_connect_to_empty_account_seeds_without_asking_even_on_retry() {
    for paired in [false, true] {
        for reconnect in [None, Some(false), Some(true)] {
            let mut rig = Rig::playlists().await;
            let pairs: &[(&str, &str)] = if paired { &SENT_PAIRS } else { &[] };
            rig.sql_import(playlists_payload("Local", pairs)).await;
            rig.snapshot(playlists_snapshot(1, json("[]")));
            rig.server
                .0
                .failed_push
                .store(reconnect.is_some(), Ordering::SeqCst);

            rig.actor.command(Command::Connect).await.unwrap();
            assert!(!rig.asked());
            let expected = named("Local", paired);
            assert_eq!(rig.pushed_playlists(), std::slice::from_ref(&expected));
            if let Some(reconnect) = reconnect {
                rig.server.0.failed_push.store(false, Ordering::SeqCst);
                if reconnect {
                    rig.actor.command(Command::Connect).await.unwrap();
                } else {
                    rig.upload_playlists().await;
                }
                assert!(!rig.asked());
                assert_eq!(rig.pushed_playlists(), [expected.clone(), expected]);
            }
        }
    }
}

/// A standard playlist and a combined one of it with the stored song count `count`.
fn combined(name: &str, count: i64, standard_count: i64) -> JsonElement {
    let standard = playlists_payload("Base", &[]).to_string();
    let standard = standard.replace(
        r#""track_count":3"#,
        &format!(r#""track_count":{standard_count}"#),
    );
    json(&format!(
        r#"{},{{"playlist":{{"id":"u","name":"{name}","created_at":1700000000,"updated_at":1700000000,"track_count":{count},"playlist_type":"union","is_distinct":false}},"tracks":[],"union_sources":[{{"id":1,"union_playlist_id":"u","source_type":"custom","source_playlist_id":"p","position":0,"added_at":1700000000}}]}}]"#,
        standard.strip_suffix(']').unwrap()
    ))
}
/// Every device counts the songs of a combined playlist itself, which is no edit by the user.
#[tokio::test]
async fn song_counts_of_combined_playlists_alone_cause_no_question_and_no_upload() {
    // The counts here and on the server, which were 3 when both sides agreed.
    for (here, there) in [(5, 3), (3, 4), (5, 4)] {
        for agreement in ["present", "old", "none"] {
            for first in FIRSTS.map(Some).into_iter().chain([None]) {
                let case = format!("{here} {there} {agreement} {first:?}");
                if (here == 3 || agreement == "none")
                    && matches!(first, Some(First::Upload | First::TurnedOn))
                {
                    // Without a difference here, or an agreement, these do not read the server.
                    continue;
                }
                let mut rig = Rig::playlists().await;
                let agreed = playlists_snapshot(1, combined("Both", 3, 3));
                rig.snapshot(&agreed);
                rig.merge(&agreed).await;
                match agreement {
                    "old" => {
                        rig.sql("UPDATE sync_base SET remote_sig = substr(remote_sig, 3)")
                            .await;
                    }
                    "none" => rig.sql("DELETE FROM sync_base").await,
                    _ => {}
                }
                if here == 5 {
                    rig.sql("UPDATE custom_playlists SET track_count = 5 WHERE id = 'u'")
                        .await;
                }
                let before = rig.local_playlists().await;
                let server = playlists_snapshot(2, combined("Both", there, 3));
                rig.snapshot(&server);
                rig.restart();
                if let Some(first) = first {
                    rig.first(first, &server, None).await;
                } else {
                    rig.actor.command(Command::Connect).await.unwrap();
                }
                for _ in 0..2 {
                    assert!(!rig.asked(), "{case}");
                    assert!(!rig.actor.state.borrow().conflict_pending, "{case}");
                    assert_eq!(rig.pushes("playlists").len(), 0, "{case}");
                    assert_eq!(rig.local_playlists().await, before, "{case}");
                    // Each side with its own count, in the present format.
                    let base = rig.playlists_base().await;
                    assert_eq!(base.local, signatures::playlists(Some(&before)), "{case}");
                    assert_eq!(base.remote, Remote::of(&server).signature, "{case}");
                    assert!(rig.agreement().await.0.starts_with("2:"), "{case}");
                    rig.go_on().await;
                }
                // An edit by the user still goes its way, on either side.
                rig.rename("Edited").await;
                rig.upload_playlists().await;
                assert!(!rig.asked(), "{case}");
                assert_eq!(rig.pushes("playlists").len(), 1, "{case}");
            }
        }
    }
}
#[tokio::test]
async fn song_counts_change_nothing_when_anything_else_differs() {
    for first in FIRSTS {
        // The combined playlist on the server: its name, its count and the count of the standard one.
        for (edited, name, count, standard, asks) in [
            // The phone has renamed it; what is stored here is what was agreed.
            (false, "Phone", 3, 3, false),
            (false, "Phone", 4, 3, false),
            // The count of another kind of playlist is an ordinary difference.
            (false, "Both", 3, 4, false),
            // Both have renamed something.
            (true, "Phone", 3, 3, true),
            (true, "Phone", 4, 3, true),
        ] {
            if matches!(first, First::Upload | First::TurnedOn) && !edited {
                // Without a difference here these do not read the server.
                continue;
            }
            let case = format!("{first:?} {edited} {name} {count} {standard}");
            let mut rig = Rig::playlists().await;
            let agreed = playlists_snapshot(1, combined("Both", 3, 3));
            rig.snapshot(&agreed);
            rig.merge(&agreed).await;
            let server = playlists_snapshot(2, combined(name, count, standard));
            rig.restart();
            rig.first(first, &server, edited.then_some("Desktop")).await;
            assert_eq!(rig.asked(), asks, "{case}");
            assert_eq!(rig.pushes("playlists").len(), 0, "{case}");
            let local = signatures::playlists(Some(&rig.local_playlists().await));
            // As this device writes it.
            let sent = combined(name, count, standard).to_string();
            let sent = json(&sent.replace(r#","is_distinct":false"#, ""));
            let taken = local == signatures::playlists(Some(&sent));
            assert_eq!(taken, !asks, "{case}");
        }
    }
}

/// All playlists were deleted on the phone; nothing was changed or cancelled here.
#[tokio::test]
async fn connecting_asks_before_it_brings_deleted_playlists_back() {
    let old = OLD_VERSIONS.map(Some).into_iter();
    let agreements = [false, true].map(|paired| (paired, None)).into_iter();
    let agreements = agreements.chain(old.map(|old| (old.unwrap().paired, old)));
    for (paired, old) in agreements {
        for restart in [false, true] {
            // Keep local, use server or Cancel.
            for answer in [Some(true), Some(false), None] {
                let case = format!("{paired} {old:?} {restart} {answer:?}");
                let mut rig = if let Some(old) = old {
                    Rig::upgraded(old, true).await
                } else {
                    let mut rig = Rig::playlists().await;
                    let pairs: &[_] = if paired { &SENT_PAIRS } else { &[] };
                    let agreed = playlists_snapshot(1, playlists_payload("Base", pairs));
                    rig.snapshot(&agreed);
                    rig.merge(&agreed).await;
                    rig
                };
                // The server keeps what it gets.
                rig.server
                    .0
                    .conditional_playlists
                    .store(true, Ordering::SeqCst);
                // The first older version did not keep pairs.
                let base = named("Base", paired && old.is_none_or(|old| old.pairs_known));
                rig.snapshot(playlists_snapshot(2, json("[]")));
                if restart {
                    rig.restart();
                }
                for _ in 0..2 {
                    rig.actor.command(Command::Connect).await.unwrap();
                    assert!(rig.asked(), "{case}");
                    assert_eq!(rig.status(), PAUSED, "{case}");
                    assert_eq!(rig.pushed_playlists(), [], "{case}");
                    assert_eq!(rig.local().await, base, "{case}");
                }
                match answer {
                    Some(keep_local) => rig.answer(keep_local).await,
                    None => rig.dismiss().await,
                }
                rig.go_on().await;
                assert!(!rig.asked(), "{case}");
                let uploads = usize::from(answer == Some(true));
                let pushed = &[base.clone()][..uploads];
                assert_eq!(rig.pushed_playlists(), pushed, "{case}");
                if answer == Some(false) {
                    assert_eq!(rig.local_playlists().await, json("[]"), "{case}");
                } else {
                    assert_eq!(rig.local().await, base, "{case}");
                }
                if answer.is_none() {
                    rig.actor.command(Command::Connect).await.unwrap();
                    assert!(rig.asked(), "{case}");
                    assert_eq!(rig.pushed_playlists(), [], "{case}");
                }
            }
        }
    }
}
/// Other data that differs is part of one question about everything; the same data asks nothing
/// and does not hide the question about the playlists.
#[tokio::test]
async fn connecting_to_emptied_playlists_overwrites_no_other_data_before_the_answer() {
    for (settings_differ, queue) in [(false, false), (true, false), (false, true), (true, true)] {
        for answer in [Some(true), Some(false), None] {
            let case = format!("{settings_differ} {queue} {answer:?}");
            let mut rig = Rig::synced_playlists().await;
            let settings = rig.actor.deps.settings.clone();
            settings
                .update(|s| {
                    s.sync.domains.settings = true;
                    s.sync.domains.app_state = true;
                })
                .await
                .unwrap();
            rig.queue("local").await;
            let here = settings.get().player.normalization_enabled;
            let there = here != settings_differ;
            let strict = settings.get().player.normalization_strict;
            let mut server = vec![
                ("version", JsonElement::Number("2".into())),
                ("playlists", json("[]")),
                ("settings", signatures::settings_json(there, strict)),
            ];
            if queue {
                server.push(("app_state", state("remote")));
            }
            let server = server
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value));
            rig.snapshot(JsonElement::Object(server.collect()));
            rig.actor.command(Command::Connect).await.unwrap();
            let everything = settings_differ || queue;
            assert_eq!(
                rig.actor.state.borrow().conflict_pending,
                everything,
                "{case}"
            );
            assert_eq!(rig.asked(), !everything, "{case}");
            assert_eq!(rig.pushed_playlists(), [], "{case}");
            if everything {
                assert_eq!(rig.pushes("settings").len(), 0, "{case}");
                assert_eq!(rig.pushes("app-state").len(), 0, "{case}");
            }
            for push in rig.pushes("settings") {
                let same = signatures::settings_json(there, strict);
                assert_eq!(field(&push, "data"), &same, "{case}");
            }
            match answer {
                Some(keep_local) => rig.answer(keep_local).await,
                None => rig.dismiss().await,
            }
            assert!(!rig.asked(), "{case}");
            assert!(!rig.actor.state.borrow().conflict_pending, "{case}");
            let uploads = usize::from(answer == Some(true));
            let base = named("Base", false);
            assert_eq!(rig.pushed_playlists(), [base.clone()][..uploads], "{case}");
            if answer == Some(false) {
                assert_eq!(rig.local_playlists().await, json("[]"), "{case}");
                assert_eq!(settings.get().player.normalization_enabled, there, "{case}");
            } else {
                assert_eq!(rig.local().await, base, "{case}");
                assert_eq!(settings.get().player.normalization_enabled, here, "{case}");
            }
        }
    }
}
#[tokio::test]
async fn connecting_to_an_account_that_was_always_empty_asks_nothing() {
    for paired in [false, true] {
        for by_button in [false, true] {
            for restart in [false, true] {
                let case = format!("{paired} {by_button} {restart}");
                let mut rig = Rig::playlists().await;
                // The server keeps what it gets.
                rig.server
                    .0
                    .conditional_playlists
                    .store(true, Ordering::SeqCst);
                let empty = playlists_snapshot(1, json("[]"));
                rig.snapshot(&empty);
                // Both sides are empty.
                for _ in 0..2 {
                    rig.actor.command(Command::Connect).await.unwrap();
                    assert!(!rig.asked(), "{case}");
                    assert_eq!(rig.pushed_playlists(), [], "{case}");
                }
                // The first upload fails, and the user edits before the next one.
                let pairs: &[_] = if paired { &SENT_PAIRS } else { &[] };
                rig.sql_import(playlists_payload("Local", pairs)).await;
                rig.server.0.failed_push.store(true, Ordering::SeqCst);
                rig.actor.command(Command::Connect).await.unwrap();
                rig.server.0.failed_push.store(false, Ordering::SeqCst);
                rig.rename("Edited").await;
                if restart {
                    rig.restart();
                    rig.actor.set_confirmed(Some(rig.target.clone()));
                }
                if by_button {
                    rig.actor.command(Command::Connect).await.unwrap();
                } else {
                    rig.upload_playlists().await;
                }
                assert!(!rig.asked(), "{case}");
                let sent = [named("Local", paired), named("Edited", paired)];
                assert_eq!(rig.pushed_playlists(), sent, "{case}");
                rig.go_on().await;
                assert!(!rig.asked(), "{case}");
                assert_eq!(rig.pushed_playlists().len(), 2, "{case}");
            }
        }
    }
}

/// How a question about the playlists was left when the phone went on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Left {
    Open,
    Cancelled,
    KeepFailed,
    KeepOvertaken,
    /// Use server, for copies that could not be read again.
    ServerUnread,
    /// The question about all data on connecting.
    ConnectingOpen,
    ConnectingCancelled,
    ConnectingKeepFailed,
}
const LEFT: [Left; 8] = [
    Left::Open,
    Left::Cancelled,
    Left::KeepFailed,
    Left::KeepOvertaken,
    Left::ServerUnread,
    Left::ConnectingOpen,
    Left::ConnectingCancelled,
    Left::ConnectingKeepFailed,
];
impl Rig {
    /// This device has `Base` as agreed. The phone changed the playlists, this device has asked, and
    /// the question was left as `left` says.
    async fn unsettled(left: Left, paired: bool) -> Self {
        let mut rig = Self::playlists().await;
        let pairs: &[_] = if paired { &SENT_PAIRS } else { &[] };
        let agreed = playlists_snapshot(1, playlists_payload("Base", pairs));
        rig.snapshot(&agreed);
        rig.merge(&agreed).await;
        rig.server
            .0
            .conditional_playlists
            .store(true, Ordering::SeqCst);
        let connecting = matches!(
            left,
            Left::ConnectingOpen | Left::ConnectingCancelled | Left::ConnectingKeepFailed
        );
        if connecting {
            rig.snapshot(playlists_snapshot(2, playlists_payload("First", pairs)));
            rig.actor.command(Command::Connect).await.unwrap();
            assert!(rig.actor.state.borrow().conflict_pending);
        } else {
            rig.snapshot(playlists_snapshot(2, json("[]")));
            rig.receive_playlists(2).await;
            assert!(rig.asked());
        }
        let failed = &rig.server.0.failed_push;
        match left {
            Left::Open | Left::ConnectingOpen | Left::ServerUnread => {}
            Left::Cancelled | Left::ConnectingCancelled => rig.dismiss().await,
            Left::KeepFailed | Left::ConnectingKeepFailed => {
                failed.store(true, Ordering::SeqCst);
                rig.answer(true).await;
                rig.server.0.failed_push.store(false, Ordering::SeqCst);
            }
            Left::KeepOvertaken => {
                *rig.server.0.playlist_put_race.lock().unwrap() =
                    Some(playlists_snapshot(3, playlists_payload("Phone 1", pairs)));
                rig.answer(true).await;
            }
        }
        if left == Left::ServerUnread {
            rig.snapshot("not json");
            rig.answer(false).await;
        }
        rig.actor.socket_due = None;
        assert_eq!(rig.local().await, named("Base", paired), "{left:?}");
        rig
    }
}
#[tokio::test]
async fn a_question_stays_in_force_when_the_other_device_goes_on() {
    for left in LEFT {
        for paired in [false, true] {
            for restart in [false, true] {
                // Without a restart nothing goes on before the question about all data is answered.
                if !restart && matches!(left, Left::ConnectingOpen | Left::ConnectingCancelled) {
                    continue;
                }
                for first in [First::Notice, First::Start, First::Reconnect, First::Upload] {
                    if first == First::Start && !restart {
                        continue;
                    }
                    for answer in [Some(true), Some(false), None] {
                        let case = format!("{left:?} {paired} {restart} {first:?} {answer:?}");
                        let mut rig = Rig::unsettled(left, paired).await;
                        let pairs: &[_] = if paired { &SENT_PAIRS } else { &[] };
                        let base = named("Base", paired);
                        let sent = rig.pushed_playlists().len();
                        // Two changes in a row.
                        for version in [3, 4] {
                            let name = format!("Phone {}", version - 2);
                            let phone =
                                playlists_snapshot(version, playlists_payload(&name, pairs));
                            if restart {
                                rig.restart();
                            }
                            rig.first(first, &phone, None).await;
                            if first == First::Upload {
                                // Without anything to upload the server was not read.
                                assert_eq!(rig.local().await, base, "{case}");
                                rig.receive_playlists(version).await;
                            }
                            assert!(rig.asked(), "{case} {name}");
                            assert_eq!(rig.local().await, base, "{case} {name}");
                            assert_eq!(rig.pushed_playlists().len(), sent, "{case} {name}");
                            // The same copies again are the same question.
                            let question = rig.question();
                            rig.receive_playlists(version + 10).await;
                            rig.merge(&phone).await;
                            rig.upload_playlists().await;
                            assert_eq!(rig.question(), question, "{case} {name}");
                            assert_eq!(rig.local().await, base, "{case} {name}");
                        }
                        match answer {
                            Some(keep_local) => rig.answer(keep_local).await,
                            None => rig.dismiss().await,
                        }
                        rig.go_on().await;
                        assert!(!rig.asked(), "{case}");
                        let kept = match answer {
                            Some(false) => named("Phone 2", paired),
                            _ => base.clone(),
                        };
                        assert_eq!(rig.local().await, kept, "{case}");
                        let pushed = rig.pushed_playlists().split_off(sent);
                        let uploads = usize::from(answer == Some(true));
                        assert_eq!(pushed, [base.clone()][..uploads], "{case}");
                        // Once that is settled, an edit of the phone arrives; after Cancel it asks.
                        let version = 40;
                        let later = playlists_snapshot(version, playlists_payload("Later", pairs));
                        rig.first(First::Notice, &later, None).await;
                        assert_eq!(rig.asked(), answer.is_none(), "{case}");
                        let last = if answer.is_none() {
                            base
                        } else {
                            named("Later", paired)
                        };
                        assert_eq!(rig.local().await, last, "{case}");
                    }
                }
            }
        }
    }
}
/// The phone has put back what this device has.
#[tokio::test]
async fn a_settled_question_does_not_hold_up_later_changes() {
    for left in LEFT {
        for restart in [false, true] {
            let phone =
                |version, name: &str| playlists_snapshot(version, playlists_payload(name, &[]));
            // The server has the playlists of this device again.
            let mut rig = Rig::unsettled(left, false).await;
            if restart {
                rig.restart();
            }
            // Ends a question about all data, which a restart does not bring back.
            rig.actor.conflict = None;
            rig.actor.state.send_modify(|s| s.conflict_pending = false);
            rig.first(First::Reconnect, &phone(5, "Base"), None).await;
            assert!(!rig.asked(), "{left:?} {restart}");
            rig.first(First::Notice, &phone(6, "Phone"), None).await;
            assert!(!rig.asked(), "{left:?} {restart}");
            assert_eq!(rig.local().await, named("Phone", false), "{left:?}");
        }
    }
}

/// Cancelling the connection puts the question about these playlists off, too.
#[tokio::test]
async fn a_cancelled_connection_asks_about_the_same_playlists_only_on_connecting() {
    let mut rig = Rig::unsettled(Left::ConnectingCancelled, false).await;
    for _ in 0..2 {
        rig.restart();
        rig.start().await;
        rig.actor.socket_due = None;
        rig.receive_playlists(9).await;
        assert!(!rig.asked());
        assert!(rig.actor.state.borrow().playlist_sync_paused);
        assert_eq!(rig.local().await, named("Base", false));
        assert_eq!(rig.pushed_playlists(), []);
    }
    rig.actor.command(Command::Connect).await.unwrap();
    assert!(rig.actor.state.borrow().conflict_pending);
    rig.answer(false).await;
    assert_eq!(rig.local().await, named("First", false));
}
