//! Serialized sync operations. User revisions are observed independently of network requests.
use crate::{
    ProviderRevalidation, Result, SyncClient, SyncError, SyncSocket, SyncTarget, SyncUpdate,
    boolean, field, object,
    playlist_merge::{self, Remote, Step},
    queue_links, text,
};
use ap_library::{
    CatalogRepository, PlaylistRepository,
    transfer::{ImportSummary, MergePolicy, TransferService},
};
use ap_model::{
    PlaybackStateType, RepeatMode, SongKey, SourceType, Track,
    credentials::{keep_usable, match_copies},
    json::JsonElement,
    signatures,
};
use ap_playback::{Engine, state::ChangeOrigin};
use ap_store::{
    Db,
    secrets::{SecretAccount, Secrets},
    settings::{SettingsStore, SyncDomains},
    sync_state::{self, PlaylistAnswer, SyncDomain, SyncSignatures},
};
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};
const MIN_PUSH: Duration = Duration::from_secs(2);
const ECHO: Duration = Duration::from_millis(3500);
const CONFLICT: &str = "Server already has synced data - choose which side to keep.";
const PAUSED: &str = "Playlist sync paused: confirm in Settings";
const ANSWER_WAITS: &str =
    "Sync server unavailable. Your choice will be applied when it can be reached.";
const KEPT_LOCAL: &str = "Pushed local data to server.";
const PULLED: &str = "Sync pull complete.";

pub struct SyncDeps {
    pub engine: Engine,
    pub db: Db,
    pub settings: Arc<SettingsStore>,
    pub secrets: Arc<Secrets>,
    pub transfer: TransferService,
    pub playlists: PlaylistRepository,
    pub catalog: CatalogRepository,
    pub providers: Arc<dyn ProviderRevalidation>,
    pub network: watch::Receiver<bool>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncUiState {
    pub status: String,
    pub conflict_pending: bool,
    pub playlist_confirmation_required: bool,
    pub playlist_sync_paused: bool,
    /// Which question is open. Only the first answer to it counts: a question has another number once
    /// it is about something else, and when it is asked again.
    pub question: u64,
    pub confirmed: bool,
    pub in_progress: bool,
    pub realtime_connected: bool,
    /// Android `SyncImportStatus`: last sync import summary ("Sync import complete. …") or
    /// failure, shared with Settings' state-transfer status line rather than the sync status.
    pub import_status: Option<String>,
}
impl Default for SyncUiState {
    fn default() -> Self {
        Self {
            status: "Sync idle".to_owned(),
            conflict_pending: false,
            playlist_confirmation_required: false,
            playlist_sync_paused: false,
            question: 0,
            confirmed: false,
            in_progress: false,
            realtime_connected: false,
            import_status: None,
        }
    }
}
#[derive(Clone)]
pub struct SyncEngine {
    commands: mpsc::UnboundedSender<Command>,
    state: watch::Receiver<SyncUiState>,
    _tasks: Arc<ServiceTasks>,
}
struct ServiceTasks {
    actor: tokio::task::JoinHandle<()>,
    observer: tokio::task::JoinHandle<()>,
}
impl Drop for ServiceTasks {
    fn drop(&mut self) {
        self.actor.abort();
        self.observer.abort();
    }
}
enum Command {
    Start,
    Connect,
    Pull,
    /// The question that was answered, and whether to keep the local data.
    Resolve(u64, bool),
    Dismiss(u64),
    Local,
    Domains,
    Providers,
}
impl SyncEngine {
    pub fn spawn(deps: SyncDeps) -> Self {
        let (commands, rx) = mpsc::unbounded_channel();
        let (state_tx, state) = watch::channel(SyncUiState::default());
        let revisions = Arc::new(AtomicU64::new(0));
        let observed = Arc::new(AtomicBool::new(false));
        let observer = observe(
            &deps,
            commands.downgrade(),
            revisions.clone(),
            observed.clone(),
        );
        let actor = tokio::spawn(Actor::new(deps, state_tx, revisions, observed).run(rx));
        Self {
            commands,
            state,
            _tasks: Arc::new(ServiceTasks { actor, observer }),
        }
    }
    pub fn state(&self) -> watch::Receiver<SyncUiState> {
        self.state.clone()
    }
    pub fn start(&self) {
        let _ = self.commands.send(Command::Start);
    }
    pub fn connect(&self) {
        let _ = self.commands.send(Command::Connect);
    }
    pub fn pull(&self) {
        let _ = self.commands.send(Command::Pull);
    }
    /// Answers the question with the number [`SyncUiState::question`]. An answer to an earlier one,
    /// or to one that was answered or dismissed, changes nothing.
    pub fn resolve_conflict(&self, question: u64, use_local: bool) {
        let _ = self.commands.send(Command::Resolve(question, use_local));
    }
    pub fn dismiss_conflict(&self, question: u64) {
        let _ = self.commands.send(Command::Dismiss(question));
    }
}
fn observe(
    deps: &SyncDeps,
    commands: mpsc::WeakUnboundedSender<Command>,
    revisions: Arc<AtomicU64>,
    observed: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    let mut changes = deps.engine.changes();
    let engine = deps.engine.clone();
    let mut queue = engine.queue();
    let mut settings = deps.settings.subscribe();
    let mut secrets = deps.secrets.subscribe();
    let mut playlists = deps.playlists.subscribe();
    tokio::spawn(async move {
        engine.await_restored().await;
        observed.store(
            !engine.queue().borrow().entries.is_empty(),
            Ordering::SeqCst,
        );
        loop {
            let command = tokio::select! {
                result = queue.changed() => {
                    if result.is_err() { break; }
                    if !queue.borrow().entries.is_empty() { observed.store(true, Ordering::SeqCst); }
                    continue;
                },
                change = changes.recv() => match change {
                    Ok(change) if change.origin == ChangeOrigin::User => { revisions.fetch_add(1, Ordering::SeqCst); if !engine.queue().borrow().entries.is_empty() { observed.store(true, Ordering::SeqCst); } Command::Local },
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                result = settings.changed() => { if result.is_err() { break; } Command::Domains },
                result = secrets.changed() => { if result.is_err() { break; } Command::Providers },
                result = playlists.recv() => { if matches!(result, Err(tokio::sync::broadcast::error::RecvError::Closed)) { break; } Command::Domains },
            };
            let Some(tx) = commands.upgrade() else { break };
            if tx.send(command).is_err() {
                break;
            }
        }
    })
}
struct DomainPush {
    domain: SyncDomain,
    due: Option<Instant>,
    last: Option<Instant>,
    retry: Duration,
    reconcile: bool,
    pending_target: Option<String>,
}
impl DomainPush {
    fn new(domain: SyncDomain) -> Self {
        Self {
            domain,
            due: None,
            last: None,
            retry: MIN_PUSH,
            reconcile: false,
            pending_target: None,
        }
    }
    fn request(&mut self) {
        if self.due.is_none() {
            self.due = Some(Instant::now() + MIN_PUSH);
        }
    }
    fn retry_later(&mut self) {
        self.due = Some(Instant::now() + self.retry);
        self.retry = (self.retry * 2).min(Duration::from_secs(60));
    }
    fn failed(&mut self) {
        // Provider configuration has no merge; its retry simply re-pushes the latest export.
        self.reconcile = self.domain != SyncDomain::ProviderConfiguration;
        self.retry_later();
    }
}
/// A question about all data of an account, asked on connecting to one that has some, or about
/// settings that both sides changed.
#[derive(Clone)]
struct Conflict {
    target: SyncTarget,
    /// The playlists of both sides when they are part of the question.
    playlists: Option<SyncSignatures>,
}
/// The answer to a [`Conflict`]. Until the server could be read nothing else may write there.
struct Choice {
    target: SyncTarget,
    keep_local: bool,
    due: Instant,
    retry: Duration,
}
/// An update notice whose data could not be fetched yet.
struct Missed {
    version: Option<i64>,
    due: Instant,
    retry: Duration,
}
struct Actor {
    deps: SyncDeps,
    client: SyncClient,
    state: watch::Sender<SyncUiState>,
    revisions: Arc<AtomicU64>,
    observed: Arc<AtomicBool>,
    started: bool,
    confirmed: Option<SyncTarget>,
    pending: Option<SyncTarget>,
    conflict: Option<Conflict>,
    choice: Option<Choice>,
    /// The playlists that an open or dismissed question is about.
    question: Option<(SyncTarget, SyncSignatures)>,
    /// By position in [`SyncDomain::ALL`].
    missed: [Option<Missed>; 4],
    /// The version up to which every domain was applied.
    cursor: i64,
    /// Newer versions from which only the given domain was applied.
    ahead: [(SyncDomain, i64); 4],
    version_target: Option<String>,
    suppress_until: Instant,
    app_last: Option<Instant>,
    app_due: Option<Instant>,
    domains: [DomainPush; 3],
    startup_due: Option<Instant>,
    startup_backoff: Duration,
    socket: Option<SyncSocket>,
    socket_due: Option<Instant>,
    opened_at: Option<Instant>,
    socket_backoff: Duration,
}
impl Actor {
    fn new(
        deps: SyncDeps,
        state: watch::Sender<SyncUiState>,
        revisions: Arc<AtomicU64>,
        observed: Arc<AtomicBool>,
    ) -> Self {
        Self {
            deps,
            client: SyncClient::default(),
            state,
            revisions,
            observed,
            started: false,
            confirmed: None,
            pending: None,
            conflict: None,
            choice: None,
            question: None,
            missed: [const { None }; 4],
            cursor: 0,
            ahead: SyncDomain::ALL.map(|domain| (domain, 0)),
            version_target: None,
            suppress_until: Instant::now(),
            app_last: None,
            app_due: None,
            domains: [
                DomainPush::new(SyncDomain::Playlists),
                DomainPush::new(SyncDomain::Settings),
                DomainPush::new(SyncDomain::ProviderConfiguration),
            ],
            startup_due: None,
            startup_backoff: MIN_PUSH,
            socket: None,
            socket_due: None,
            opened_at: None,
            socket_backoff: Duration::from_secs(1),
        }
    }
    fn status(&self, status: &str) {
        self.state.send_modify(|s| status.clone_into(&mut s.status));
    }
    fn set_confirmed(&mut self, target: Option<SyncTarget>) {
        if self.confirmed != target {
            self.missed = [const { None }; 4];
        }
        self.confirmed = target;
        self.state
            .send_modify(|s| s.confirmed = self.confirmed.is_some());
    }
    fn selected(&self) -> SyncDomains {
        self.deps.settings.get().sync.domains
    }
    fn target(&self) -> SyncTarget {
        SyncTarget::new(
            &self.deps.settings.get().sync.server_target,
            &self
                .deps
                .secrets
                .get(SecretAccount::SyncToken)
                .unwrap_or_default(),
        )
    }
    fn can_push(&self) -> bool {
        self.confirmed.is_some() && self.choice.is_none() && !self.state.borrow().conflict_pending
    }
    fn can_app(&self) -> bool {
        self.can_push()
            && self.observed.load(Ordering::SeqCst)
            && Instant::now() >= self.suppress_until
    }
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        self.deps.engine.await_restored().await;
        self.deps.secrets.await_loaded().await;
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        loop {
            let operation = tokio::select! {
                command = commands.recv() => { let Some(command) = command else { break }; Some(command) },
                _ = tick.tick() => None,
                result = self.deps.network.changed() => {
                    if result.is_err() { break; }
                    if *self.deps.network.borrow() {
                        if self.pending.is_some() { self.startup_due = Some(Instant::now()); }
                        if self.confirmed.is_some() { self.socket_due = Some(Instant::now()); }
                    } else {
                        self.close_socket();
                    }
                    None
                },
                result = socket_update(&mut self.socket) => {
                    // Android: a failed event application ends the socket and reconnects without a status.
                    match result { Ok(Some(event)) => { if self.receive(event).await.is_err() { self.socket_failed(); } }, Ok(None) | Err(_) => self.socket_failed() }
                    continue;
                }
            };
            if let Some(command) = operation {
                self.state.send_modify(|s| s.in_progress = true);
                let startup = matches!(command, Command::Start);
                if let Err(error) = self.command(command).await {
                    self.failure(&error, startup);
                }
                self.state.send_modify(|s| s.in_progress = false);
            }
            if let Err(error) = self.timers().await {
                self.failure(&error, self.pending.is_some());
            }
        }
    }
    fn failure(&self, _error: &SyncError, startup: bool) {
        self.status(if startup {
            "Sync server unavailable. Continued with local state."
        } else {
            "Sync server unavailable."
        });
    }
    async fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Start => {
                if self.started {
                    return Ok(());
                }
                self.started = true;
                let target = self.target();
                if target.server_target.is_empty() {
                    self.status("Sync server target is not set.");
                    return Ok(());
                }
                self.pending = Some(target.clone());
                self.startup_due = Some(Instant::now() + MIN_PUSH);
                self.pull_now(&target, true).await?;
            }
            Command::Connect => {
                self.started = true;
                self.choice = None;
                self.pending = None;
                self.startup_due = None;
                self.close_socket();
                let result = self.connect_now().await;
                // Like Android, a failed Connect resumes realtime for the previously confirmed account.
                if self.confirmed.is_some() {
                    self.socket_due = Some(Instant::now());
                }
                result?;
            }
            Command::Pull => {
                let target = self.target();
                if target.server_target.is_empty() {
                    self.status("Sync server target is not set.");
                } else {
                    self.pull_now(&target, false).await?;
                }
            }
            Command::Resolve(question, keep_local) => {
                if self.take_question(question) {
                    self.resolve(keep_local).await?;
                }
            }
            Command::Dismiss(question) => {
                if self.take_question(question) {
                    self.dismiss().await?;
                }
            }
            Command::Local => {
                if self.can_app() && self.selected().app_state {
                    self.app_due = Some(
                        self.app_last
                            .map_or(Instant::now(), |last| (last + MIN_PUSH).max(Instant::now())),
                    );
                }
            }
            Command::Domains => {
                if self.can_push() {
                    self.domains[0].request();
                    self.domains[1].request();
                }
            }
            Command::Providers => {
                if self.can_push() {
                    self.domains[2].request();
                }
            }
        }
        Ok(())
    }
    async fn connect_now(&mut self) -> Result<()> {
        let target = self.target();
        if target.server_target.is_empty() {
            self.status("Sync server target is not set.");
            return Ok(());
        }
        self.deps
            .settings
            .update(|s| s.sync.server_target.clone_from(&target.server_target))
            .await?;
        self.deps
            .secrets
            .set(SecretAccount::SyncToken, Some(target.auth_token.clone()))
            .await
            .map_err(|e| SyncError::Credentials(e.to_string()))?;
        self.reset_cursor(&target);
        let snapshot = self
            .client
            .snapshot(&target, None)
            .await?
            .ok_or(SyncError::Unavailable)?
            .data;
        self.set_confirmed(Some(target.clone()));
        let selected = self.selected();
        let playlists = if selected.playlists {
            self.compare_playlists(&target, &snapshot).await?
        } else {
            None
        };
        let has_playlists = field(&snapshot, "playlists")
            .as_array()
            .is_some_and(|a| !a.is_empty());
        if (has_playlists && playlists.is_some()) || self.other_data_differs(&snapshot).await? {
            if let Some(about) = playlists.clone() {
                let key = target.key();
                self.deps
                    .db
                    .call(move |c| sync_state::set_playlist_question(c, &key, &about))
                    .await?;
            }
            self.ask_about_all(Conflict { target, playlists });
        } else {
            self.conflict = None;
            self.state.send_modify(|s| {
                if std::mem::take(&mut s.conflict_pending) {
                    s.question += 1;
                }
            });
            let success = self.push_local(&target, &snapshot, true).await;
            if !self.state.borrow().playlist_sync_paused {
                self.status(if success {
                    "Connected. Pushed local data to server."
                } else {
                    "Connected, but some local data failed to push."
                });
            }
        }
        Ok(())
    }
    /// Takes the open question off the screen for an answer to the one with the number `question`,
    /// which counts only once. False when that one is not open.
    fn take_question(&self, question: u64) -> bool {
        self.state.send_if_modified(|s| {
            let open =
                s.question == question && (s.conflict_pending || s.playlist_confirmation_required);
            if open {
                s.question += 1;
                s.conflict_pending = false;
                s.playlist_confirmation_required = false;
            }
            open
        })
    }
    fn ask_about_all(&mut self, conflict: Conflict) {
        self.conflict = Some(conflict);
        self.state.send_modify(|s| {
            s.question += 1;
            s.conflict_pending = true;
        });
        self.status(CONFLICT);
    }
    /// What a question about the playlists of an account is about; `None` when both sides hold the
    /// same ones, which is recorded. Nothing else changes before the user has chosen.
    async fn compare_playlists(
        &mut self,
        target: &SyncTarget,
        snapshot: &JsonElement,
    ) -> Result<Option<SyncSignatures>> {
        let (key, remote) = (target.key(), Remote::of(snapshot));
        let signature = remote.signature.clone();
        let agreed = self
            .deps
            .db
            .call(move |c| Ok(playlist_merge::agree_if_same(c, &key, &remote)));
        if let Some(warnings) = agreed.await? {
            if !warnings.is_empty() {
                let summary = ImportSummary {
                    warnings,
                    ..ImportSummary::default()
                };
                self.finish_import(summary).await?;
            }
            return Ok(None);
        }
        let (_, local) = self
            .deps
            .db
            .call(|c| playlist_merge::local_playlists(c))
            .await?;
        Ok(Some(SyncSignatures {
            remote: signature,
            local,
        }))
    }
    /// Whether the account holds selected data other than playlists that needs a choice.
    async fn other_data_differs(&self, snapshot: &JsonElement) -> Result<bool> {
        let selected = self.selected();
        if selected.app_state
            && (decode_track(field(field(snapshot, "app_state"), "current_track")).is_some()
                || !decode_queue(field(snapshot, "app_state")).tracks.is_empty())
        {
            return Ok(true);
        }
        for (domain, enabled) in [
            (SyncDomain::Settings, selected.settings),
            (
                SyncDomain::ProviderConfiguration,
                selected.provider_configuration,
            ),
        ] {
            let remote = match domain {
                SyncDomain::Settings => field(snapshot, "settings").clone(),
                _ => provider_configuration(snapshot),
            };
            if enabled
                && remote.as_object().is_some_and(|o| !o.is_empty())
                && signatures::settings(&remote)
                    != signatures::settings(&self.export(domain).await?)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
    async fn dismiss(&mut self) -> Result<()> {
        if let Some(conflict) = self.conflict.clone() {
            if let Some(playlists) = conflict.playlists {
                self.question = Some((conflict.target, playlists));
                self.store_answer(PlaylistAnswer::Dismissed).await?;
                self.question = None;
            }
            self.cancel_connection();
            return Ok(());
        }
        self.store_answer(PlaylistAnswer::Dismissed).await?;
        self.status(PAUSED);
        Ok(())
    }
    fn cancel_connection(&mut self) {
        self.pending = None;
        self.startup_due = None;
        self.set_confirmed(None);
        self.conflict = None;
        self.choice = None;
        self.close_socket();
        self.socket_due = None;
        self.app_due = None;
        self.state.send_modify(|s| s.conflict_pending = false);
        self.status("Sync connect cancelled.");
    }
    /// Stores the answer to the present question. It belongs to exactly these playlists. Without it
    /// the question is asked again.
    async fn store_answer(&self, answer: PlaylistAnswer) -> Result<()> {
        if let Some((target, about)) = self.question.clone() {
            let key = target.key();
            let stored = self
                .deps
                .db
                .call(move |c| sync_state::set_playlist_answer(c, &key, &about, answer))
                .await;
            if stored.is_err() {
                self.state.send_modify(|s| {
                    s.question += 1;
                    s.conflict_pending = self.conflict.is_some();
                    s.playlist_confirmation_required = self.conflict.is_none();
                });
            }
            stored?;
        }
        Ok(())
    }
    fn close_question(&mut self) {
        self.question = None;
        self.state.send_modify(|s| {
            s.playlist_confirmation_required = false;
            s.playlist_sync_paused = false;
        });
    }
    async fn resolve(&mut self, keep_local: bool) -> Result<()> {
        let conflict = self.conflict.clone();
        let target = match (&conflict, &self.question) {
            (Some(conflict), _) => conflict.target.clone(),
            (None, Some((target, _))) => target.clone(),
            (None, None) => return Ok(()),
        };
        if target != self.target() {
            if conflict.is_some() {
                self.cancel_connection();
            } else {
                self.close_question();
            }
            return Ok(());
        }
        let answer = if keep_local {
            PlaylistAnswer::KeepLocal
        } else {
            PlaylistAnswer::UseServer
        };
        let Some(conflict) = conflict else {
            self.store_answer(answer).await?;
            self.close_question();
            self.check_playlist_upload(&target).await?;
            return Ok(());
        };
        if let Some(playlists) = conflict.playlists {
            self.question = Some((target.clone(), playlists));
            self.store_answer(answer).await?;
        }
        self.close_question();
        self.conflict = None;
        self.choice = Some(Choice {
            target,
            keep_local,
            due: Instant::now(),
            retry: MIN_PUSH,
        });
        self.apply_choice().await
    }
    /// Carries out the answer about all data. Without the server nothing is sent or applied, and
    /// the answer is tried again.
    async fn apply_choice(&mut self) -> Result<()> {
        let Some(mut choice) = self.choice.take() else {
            return Ok(());
        };
        let target = choice.target.clone();
        let Ok(Some(response)) = self.client.snapshot(&target, None).await else {
            choice.due = Instant::now() + choice.retry;
            choice.retry = (choice.retry * 2).min(Duration::from_secs(60));
            self.choice = Some(choice);
            self.status(ANSWER_WAITS);
            return Ok(());
        };
        if choice.keep_local {
            let success = self.push_local(&target, &response.data, false).await;
            if !self.state.borrow().playlist_sync_paused {
                self.status(if success {
                    KEPT_LOCAL
                } else {
                    "Some local data failed to push to server."
                });
            }
            return Ok(());
        }
        let applied = self
            .apply_snapshot(&response.data, &target, Apply::default())
            .await?;
        self.pulled(applied);
        Ok(())
    }
    fn reset_cursor(&mut self, target: &SyncTarget) {
        let key = target.key();
        if self.version_target.as_ref() != Some(&key) {
            self.version_target = Some(key);
            self.forget_versions();
        }
    }
    fn forget_versions(&mut self) {
        self.cursor = 0;
        self.ahead = SyncDomain::ALL.map(|domain| (domain, 0));
    }
    /// The last version whose content of `domain` was applied.
    fn seen(&self, domain: SyncDomain) -> i64 {
        let ahead = self.ahead.iter().find(|(d, _)| *d == domain);
        ahead.map_or(self.cursor, |(_, version)| self.cursor.max(*version))
    }
    async fn pull_now(&mut self, target: &SyncTarget, startup: bool) -> Result<()> {
        self.reset_cursor(target);
        let before = self.deps.engine.queue().borrow().clone();
        let revision = self.revisions.load(Ordering::SeqCst);
        let snapshot = self
            .client
            .snapshot(target, None)
            .await?
            .ok_or(SyncError::Unavailable)?
            .data;
        if startup {
            self.set_confirmed(Some(target.clone()));
            self.pending = None;
            self.startup_due = None;
            self.socket_due = Some(Instant::now());
        }
        let after = self.deps.engine.queue().borrow().clone();
        let unchanged = revision == self.revisions.load(Ordering::SeqCst)
            && before.content_version == after.content_version
            && before.current().map(|e| e.uid) == after.current().map(|e| e.uid)
            && before.shuffle == after.shuffle;
        let applied = self
            .apply_snapshot(
                &snapshot,
                target,
                Apply {
                    explicit: !startup,
                    startup,
                    merge: startup,
                    playback: !startup || unchanged,
                    ..Apply::default()
                },
            )
            .await?;
        self.pulled(applied);
        Ok(())
    }
    fn pulled(&self, applied: bool) {
        if applied {
            let d = self.selected();
            self.status(
                if d.app_state || d.playlists || d.settings || d.provider_configuration {
                    PULLED
                } else {
                    "Sync completed with no selected domains."
                },
            );
        }
    }
    async fn base(
        &self,
        domain: SyncDomain,
        target: &SyncTarget,
    ) -> Result<Option<SyncSignatures>> {
        let key = target.key();
        Ok(self
            .deps
            .db
            .call(move |c| sync_state::base(c, domain, &key))
            .await?)
    }
    async fn record(
        &mut self,
        domain: SyncDomain,
        target: &SyncTarget,
        remote: String,
        local: String,
    ) -> Result<()> {
        let key = target.key();
        self.deps
            .db
            .call(move |c| sync_state::set_base(c, domain, &key, &remote, &local))
            .await?;
        // Android DomainPush.record: an agreed base supersedes a pending pre-push reconcile.
        if let Some(push) = self.domains.iter_mut().find(|p| p.domain == domain) {
            push.reconcile = false;
        }
        Ok(())
    }
    fn import_status(&self, message: String) {
        self.state.send_modify(|s| s.import_status = Some(message));
    }
    /// Stored Jellyfin/Plex base URLs, read through the same connection store the importer writes.
    async fn provider_urls(&self) -> Result<[Option<String>; 2]> {
        let config = self.deps.transfer.export_provider_config_json().await?;
        Ok(["jellyfin", "plex"]
            .map(|source| text(field(field(&config, source), "base_url")).map(str::to_owned)))
    }
    /// Android `SyncImports.apply` after the import transaction committed: write imported URLs,
    /// re-validate only providers whose stored URL actually changed, refresh their playlists,
    /// then publish the import summary.
    async fn finish_import(&mut self, mut summary: ImportSummary) -> Result<()> {
        let before = self.provider_urls().await?;
        self.deps
            .transfer
            .apply_connection_updates(std::mem::take(&mut summary.connection_updates))
            .await?;
        self.deps.playlists.reload().await?;
        let after = self.provider_urls().await?;
        let mut changed = false;
        for (source, (before, after)) in [SourceType::Jellyfin, SourceType::Plex]
            .into_iter()
            .zip(before.into_iter().zip(after))
        {
            if after.is_none() || before == after {
                continue;
            }
            changed = true;
            if let Err(message) = self.deps.providers.revalidate(source).await {
                summary
                    .warnings
                    .push(format!("Provider refresh failed: {source}: {message}"));
            }
        }
        if changed {
            match self.deps.catalog.refresh_playlists().await {
                Ok(failures) => summary.warnings.extend(
                    failures
                        .into_iter()
                        .map(|f| format!("Provider refresh failed: {}: {}", f.source, f.message)),
                ),
                Err(error) => summary
                    .warnings
                    .push(format!("Provider refresh failed: {error}")),
            }
        }
        self.import_status(summary.format("Sync import"));
        Ok(())
    }
    async fn apply_snapshot(
        &mut self,
        snapshot: &JsonElement,
        target: &SyncTarget,
        apply: Apply,
    ) -> Result<bool> {
        self.reset_cursor(target);
        let version = field(snapshot, "version").as_long_lenient();
        if let Some(version) = version {
            let key = target.key();
            let recorded = self
                .deps
                .db
                .call(move |c| sync_state::version(c, &key))
                .await?;
            if recorded.is_some_and(|v| version < v) {
                let key = target.key();
                self.deps
                    .db
                    .call(move |c| sync_state::clear_target(c, &key))
                    .await?;
                self.forget_versions();
            }
        }
        let selected = apply.domains.unwrap_or_else(|| self.selected());
        let empty_object = object([]);
        if selected.settings {
            let remote = if field(snapshot, "settings").as_object().is_some() {
                field(snapshot, "settings")
            } else {
                &empty_object
            };
            let local_settings = self.deps.settings.get().player;
            let local = signatures::settings_json(
                local_settings.normalization_enabled,
                local_settings.normalization_strict,
            );
            let rs = signatures::settings(remote);
            let ls = signatures::settings(&local);
            let base = self.base(SyncDomain::Settings, target).await?;
            let lc = base.as_ref().is_some_and(|b| b.local != ls);
            let rc = base.as_ref().is_some_and(|b| b.remote != rs);
            if apply.merge && lc && rc && ls != rs {
                self.ask_about_all(Conflict {
                    target: target.clone(),
                    playlists: None,
                });
            } else if apply.merge && lc && !rc {
                self.push_domain(1, target, Some(local)).await?;
            } else {
                let enabled = boolean(field(remote, "audio_normalization_enabled"))
                    .or_else(|| boolean(field(remote, "audioNormalizationEnabled")))
                    .unwrap_or(local_settings.normalization_enabled);
                let strict = boolean(field(remote, "audio_normalization_strict_mode"))
                    .or_else(|| boolean(field(remote, "audioNormalizationStrictMode")))
                    .unwrap_or(local_settings.normalization_strict);
                self.deps
                    .settings
                    .update(|s| {
                        s.player.normalization_enabled = enabled;
                        s.player.normalization_strict = strict;
                    })
                    .await?;
                self.suppress_until = Instant::now() + ECHO;
                self.deps.engine.set_normalization(enabled, strict);
                self.record(
                    SyncDomain::Settings,
                    target,
                    rs,
                    signatures::settings(&signatures::settings_json(enabled, strict)),
                )
                .await?;
            }
        }
        if selected.app_state
            && apply.playback
            && field(snapshot, "app_state").as_object().is_some()
        {
            let remote = field(snapshot, "app_state");
            let base = self.base(SyncDomain::AppState, target).await?;
            let ls = self.local_signature();
            let rs = remote_signature(remote);
            let local_newer = base
                .as_ref()
                .is_some_and(|b| b.remote == rs && b.local != ls);
            if apply.merge
                && ((apply.startup && self.deps.engine.player().borrow().play_requested)
                    || local_newer)
            {
                if base.as_ref().is_none_or(|b| b.local != ls) {
                    self.push_app(target).await?;
                }
            } else if self.apply_app(remote, apply.startup).await? {
                self.record(SyncDomain::AppState, target, rs, self.local_signature())
                    .await?;
            }
        }
        let mut applied = true;
        if selected.playlists || selected.provider_configuration {
            let remote = Remote::of(snapshot);
            let providers = provider_configuration(snapshot);
            let servers = self.connected_servers().await?;
            let key = target.key();
            // Local export, decision, REPLACE_ALL and resulting base must see one writer transaction.
            let outcome = self
                .deps
                .db
                .call(move |conn| {
                    ap_store::in_tx(conn, |conn| {
                        let mut decision = if selected.playlists {
                            Some(playlist_merge::decide(
                                conn,
                                &key,
                                &remote,
                                apply.seed_playlists,
                            )?)
                        } else {
                            None
                        };
                        let step = decision.as_ref().map(|decision| decision.step);
                        let replace = step == Some(Step::Apply);
                        let mut summary = None;
                        if replace || selected.provider_configuration {
                            summary = Some(import(
                                conn,
                                replace.then(|| remote.playlists.clone()),
                                selected.provider_configuration.then_some(providers),
                                &servers,
                            )?);
                        }
                        if let Some(decision) = &mut decision {
                            if matches!(step, Some(Step::Apply | Step::Unchanged)) {
                                let (imported, local) = playlist_merge::local_playlists(conn)?;
                                let had_pairs = playlist_merge::has_pairs(&remote.playlists)
                                    || playlist_merge::has_pairs(&imported);
                                let base = SyncSignatures {
                                    remote: decision.compared.remote.clone(),
                                    local,
                                };
                                playlist_merge::agree(conn, &key, &base, had_pairs)?;
                            }
                            // A replacing import has read the same pairs and warned already.
                            let warnings = std::mem::take(&mut decision.warnings);
                            if !replace && !warnings.is_empty() {
                                summary
                                    .get_or_insert_with(ImportSummary::default)
                                    .warnings
                                    .extend(warnings);
                            }
                        }
                        Ok((decision, summary))
                    })
                })
                .await;
            // Android SyncImports: an import failure is published on the import status line, leaves
            // the pull unapplied, and still records the snapshot version below.
            let (decision, summary) = match outcome {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.import_status(format!("Sync import failed: {error}"));
                    applied = false;
                    let asking = {
                        let state = self.state.borrow();
                        state.playlist_sync_paused || state.conflict_pending
                    };
                    // Without the pair restore local edits cannot be uploaded: try both again.
                    if apply.playlist_preflight
                        || (selected.playlists
                            && !asking
                            && self.playlists_unsettled(target).await?)
                    {
                        self.domains[0].pending_target = Some(target.key());
                        self.domains[0].failed();
                    }
                    (None, None)
                }
            };
            if let Some(summary) = summary {
                match self.finish_import(summary).await {
                    Ok(()) if selected.provider_configuration => {
                        let imported = self.deps.transfer.export_provider_config_json().await?;
                        self.record(
                            SyncDomain::ProviderConfiguration,
                            target,
                            signatures::settings(&provider_configuration(snapshot)),
                            signatures::settings(&imported),
                        )
                        .await?;
                    }
                    Ok(()) => {}
                    Err(error) => {
                        self.import_status(format!("Sync import failed: {error}"));
                        applied = false;
                    }
                }
            }
            if let Some(decision) = decision {
                applied &= self.follow(decision, target, &apply, version).await?;
            }
        }
        for (missed, domain) in self.missed.iter_mut().zip(SyncDomain::ALL) {
            let read = apply.domains.is_none_or(|only| match domain {
                SyncDomain::AppState => only.app_state,
                SyncDomain::Playlists => only.playlists,
                SyncDomain::ProviderConfiguration => only.provider_configuration,
                SyncDomain::Settings => only.settings,
            });
            if read {
                *missed = None;
            }
        }
        // A preflight applies only playlists: changes of other domains must still be fetched.
        if let Some(version) = version.filter(|_| !apply.playlist_preflight) {
            if let Some(only) = apply.domains {
                // The snapshot can hold newer changes of the other domains, whose own notices are
                // still to come.
                for (domain, seen) in &mut self.ahead {
                    let applied = match domain {
                        SyncDomain::AppState => only.app_state,
                        SyncDomain::Playlists => only.playlists,
                        SyncDomain::ProviderConfiguration => only.provider_configuration,
                        SyncDomain::Settings => only.settings,
                    };
                    if applied {
                        *seen = version.max(*seen);
                    }
                }
            } else {
                self.cursor = self.cursor.max(version);
            }
            let key = target.key();
            self.deps
                .db
                .call(move |c| sync_state::record_version(c, &key, version))
                .await?;
        }
        Ok(applied)
    }
    /// Does what [`playlist_merge::decide`] says, as far as its transaction has not done it.
    async fn follow(
        &mut self,
        decision: playlist_merge::Decision,
        target: &SyncTarget,
        apply: &Apply,
        version: Option<i64>,
    ) -> Result<bool> {
        let ask = decision.step == Step::Ask || (decision.step == Step::Paused && apply.explicit);
        if ask || decision.step == Step::Paused {
            let about = Some((target.clone(), decision.compared));
            let new = self.question != about;
            self.question = about;
            self.state.send_modify(|s| {
                // A dismissed question that is asked again must not take an old answer.
                if new || (ask && !s.playlist_confirmation_required) {
                    s.question += 1;
                }
                s.playlist_confirmation_required = ask;
                s.playlist_sync_paused = true;
            });
            self.playlists_settled();
            if ask && !apply.realtime {
                self.status("Sync cancelled: playlist overwrite requires confirmation.");
            } else {
                self.status(PAUSED);
            }
            return Ok(apply.realtime);
        }
        self.close_question();
        if decision.step == Step::Upload {
            let sent = if version.is_some() {
                self.send_domain(0, target, Some(decision.local), version)
                    .await?
            } else {
                self.domains[0].pending_target = Some(target.key());
                self.domains[0].failed();
                false
            };
            if decision.answer.is_some() {
                self.status(if sent { KEPT_LOCAL } else { ANSWER_WAITS });
            }
            return Ok(sent || !apply.playlist_preflight);
        }
        self.playlists_settled();
        // An answer whose upload had arrived although its reply was lost ends here, too.
        if decision.answer.is_some() || self.state.borrow().status == ANSWER_WAITS {
            self.status(if decision.step == Step::Apply {
                PULLED
            } else {
                KEPT_LOCAL
            });
        }
        Ok(true)
    }
    /// Nothing is left to upload.
    fn playlists_settled(&mut self) {
        let push = &mut self.domains[0];
        push.retry = MIN_PUSH;
        push.reconcile = false;
        push.pending_target = None;
        push.due = None;
    }
    /// Whether the pair restore or an answer still waits.
    async fn playlists_unsettled(&self, target: &SyncTarget) -> Result<bool> {
        let key = target.key();
        Ok(self
            .deps
            .db
            .call(move |c| {
                Ok(!sync_state::pairs_restored(c, &key)?
                    || sync_state::playlist_answer(c, &key)?
                        .is_some_and(|(_, answer)| answer != PlaylistAnswer::Dismissed))
            })
            .await?)
    }
    fn local_signature(&self) -> String {
        let q = self.deps.engine.queue().borrow().clone();
        let links: Vec<usize> = q.links().into_iter().collect();
        signatures::app_state(
            q.current().map(|e| &e.track),
            &q.entries
                .iter()
                .map(|e| e.track.clone())
                .collect::<Vec<_>>(),
            Some(q.shuffle),
            repeat_name(q.repeat),
            &links,
            local_current_index(&q),
        )
    }
    /// The addresses of the connected servers.
    async fn connected_servers(&self) -> Result<Vec<(SourceType, String)>> {
        let connected = self.deps.engine.queue().borrow().connected.clone();
        let mut servers = self.deps.transfer.servers().await?;
        servers.retain(|(source, _)| connected.contains(source));
        Ok(servers)
    }
    async fn apply_app(&mut self, data: &JsonElement, preserve_empty: bool) -> Result<bool> {
        let current = decode_track(field(data, "current_track"));
        let received = decode_queue(data);
        let mut links = received.links(data);
        let copy = received.current_index(data);
        let mut tracks = received.tracks;
        if preserve_empty && current.is_none() && tracks.is_empty() {
            return Ok(false);
        }
        let servers = self.connected_servers().await?;
        if let Some(current) = &current
            && !tracks.iter().any(|t| t.same_track(current))
        {
            tracks.insert(0, current.clone());
            links = links.map(|links| links.into_iter().map(|i| i + 1).collect());
        }
        self.suppress_until = Instant::now() + ECHO;
        let engine = &self.deps.engine;
        if let Some(volume) = field(data, "volume")
            .as_long_lenient()
            .and_then(|v| i32::try_from(v).ok())
        {
            engine.set_volume(volume, ChangeOrigin::Sync);
        }
        // Android re-shuffles only when the remote flag differs from the local one.
        if let Some(shuffle) =
            boolean(field(data, "shuffle")).filter(|s| *s != engine.queue().borrow().shuffle)
        {
            engine.set_shuffle(shuffle, ChangeOrigin::Sync);
        }
        engine.set_repeat(remote_repeat(data), ChangeOrigin::Sync);
        let local = engine.queue().borrow().clone();
        if let Some(current) = &current {
            let local_links = local.links();
            keep_local_addresses(&mut tracks, &local, &servers);
            let same_tracks = tracks.iter().eq(local.entries.iter().map(|e| &e.track));
            let same_songs = tracks.len() == local.entries.len()
                && tracks
                    .iter()
                    .zip(&*local.entries)
                    .all(|(t, e)| t.same_track(&e.track));
            // A sender that does not know song pairs must not remove them from the same songs.
            let links = links.unwrap_or_else(|| {
                if same_songs {
                    local_links.clone()
                } else {
                    BTreeSet::new()
                }
            });
            if !same_tracks
                || links != local_links
                || copy.is_some_and(|copy| local_current_index(&local) != Some(copy))
                || !local.current().is_some_and(|e| e.track.same_track(current))
            {
                let start = copy
                    .or_else(|| tracks.iter().position(|t| t.same_track(current)))
                    .and_then(|i| isize::try_from(i).ok())
                    .unwrap_or(0);
                engine.set_queue_linked(tracks, links, start, ChangeOrigin::Sync, false);
            }
        } else if tracks.is_empty() && !local.entries.is_empty() {
            engine.set_queue(vec![], 0, ChangeOrigin::Sync, false);
        }
        if let Some(position) = field(data, "position").as_long_lenient()
            && engine.position_ms().abs_diff(position) > 2500
        {
            engine.seek(position, ChangeOrigin::Sync);
        }
        match text(field(data, "state")) {
            Some("playing") => engine.play(ChangeOrigin::Sync),
            Some("paused" | "stopped") => engine.pause(ChangeOrigin::Sync),
            _ => {}
        }
        // Flush is an actor barrier, ensuring bases describe the applied state rather than queued commands.
        engine.flush().await;
        self.suppress_until = Instant::now() + ECHO;
        Ok(true)
    }
    /// `Ok(false)` is a failed upload (already throttled); `Err` only for local failures.
    async fn push_app(&mut self, target: &SyncTarget) -> Result<bool> {
        if !self.can_app() {
            return Ok(true);
        }
        if let Some(last) = self.app_last {
            tokio::time::sleep_until(last + MIN_PUSH).await;
        }
        if !self.can_app() {
            return Ok(true);
        }
        let q = self.deps.engine.queue().borrow().clone();
        let p = self.deps.engine.player().borrow().clone();
        let mut payload = object([
            (
                "state",
                JsonElement::String(
                    match p.status {
                        PlaybackStateType::Playing => "playing",
                        PlaybackStateType::Paused => "paused",
                        _ => "stopped",
                    }
                    .into(),
                ),
            ),
            ("shuffle", JsonElement::Bool(q.shuffle)),
            (
                "repeat_mode",
                JsonElement::String(repeat_name(q.repeat).into()),
            ),
            ("volume", JsonElement::Number(p.volume.to_string())),
            (
                "position",
                JsonElement::Number(self.deps.engine.position_ms().to_string()),
            ),
            ("duration", JsonElement::Number(p.duration_ms.to_string())),
        ]);
        if let JsonElement::Object(map) = &mut payload {
            if let Some(current) = q.current() {
                map.insert(
                    "current_track".into(),
                    JsonElement::parse(&serde_json::to_string(&*current.track.for_sharing())?)?,
                );
            }
            if !q.entries.is_empty() {
                map.insert(
                    "queue".into(),
                    JsonElement::parse(&serde_json::to_string(
                        &q.entries
                            .iter()
                            .map(|e| e.track.for_sharing())
                            .collect::<Vec<_>>(),
                    )?)?,
                );
                map.insert("queue_links".into(), queue_links::encode(&q));
                if let Some(index) = local_current_index(&q) {
                    map.insert(
                        "current_queue_index".into(),
                        JsonElement::Number(index.to_string()),
                    );
                }
            }
        }
        let signature = remote_signature(&payload);
        let result = self
            .client
            .push(
                target,
                "app-state",
                &self.deps.settings.get().sync.client_id,
                payload,
                None,
            )
            .await;
        // Even failed attempts are throttled: never burst on a failing server.
        self.app_last = Some(Instant::now());
        if result.is_err() {
            return Ok(false);
        }
        self.record(SyncDomain::AppState, target, signature.clone(), signature)
            .await?;
        Ok(true)
    }
    async fn export(&self, domain: SyncDomain) -> Result<JsonElement> {
        match domain {
            SyncDomain::Playlists => Ok(self.deps.transfer.export_playlists_json().await?),
            SyncDomain::Settings => {
                let s = self.deps.settings.get().player;
                Ok(signatures::settings_json(
                    s.normalization_enabled,
                    s.normalization_strict,
                ))
            }
            SyncDomain::ProviderConfiguration => {
                Ok(self.deps.transfer.export_provider_config_json().await?)
            }
            SyncDomain::AppState => unreachable!("app state has a separate push path"),
        }
    }
    /// Uploads changed local playlists after a merge with the server's current ones.
    async fn check_playlist_upload(&mut self, target: &SyncTarget) -> Result<bool> {
        self.domains[0].pending_target = Some(target.key());
        let Ok(Some(response)) = self.client.snapshot(target, None).await else {
            self.domains[0].failed();
            if self.answer_waits(target).await? {
                self.status(ANSWER_WAITS);
            }
            return Ok(false);
        };
        let realtime = !self.domains[0].reconcile;
        self.apply_playlist_preflight(&response.data, target, realtime, false)
            .await
    }

    async fn apply_playlist_preflight(
        &mut self,
        snapshot: &JsonElement,
        target: &SyncTarget,
        realtime: bool,
        seed_playlists: bool,
    ) -> Result<bool> {
        if field(snapshot, "version").as_long_lenient().is_none() {
            self.domains[0].pending_target = Some(target.key());
            self.domains[0].failed();
            return Ok(false);
        }
        self.apply_snapshot(
            snapshot,
            target,
            Apply {
                // Only the Connect button gets here with it.
                explicit: seed_playlists,
                realtime,
                playlist_preflight: true,
                seed_playlists,
                domains: Some(SyncDomains {
                    app_state: false,
                    playlists: true,
                    settings: false,
                    provider_configuration: false,
                }),
                ..Apply::default()
            },
        )
        .await
    }

    async fn answer_waits(&self, target: &SyncTarget) -> Result<bool> {
        let key = target.key();
        let answer = self
            .deps
            .db
            .call(move |c| sync_state::playlist_answer(c, &key));
        Ok(answer
            .await?
            .is_some_and(|(_, answer)| answer != PlaylistAnswer::Dismissed))
    }

    /// Uploads a domain other than playlists whatever the server holds. `Ok(false)` is a failed
    /// upload, scheduled for reconcile + retry; `Err` only for local failures.
    async fn push_domain(
        &mut self,
        index: usize,
        target: &SyncTarget,
        payload: Option<JsonElement>,
    ) -> Result<bool> {
        debug_assert_ne!(self.domains[index].domain, SyncDomain::Playlists);
        self.send_domain(index, target, payload, None).await
    }

    async fn send_domain(
        &mut self,
        index: usize,
        target: &SyncTarget,
        payload: Option<JsonElement>,
        expected_version: Option<i64>,
    ) -> Result<bool> {
        if let Some(last) = self.domains[index].last {
            tokio::time::sleep_until(last + MIN_PUSH).await;
        }
        let domain = self.domains[index].domain;
        self.domains[index].pending_target = Some(target.key());
        let payload = match payload {
            Some(payload) => payload,
            None => self.export(domain).await?,
        };
        let signature = domain_signature(domain, &payload);
        let had_pairs = playlist_merge::has_pairs(&payload);
        let namespace = match domain {
            SyncDomain::Playlists => "playlists",
            SyncDomain::Settings => "settings",
            SyncDomain::ProviderConfiguration => "provider-configuration",
            SyncDomain::AppState => unreachable!("app state has a separate push path"),
        };
        let result = self
            .client
            .push(
                target,
                namespace,
                &self.deps.settings.get().sync.client_id,
                payload,
                expected_version,
            )
            .await;
        self.domains[index].last = Some(Instant::now());
        let uploaded = result.is_ok();
        if let Err(error) = result {
            self.domains[index].failed();
            if error.is_version_conflict() {
                // The retry reads and merges again like a first upload.
                self.domains[index].reconcile = false;
            }
        } else {
            let base = SyncSignatures {
                remote: signature.clone(),
                local: signature,
            };
            if domain == SyncDomain::Playlists {
                let key = target.key();
                self.deps
                    .db
                    .call(move |c| playlist_merge::agree(c, &key, &base, had_pairs))
                    .await?;
            } else {
                self.record(domain, target, base.remote, base.local).await?;
            }
            let push = &mut self.domains[index];
            push.retry = MIN_PUSH;
            push.reconcile = false;
            push.pending_target = None;
            push.due = None;
        }
        Ok(uploaded)
    }
    /// Uploads all selected data. `snapshot` is what the server holds; `seed` when that is nothing.
    async fn push_local(
        &mut self,
        target: &SyncTarget,
        snapshot: &JsonElement,
        seed: bool,
    ) -> bool {
        let selected = self.selected();
        let mut success = true;
        // Sent before another namespace on this connection moves the version.
        if selected.playlists {
            success &= matches!(
                self.apply_playlist_preflight(snapshot, target, seed, seed)
                    .await,
                Ok(true)
            );
        }
        if selected.app_state {
            success &= matches!(self.push_app(target).await, Ok(true));
        }
        for (index, enabled) in [(1, selected.settings), (2, selected.provider_configuration)] {
            if enabled {
                success &= matches!(self.push_domain(index, target, None).await, Ok(true));
            }
        }
        success
    }
    async fn timers(&mut self) -> Result<()> {
        let now = Instant::now();
        let online = *self.deps.network.borrow();
        if online
            && self.startup_due.is_some_and(|due| due <= now)
            && let Some(target) = self.pending.clone()
        {
            self.startup_due = Some(now + jitter(self.startup_backoff));
            self.startup_backoff = (self.startup_backoff * 2).min(Duration::from_secs(60));
            self.pull_now(&target, true).await?;
        }
        let Some(target) = self.confirmed.clone() else {
            return Ok(());
        };
        if online && self.socket.is_none() && self.socket_due.is_some_and(|due| due <= now) {
            self.socket_due = None;
            match self.client.updates(&target).await {
                Ok(socket) => {
                    self.socket = Some(socket);
                    self.opened_at = Some(Instant::now());
                    let result = if self.state.borrow().conflict_pending || self.choice.is_some() {
                        Ok(true)
                    } else {
                        async {
                            let snapshot = self
                                .client
                                .snapshot(&target, None)
                                .await?
                                .ok_or(SyncError::Unavailable)?
                                .data;
                            self.apply_snapshot(
                                &snapshot,
                                &target,
                                Apply {
                                    merge: true,
                                    ..Apply::default()
                                },
                            )
                            .await
                        }
                        .await
                    };
                    // Android: a failed open snapshot only ends this socket; reconnect backs off silently.
                    if result.is_err() {
                        self.socket_failed();
                    } else {
                        self.state.send_modify(|s| s.realtime_connected = true);
                        for push in &mut self.domains {
                            push.request();
                        }
                    }
                }
                Err(_) => self.socket_failed(),
            }
        }
        if online && self.choice.as_ref().is_some_and(|choice| choice.due <= now) {
            self.apply_choice().await?;
        }
        if self.app_due.is_some_and(|due| due <= now) {
            self.app_due = None;
            if self.can_app() && self.selected().app_state {
                self.push_app(&target).await?;
            }
        }
        if !online || !self.can_push() {
            return Ok(());
        }
        for (index, domain) in SyncDomain::ALL.into_iter().enumerate() {
            if let Some(missed) = self.missed[index].as_ref().filter(|m| m.due <= now) {
                let version = missed.version;
                self.fetch_update(&target, domain, version).await?;
            }
        }
        for index in 0..self.domains.len() {
            if self.domains[index].due.is_none_or(|due| due > now) {
                continue;
            }
            self.domains[index].due = None;
            let domain = self.domains[index].domain;
            let selected = self.selected();
            let enabled = match domain {
                SyncDomain::Playlists => {
                    selected.playlists && !self.state.borrow().playlist_sync_paused
                }
                SyncDomain::Settings => selected.settings,
                SyncDomain::ProviderConfiguration => selected.provider_configuration,
                SyncDomain::AppState => false,
            };
            if !enabled {
                continue;
            }
            let base = self.base(domain, &target).await?;
            if domain == SyncDomain::Playlists
                && base.is_none()
                && self.domains[index].pending_target.as_deref() != Some(&target.key())
            {
                continue;
            }
            if domain == SyncDomain::Playlists {
                let dirty = if self.domains[index].pending_target.as_deref() == Some(&target.key())
                {
                    true
                } else {
                    let local = self.export(domain).await?;
                    base.as_ref()
                        .is_none_or(|base| base.local != domain_signature(domain, &local))
                };
                if dirty {
                    self.check_playlist_upload(&target).await?;
                }
                continue;
            }
            if self.domains[index].reconcile {
                let snapshot = if let Ok(Some(response)) = self.client.snapshot(&target, None).await
                {
                    response.data
                } else {
                    self.domains[index].retry_later();
                    continue;
                };
                self.domains[index].reconcile = false;
                let domains = SyncDomains {
                    app_state: false,
                    playlists: false,
                    settings: domain == SyncDomain::Settings,
                    provider_configuration: domain == SyncDomain::ProviderConfiguration,
                };
                self.apply_snapshot(
                    &snapshot,
                    &target,
                    Apply {
                        merge: true,
                        playback: false,
                        domains: Some(domains),
                        ..Apply::default()
                    },
                )
                .await?;
                // Android: the merge itself pushes when only the local side changed since the base.
            } else {
                let data = self.export(domain).await?;
                if base
                    .as_ref()
                    .is_none_or(|b| b.local != domain_signature(domain, &data))
                {
                    self.push_domain(index, &target, Some(data)).await?;
                }
            }
        }
        Ok(())
    }
    fn close_socket(&mut self) {
        self.socket = None;
        self.state.send_modify(|s| s.realtime_connected = false);
    }
    fn socket_failed(&mut self) {
        self.close_socket();
        if self
            .opened_at
            .take()
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(30))
        {
            self.socket_backoff = Duration::from_secs(1);
        }
        self.socket_due = Some(Instant::now() + jitter(self.socket_backoff));
        self.socket_backoff = (self.socket_backoff * 2).min(Duration::from_secs(60));
    }
    async fn receive(&mut self, event: SyncUpdate) -> Result<()> {
        if !self.can_push() {
            return Ok(());
        }
        let Some(target) = self.confirmed.clone() else {
            return Ok(());
        };
        let domain = SyncDomain::ALL
            .into_iter()
            .find(|domain| domain.as_str() == event.namespace);
        let seen = domain.map_or(self.cursor, |domain| self.seen(domain));
        let rollback = event.version.is_some_and(|v| v < seen);
        let own =
            event.source_client_id.as_deref() == Some(&self.deps.settings.get().sync.client_id);
        if !rollback && (own || event.version.is_some_and(|v| v <= seen)) {
            return Ok(());
        }
        // After a rollback everything is read, whatever changed.
        match domain.or(rollback.then_some(SyncDomain::AppState)) {
            Some(domain) => self.fetch_update(&target, domain, event.version).await,
            None => Ok(()),
        }
    }
    /// Fetches what an update notice announced. A failed fetch is repeated with a growing pause and
    /// leaves the version of the domain as it is.
    async fn fetch_update(
        &mut self,
        target: &SyncTarget,
        domain: SyncDomain,
        version: Option<i64>,
    ) -> Result<()> {
        let index = SyncDomain::ALL.into_iter().position(|d| d == domain);
        let index = index.unwrap_or_default();
        let seen = self.seen(domain);
        let rollback = version.is_some_and(|v| v < seen);
        let selected = self.selected();
        let domains = SyncDomains {
            app_state: domain == SyncDomain::AppState && selected.app_state,
            playlists: domain == SyncDomain::Playlists && selected.playlists,
            settings: domain == SyncDomain::Settings && selected.settings,
            provider_configuration: domain == SyncDomain::ProviderConfiguration
                && selected.provider_configuration,
        };
        let any = domains.app_state
            || domains.playlists
            || domains.settings
            || domains.provider_configuration;
        if !any && !rollback {
            self.missed[index] = None;
            return Ok(());
        }
        let since = (!rollback).then_some(seen);
        let mut fetched = Ok(None);
        if domains.app_state && !rollback {
            fetched = self.client.app_state(target).await;
        }
        if !matches!(fetched, Ok(Some(_))) {
            fetched = self.client.snapshot(target, since).await;
        }
        let Ok(snapshot) = fetched else {
            let retry = self.missed[index].as_ref().map_or(MIN_PUSH, |m| m.retry);
            self.missed[index] = Some(Missed {
                version,
                due: Instant::now() + retry,
                retry: (retry * 2).min(Duration::from_secs(60)),
            });
            return Ok(());
        };
        self.missed[index] = None;
        if let Some(snapshot) = snapshot {
            let apply = if rollback {
                Apply {
                    merge: true,
                    ..Apply::default()
                }
            } else {
                Apply {
                    merge: domains.app_state,
                    realtime: !domains.app_state,
                    domains: Some(domains),
                    ..Apply::default()
                }
            };
            self.apply_snapshot(&snapshot.data, target, apply).await?;
        }
        Ok(())
    }
}
#[derive(Clone, Copy)]
struct Apply {
    /// The user asked for it, so a dismissed question comes up again.
    explicit: bool,
    startup: bool,
    merge: bool,
    playback: bool,
    realtime: bool,
    /// The merge before an automatic playlist upload.
    playlist_preflight: bool,
    /// Connecting to an account without data.
    seed_playlists: bool,
    domains: Option<SyncDomains>,
}
impl Default for Apply {
    fn default() -> Self {
        Self {
            explicit: false,
            startup: false,
            merge: false,
            playback: true,
            realtime: false,
            playlist_preflight: false,
            seed_playlists: false,
            domains: None,
        }
    }
}
async fn socket_update(socket: &mut Option<SyncSocket>) -> Result<Option<SyncUpdate>> {
    match socket {
        Some(socket) => crate::client::next_update(socket).await,
        None => std::future::pending().await,
    }
}
fn jitter(base: Duration) -> Duration {
    let millis = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(rand::random_range((millis * 3 / 4).max(1)..=millis))
}
/// Pushed and compared without credentials in the server addresses.
fn provider_configuration(snapshot: &JsonElement) -> JsonElement {
    let mut providers = field(snapshot, "provider_configuration").clone();
    let JsonElement::Object(map) = &mut providers else {
        return object([]);
    };
    for provider in map.values_mut() {
        if let JsonElement::Object(provider) = provider
            && let Some(JsonElement::String(url)) = provider.get_mut("base_url")
        {
            *url = ap_model::strip_server_credentials(url).into_owned();
        }
    }
    providers
}
/// Replaces the playlists and merges the provider addresses, whichever is given.
fn import(
    conn: &ap_store::rusqlite::Connection,
    playlists: Option<JsonElement>,
    providers: Option<JsonElement>,
    servers: &[(SourceType, String)],
) -> ap_store::Result<ImportSummary> {
    let policy = if playlists.is_some() {
        MergePolicy::ReplaceAll
    } else {
        MergePolicy::MergeKeepLocal
    };
    let file = object([
        ("export_version", JsonElement::Number("1".into())),
        ("provider_configs", providers.unwrap_or_else(|| object([]))),
        (
            "custom_playlists",
            playlists.unwrap_or(JsonElement::Array(vec![])),
        ),
    ]);
    ap_library::transfer::import_json_conn(conn, &file, policy, false, servers)
        .map_err(|error| ap_store::StoreError::Invalid(error.to_string()))
}
/// Without credentials in its addresses, which are for this device to add.
fn decode_track(value: &JsonElement) -> Option<Track> {
    let mut track: Track = serde_json::from_str(&value.to_string()).ok()?;
    track.strip_credentials();
    Some(track)
}
/// The songs of a received queue that this version can read. Positions in the message count all of
/// them.
struct ReceivedQueue {
    tracks: Vec<Track>,
    /// The position in the message of each of `tracks`.
    sent: Vec<usize>,
}
fn decode_queue(data: &JsonElement) -> ReceivedQueue {
    let queue = field(data, "queue").as_array().unwrap_or_default();
    let (sent, tracks) = queue
        .iter()
        .enumerate()
        .filter_map(|(i, track)| Some((i, decode_track(track)?)))
        .unzip();
    ReceivedQueue { tracks, sent }
}
impl ReceivedQueue {
    fn position(&self, sent: usize) -> Option<usize> {
        self.sent.binary_search(&sent).ok()
    }
    /// The positions in `tracks` that are linked to the next one; `None` when the sender does not
    /// know song pairs.
    fn links(&self, data: &JsonElement) -> Option<BTreeSet<usize>> {
        queue_links::decode(data, |index| {
            let first = self.position(index)?;
            (self.position(index + 1)? == first + 1).then_some(())?;
            Some((first, &self.tracks[first], &self.tracks[first + 1]))
        })
    }
    /// The position of the current song in `tracks`, when the sender names one and it matters.
    fn current_index(&self, data: &JsonElement) -> Option<usize> {
        let current = decode_track(field(data, "current_track"))?;
        let index = self.position(field(data, "current_queue_index").as_index()?)?;
        copy_index(&current, self.tracks.iter(), index)
    }
}
/// Received addresses can lack what this device needs, and come from another network. For songs that
/// are here already the usable local ones stay, unless the others are of a connected server. Copies
/// of a song are told apart by the picture that this device sends for each, the others by their order.
fn keep_local_addresses(
    tracks: &mut [Track],
    local: &ap_model::QueueState,
    servers: &[(SourceType, String)],
) {
    fn copy(track: &Track) -> (SongKey, Option<&str>) {
        (SongKey::of(track), track.image_url.as_deref())
    }
    let known = local.entries.iter().map(|entry| copy(&entry.track));
    let copies = match_copies(tracks.iter().map(copy), known);
    for (track, copy) in tracks.iter_mut().zip(copies) {
        let Some(copy) = copy else {
            continue;
        };
        let known = &local.entries[copy].track;
        let server = servers.iter().find(|(source, _)| *source == track.source);
        let server = server.map(|(_, address)| address.as_str());
        keep_usable(&mut track.url, known.url.as_deref(), server);
        keep_usable(&mut track.image_url, known.image_url.as_deref(), server);
    }
}
/// `index` when `queue` holds `current` there and at least once more, so that the song alone does
/// not tell the position.
fn copy_index<'a>(
    current: &Track,
    queue: impl Iterator<Item = &'a Track>,
    index: usize,
) -> Option<usize> {
    let (mut copies, mut found) = (0, false);
    for (i, _) in queue.enumerate().filter(|(_, t)| t.same_track(current)) {
        copies += 1;
        found |= i == index;
    }
    (found && copies > 1).then_some(index)
}
/// The position of the current song to send with `queue`.
fn local_current_index(queue: &ap_model::QueueState) -> Option<usize> {
    let index = queue.order[queue.cursor_pos()?];
    let tracks = queue.entries.iter().map(|e| &e.track);
    copy_index(&queue.entries[index].track, tracks, index)
}
fn remote_repeat(data: &JsonElement) -> RepeatMode {
    match text(field(data, "repeat_mode")) {
        Some("one") => RepeatMode::One,
        Some("all") => RepeatMode::All,
        _ => RepeatMode::Off,
    }
}
fn repeat_name(repeat: RepeatMode) -> &'static str {
    match repeat {
        RepeatMode::Off => "off",
        RepeatMode::One => "one",
        RepeatMode::All => "all",
    }
}
fn remote_signature(data: &JsonElement) -> String {
    let queue = decode_queue(data);
    let links: Vec<usize> = queue.links(data).into_iter().flatten().collect();
    signatures::app_state(
        decode_track(field(data, "current_track")).as_ref(),
        &queue.tracks,
        boolean(field(data, "shuffle")),
        repeat_name(remote_repeat(data)),
        &links,
        queue.current_index(data),
    )
}
fn domain_signature(domain: SyncDomain, data: &JsonElement) -> String {
    if domain == SyncDomain::Playlists {
        signatures::playlists(Some(data))
    } else {
        signatures::settings(data)
    }
}
#[cfg(test)]
mod tests;
