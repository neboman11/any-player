//! Shared Android PlaylistImporter semantics for state files, config files and sync.
//! Connections are supplied by the application's credential store. Spotify access tokens never
//! enter it through transfer. Playback settings are returned, not applied to a live player.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fmt, iter,
    sync::Arc,
};

use ap_model::json::JsonElement;
use ap_model::{
    ColumnPreferences, CustomPlaylist, PlaybackStatus, PlaylistTrack, PlaylistType, RepeatMode,
    SongKey, SongLink, SourceType, UnionPlaylistSource,
    credentials::{
        is_sent_form, keep_usable, share_in_place, shareable_server, strip_in_place,
        strip_server_credentials,
    },
    ids::name_uuid_from_bytes,
    signatures, song_links,
    text::cmp_utf16,
    wire::{
        AnyPlayerStateData, AnyPlayerStateEnvelope, CONFIG_EXPORT_VERSION, ConfigCustomPlaylist,
        ConfigFile, ConfigPlaylistEntry, ConfigProviderConfigs, ConfigServer, ConfigSongPair,
        ConfigTrack, ConfigUnionSource, ExportedConnection, PlaylistSongLink, SourceAppInfo,
        config_track_row_id, config_union_source_row_id, decode_state_file,
        parse_config_playlist_type, parse_config_source_type,
    },
};
use ap_store::{
    Db, StoreError, catalog, in_tx, playlists as store,
    rusqlite::{Connection, OptionalExtension, params},
    song_links as link_store,
};
use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use indexmap::IndexMap;

use crate::{LibraryError, Result};

const UNKNOWN_PAIR_SOURCE: &str = "Unknown source in song pair; skipped";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    Portable,
    Private,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergePolicy {
    ReplaceAll,
    MergeKeepLocal,
    MergePreferImport,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedPlaybackSettings {
    pub volume: i32,
    pub shuffle: bool,
    pub repeat: RepeatMode,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportSummary {
    pub playlists_added: usize,
    pub playlists_updated: usize,
    pub tracks_added: usize,
    pub tracks_updated: usize,
    pub union_sources_added: usize,
    pub union_sources_updated: usize,
    pub connections_imported: usize,
    pub connections_skipped: usize,
    pub warnings: Vec<String>,
    pub playback_settings: Option<ImportedPlaybackSettings>,
    /// Non-secret URL changes. Transactional callers apply these only after commit.
    pub connection_updates: Vec<ConnectionUpdate>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionUpdate {
    pub source: SourceType,
    pub server_url: String,
}
impl ImportSummary {
    pub fn format(&self, prefix: &str) -> String {
        format!(
            "{prefix} complete. playlists +{}/~{}, tracks +{}/~{}, union +{}/~{}, connections +{}/skip {}, {}",
            self.playlists_added,
            self.playlists_updated,
            self.tracks_added,
            self.tracks_updated,
            self.union_sources_added,
            self.union_sources_updated,
            self.connections_imported,
            self.connections_skipped,
            if self.warnings.is_empty() {
                "no warnings".into()
            } else {
                self.warnings.join(" | ")
            }
        )
    }
}
impl fmt::Display for ImportSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format("Import"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredConnection {
    pub source: SourceType,
    pub server_url: Option<String>,
    pub username: Option<String>,
    pub token: Option<String>,
    pub refresh_token: Option<String>,
    pub token_expires_at: Option<i64>,
    pub spotify_premium: Option<bool>,
    pub playback_ready: Option<bool>,
}
impl StoredConnection {
    pub fn new(source: SourceType) -> Self {
        Self {
            source,
            server_url: None,
            username: None,
            token: None,
            refresh_token: None,
            token_expires_at: None,
            spotify_premium: None,
            playback_ready: None,
        }
    }
}
/// Application adapter persists non-secrets in settings and tokens in the OS keyring.
#[async_trait]
pub trait ConnectionStore: Send + Sync {
    async fn snapshot(&self) -> Result<IndexMap<SourceType, StoredConnection>>;
    async fn put(&self, connection: StoredConnection) -> Result<()>;
}

#[derive(Debug, Clone)]
pub struct PlaylistImportPlan {
    pub data: AnyPlayerStateData,
    pub summary: ImportSummary,
}

/// Splits a wire link into its playlist id and the link.
fn split_link(link: PlaylistSongLink) -> (String, SongLink) {
    let song = |source, id| SongKey { source, id };
    (
        link.playlist_id,
        SongLink {
            first: song(link.first_source, link.first_track_id),
            second: song(link.second_source, link.second_track_id),
        },
    )
}

fn join_link(playlist_id: String, link: SongLink) -> PlaylistSongLink {
    PlaylistSongLink {
        playlist_id,
        first_source: link.first.source,
        first_track_id: link.first.id,
        second_source: link.second.source,
        second_track_id: link.second.id,
    }
}

/// `None` when a source is unknown.
fn parse_pair(pair: ConfigSongPair) -> Option<SongLink> {
    Some(SongLink {
        first: SongKey {
            source: parse_config_source_type(&pair.first_source)?,
            id: pair.first_track_id,
        },
        second: SongKey {
            source: parse_config_source_type(&pair.second_source)?,
            id: pair.second_track_id,
        },
    })
}

/// Links by playlist, in first-playlist encounter order.
fn group_links(
    links: impl IntoIterator<Item = PlaylistSongLink>,
) -> IndexMap<String, Vec<SongLink>> {
    let mut groups = IndexMap::<_, Vec<_>>::new();
    for (id, link) in links.into_iter().map(split_link) {
        groups.entry(id).or_default().push(link);
    }
    groups
}

/// Validates the incoming links of each playlist and adds a warning for each rejected one.
fn check_incoming_links(
    links: Vec<PlaylistSongLink>,
    playlists: &[CustomPlaylist],
    warnings: &mut Vec<String>,
) -> Result<IndexMap<String, Vec<SongLink>>> {
    let mut groups = group_links(links);
    for (id, links) in &mut groups {
        let playlist = playlists.iter().find(|p| &p.id == id).ok_or_else(|| {
            LibraryError::Invalid(format!(
                "Malformed reference: song pair points to missing playlist {id}"
            ))
        })?;
        let checked = song_links::check(links);
        let warning = format!("Skipped invalid song pair in playlist '{}'", playlist.name);
        warnings.extend(iter::repeat_n(warning, checked.rejected.len()));
        *links = checked.kept;
    }
    Ok(groups)
}

/// Pure Android `planPlaylistImport`, including deterministic collision remapping and stable
/// normalization of gapped/colliding positions. Child references must belong to this payload.
pub fn plan_playlist_import(
    incoming: AnyPlayerStateData,
    existing: &AnyPlayerStateData,
    policy: MergePolicy,
    suffix: &str,
    validate_custom_references: bool,
) -> Result<PlaylistImportPlan> {
    let local: HashMap<_, _> = existing
        .custom_playlists
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();
    let mut remap = HashMap::new();
    let mut summary = ImportSummary::default();
    let mut data = incoming;
    let links = check_incoming_links(
        std::mem::take(&mut data.playlist_links),
        &data.custom_playlists,
        &mut summary.warnings,
    )?;
    let local_links = if policy == MergePolicy::MergeKeepLocal {
        group_links(existing.playlist_links.iter().cloned())
    } else {
        IndexMap::new()
    };
    let same_links = |id: &str| {
        let local = local_links.get(id).map(|links| song_links::check(links));
        let local = local.as_ref().map_or(&[][..], |checked| &checked.kept);
        local == links.get(id).map_or(&[][..], Vec::as_slice)
    };
    let remapped = |id: &str| format!("{id}_{suffix}_{}", name_uuid_from_bytes(id.as_bytes()));
    // A file from a device that kept both versions already holds a playlist with the id of the copy.
    let mut taken: HashSet<String> = data.custom_playlists.iter().map(|p| p.id.clone()).collect();
    for p in &mut data.custom_playlists {
        match local.get(p.id.as_str()) {
            None => summary.playlists_added += 1,
            Some(_) if policy != MergePolicy::MergeKeepLocal => summary.playlists_updated += 1,
            Some(old)
                if old.name != p.name || old.updated_at != p.updated_at || !same_links(&p.id) =>
            {
                let mut id = remapped(&p.id);
                while !taken.insert(id.clone()) {
                    id = remapped(&id);
                }
                remap.insert(p.id.clone(), id.clone());
                p.id = id;
                summary.playlists_added += 1;
            }
            Some(_) => {}
        }
    }
    let old_tracks: HashMap<_, _> = existing
        .playlist_tracks
        .iter()
        .map(|t| (t.id.as_str(), t))
        .collect();
    let old_sources: HashMap<_, _> = existing
        .union_playlist_sources
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();
    for t in &mut data.playlist_tracks {
        let parent = remap.get(&t.playlist_id).unwrap_or(&t.playlist_id);
        if parent != &t.playlist_id
            || old_tracks
                .get(t.id.as_str())
                .is_some_and(|old| &old.playlist_id != parent)
        {
            t.id = remapped(&format!("{}:{parent}", t.id));
        }
        t.playlist_id = parent.clone();
        if old_tracks.contains_key(t.id.as_str()) {
            summary.tracks_updated += 1;
        } else {
            summary.tracks_added += 1;
        }
    }
    for s in &mut data.union_playlist_sources {
        let parent = remap
            .get(&s.union_playlist_id)
            .unwrap_or(&s.union_playlist_id);
        if parent != &s.union_playlist_id
            || old_sources
                .get(s.id.as_str())
                .is_some_and(|old| &old.union_playlist_id != parent)
        {
            s.id = remapped(&format!("{}:{parent}", s.id));
        }
        s.union_playlist_id = parent.clone();
        if s.source_type == SourceType::Custom
            && let Some(id) = remap.get(&s.source_playlist_id)
        {
            s.source_playlist_id = id.clone();
        }
        if old_sources.contains_key(s.id.as_str()) {
            summary.union_sources_updated += 1;
        } else {
            summary.union_sources_added += 1;
        }
    }
    data.playlist_links = links
        .into_iter()
        .flat_map(|(id, links)| {
            let id = remap.get(&id).cloned().unwrap_or(id);
            links
                .into_iter()
                .map(move |link| join_link(id.clone(), link))
        })
        .collect();
    let ids: HashSet<_> = data
        .custom_playlists
        .iter()
        .map(|p| p.id.as_str())
        .collect();
    for t in &data.playlist_tracks {
        if !ids.contains(t.playlist_id.as_str()) {
            return Err(LibraryError::Invalid(format!(
                "Malformed reference: track {} points to missing playlist {}",
                t.id, t.playlist_id
            )));
        }
    }
    for s in &data.union_playlist_sources {
        if !ids.contains(s.union_playlist_id.as_str())
            || (validate_custom_references
                && s.source_type == SourceType::Custom
                && !ids.contains(s.source_playlist_id.as_str()))
        {
            return Err(LibraryError::Invalid(format!(
                "Malformed union source reference: {}",
                s.id
            )));
        }
    }
    // IndexMap reproduces Kotlin groupBy's first-parent encounter order.
    let mut tracks = IndexMap::<String, Vec<PlaylistTrack>>::new();
    for t in data.playlist_tracks {
        tracks.entry(t.playlist_id.clone()).or_default().push(t);
    }
    data.playlist_tracks = tracks
        .into_values()
        .flat_map(|mut rows| {
            rows.sort_by_key(|t| t.position);
            for (i, t) in rows.iter_mut().enumerate() {
                t.position = i32::try_from(i).unwrap_or(i32::MAX);
            }
            rows
        })
        .collect();
    let mut sources = IndexMap::<String, Vec<UnionPlaylistSource>>::new();
    for s in data.union_playlist_sources {
        sources
            .entry(s.union_playlist_id.clone())
            .or_default()
            .push(s);
    }
    data.union_playlist_sources = sources
        .into_values()
        .flat_map(|mut rows| {
            rows.sort_by_key(|s| s.position);
            for (i, s) in rows.iter_mut().enumerate() {
                s.position = i32::try_from(i).unwrap_or(i32::MAX);
            }
            rows
        })
        .collect();
    Ok(PlaylistImportPlan { data, summary })
}

#[derive(Clone)]
pub struct TransferService {
    db: Db,
    connections: Arc<dyn ConnectionStore>,
}
impl TransferService {
    pub fn new(db: Db, connections: Arc<dyn ConnectionStore>) -> Self {
        Self { db, connections }
    }
    pub async fn snapshot(&self) -> Result<AnyPlayerStateData> {
        Ok(self.db.call(|c| in_tx(c, |c| snapshot(c, true))).await?)
    }
    /// The addresses of the servers that this device has a connection for.
    pub async fn servers(&self) -> Result<Vec<(SourceType, String)>> {
        let stored = self.connections.snapshot().await?;
        let server = |(source, c): (_, StoredConnection)| Some((source, c.server_url?));
        Ok(stored.into_iter().filter_map(server).collect())
    }
    pub async fn import_data(
        &self,
        data: AnyPlayerStateData,
        policy: MergePolicy,
        dry_run: bool,
        suffix: &str,
        validate_custom_references: bool,
    ) -> Result<ImportSummary> {
        let suffix = suffix.to_owned();
        let servers = self.servers().await?;
        Ok(self
            .db
            .call(move |c| {
                import_data_conn(
                    c,
                    data,
                    policy,
                    dry_run,
                    &suffix,
                    validate_custom_references,
                    &servers,
                )
                .map_err(|e| StoreError::Invalid(e.to_string()))
            })
            .await?)
    }
    pub async fn export_state(
        &self,
        mode: ExportMode,
        passphrase: Option<&str>,
        playback: Option<PlaybackStatus>,
        app_version: &str,
    ) -> Result<String> {
        self.export_state_at(
            mode,
            passphrase,
            playback,
            app_version,
            Utc::now().to_rfc3339_opts(SecondsFormat::AutoSi, true),
        )
        .await
    }
    pub async fn export_state_at(
        &self,
        mode: ExportMode,
        passphrase: Option<&str>,
        playback: Option<PlaybackStatus>,
        app_version: &str,
        created_at: String,
    ) -> Result<String> {
        if mode == ExportMode::Private && passphrase.is_none() {
            return Err(LibraryError::Invalid(
                "Passphrase is required for private exports".into(),
            ));
        }
        let mut data = self.snapshot().await?;
        share_addresses(&mut data);
        for (source, c) in self.connections.snapshot().await? {
            let token = if mode == ExportMode::Private && source != SourceType::Spotify {
                c.token
            } else {
                None
            };
            let server_url = c.server_url.and_then(|url| match mode {
                ExportMode::Portable => shareable_server(&url).map(Cow::into_owned),
                ExportMode::Private => Some(url),
            });
            data.connections.insert(
                source,
                ExportedConnection {
                    source,
                    server_url,
                    username: c.username,
                    api_key: if source == SourceType::Jellyfin {
                        token.clone()
                    } else {
                        None
                    },
                    token,
                    spotify_connected: Some(source == SourceType::Spotify),
                    spotify_premium: c.spotify_premium,
                },
            );
        }
        data.playback_state = playback.map(|mut playback| {
            let tracks = playback.queue.iter_mut().chain(&mut playback.ordered_queue);
            for track in tracks.chain(&mut playback.current_track) {
                if let Cow::Owned(clean) = track.for_sharing() {
                    *track = clean;
                }
            }
            playback
        });
        sort_links(&mut data.playlist_links);
        let plain = AnyPlayerStateEnvelope::new(
            created_at,
            SourceAppInfo {
                platform: "desktop".into(),
                app_version: app_version.into(),
            },
            data,
        )
        .to_json();
        if mode == ExportMode::Private {
            let plain = tokio::task::spawn_blocking({
                let passphrase = passphrase.unwrap_or_default().to_owned();
                move || {
                    ap_model::transfer_crypto::encrypt(
                        &plain,
                        &passphrase,
                        150_000,
                        &mut rand::rng(),
                    )
                }
            })
            .await
            .map_err(|e| LibraryError::Invalid(e.to_string()))?
            .map_err(|e| LibraryError::Invalid(e.to_string()))?;
            Ok(serde_json::to_string(&plain)?)
        } else {
            Ok(plain)
        }
    }
    pub async fn import_state(
        &self,
        raw: &str,
        policy: MergePolicy,
        passphrase: Option<&str>,
        dry_run: bool,
    ) -> Result<ImportSummary> {
        let raw = raw.to_owned();
        let pass = passphrase.map(str::to_owned);
        let (envelope, skipped_pairs) =
            tokio::task::spawn_blocking(move || decode_state_file(&raw, pass.as_deref()))
                .await
                .map_err(|e| LibraryError::Invalid(e.to_string()))??;
        let mut summary = self
            .import_data(envelope.data.clone(), policy, dry_run, "import", true)
            .await?;
        summary.warnings.extend(iter::repeat_n(
            UNKNOWN_PAIR_SOURCE.to_owned(),
            skipped_pairs,
        ));
        let mut stored = self.connections.snapshot().await?;
        for c in envelope.data.connections.values() {
            let token = if passphrase.is_some() {
                c.token.as_ref().or(c.api_key.as_ref())
            } else {
                None
            };
            if c.source == SourceType::Spotify && token.is_some() {
                summary
                    .warnings
                    .push("Spotify raw access token ignored by policy".into());
            }
            let accepted =
                token.filter(|t| !t.trim().is_empty() && c.source != SourceType::Spotify);
            if c.server_url.as_ref().is_none_or(|s| s.trim().is_empty())
                && accepted.is_none()
                && c.spotify_connected != Some(true)
            {
                summary.connections_skipped += 1;
                continue;
            }
            if !dry_run {
                let mut local = stored
                    .shift_remove(&c.source)
                    .unwrap_or_else(|| StoredConnection::new(c.source));
                if let Some(url) = c.server_url.as_ref().filter(|s| !s.trim().is_empty()) {
                    // Only an encrypted file may bring credentials along.
                    if passphrase.is_some() {
                        set_server_url(&mut local, url);
                    } else {
                        set_server_url(&mut local, &strip_server_credentials(url));
                    }
                }
                if c.username.is_some() {
                    local.username.clone_from(&c.username);
                }
                if let Some(token) = accepted {
                    local.token = Some(token.clone());
                }
                if c.spotify_premium.is_some() {
                    local.spotify_premium = c.spotify_premium;
                }
                local
                    .playback_ready
                    .get_or_insert(c.source != SourceType::Spotify);
                self.connections.put(local.clone()).await?;
                stored.insert(c.source, local);
            }
            summary.connections_imported += 1;
        }
        if !dry_run && policy != MergePolicy::MergeKeepLocal {
            summary.playback_settings =
                envelope
                    .data
                    .playback_state
                    .map(|p| ImportedPlaybackSettings {
                        volume: p.volume,
                        shuffle: p.shuffle,
                        repeat: p.repeat_mode,
                    });
        }
        Ok(summary)
    }
    pub async fn export_playlists_json(&self) -> Result<JsonElement> {
        self.db
            .call(|c| export_playlists_json_conn(c).map_err(|e| StoreError::Invalid(e.to_string())))
            .await
            .map_err(Into::into)
    }
    pub async fn export_provider_config_json(&self) -> Result<JsonElement> {
        let stored = self.connections.snapshot().await?;
        self.db
            .read(move |c| {
                export_provider_config_json_conn(c, &stored)
                    .map_err(|e| StoreError::Invalid(e.to_string()))
            })
            .await
            .map_err(Into::into)
    }
    pub async fn export_config(&self) -> Result<String> {
        let mut data = self.snapshot().await?;
        share_addresses(&mut data);
        let config = ConfigFile {
            export_version: CONFIG_EXPORT_VERSION,
            provider_configs: serde_json::from_str(
                &self.export_provider_config_json().await?.to_string(),
            )?,
            custom_playlists: config_entries(data)?,
        };
        Ok(serde_json::to_string(&config)?)
    }
    pub async fn import_config(
        &self,
        raw: &str,
        policy: MergePolicy,
        dry_run: bool,
    ) -> Result<ImportSummary> {
        self.import_config_value(serde_json::from_str(raw)?, policy, dry_run)
            .await
    }
    pub async fn import_json(
        &self,
        value: &JsonElement,
        policy: MergePolicy,
        dry_run: bool,
    ) -> Result<ImportSummary> {
        self.import_config(&value.to_string(), policy, dry_run)
            .await
    }
    async fn import_config_value(
        &self,
        config: ConfigFile,
        policy: MergePolicy,
        dry_run: bool,
    ) -> Result<ImportSummary> {
        let servers = self.servers().await?;
        let mut summary = self
            .db
            .call(move |c| {
                in_tx(c, |c| {
                    import_config_conn(c, config, policy, dry_run, &servers)
                        .map_err(|e| StoreError::Invalid(e.to_string()))
                })
            })
            .await?;
        if !summary.connection_updates.is_empty() {
            let result = self
                .apply_connection_updates(std::mem::take(&mut summary.connection_updates))
                .await;
            if let Err(e) = result {
                summary.warnings.push(format!(
                    "Provider connection import error (playlists were still imported): {e}"
                ));
            }
        }
        Ok(summary)
    }

    /// Applies deferred URL writes after a sync transaction has committed, preserving credentials.
    pub async fn apply_connection_updates(&self, updates: Vec<ConnectionUpdate>) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut stored = self.connections.snapshot().await?;
        for update in updates {
            let mut local = stored
                .shift_remove(&update.source)
                .unwrap_or_else(|| StoredConnection::new(update.source));
            set_server_url(&mut local, &update.server_url);
            self.connections.put(local.clone()).await?;
            stored.insert(update.source, local);
        }
        Ok(())
    }
}

/// Takes over an address that was sent without credentials, unless the present one differs from it
/// only in these.
fn set_server_url(connection: &mut StoredConnection, url: &str) {
    let known = connection.server_url.as_deref();
    if known.is_none_or(|known| strip_server_credentials(known) != url) {
        connection.server_url = Some(url.to_owned());
    }
}

/// Link order over the whole list; the playlist id only breaks ties.
fn sort_links(links: &mut Vec<PlaylistSongLink>) {
    let mut split: Vec<_> = std::mem::take(links).into_iter().map(split_link).collect();
    split.sort_unstable_by(|(a_id, a), (b_id, b)| {
        song_links::cmp_links(a, b).then_with(|| cmp_utf16(a_id, b_id))
    });
    links.extend(split.into_iter().map(|(id, link)| join_link(id, link)));
}

fn iso(seconds: i64) -> Result<String> {
    DateTime::<Utc>::from_timestamp(seconds, 0)
        .map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
        .ok_or_else(|| LibraryError::Invalid(format!("Timestamp out of range: {seconds}")))
}
fn epoch(raw: &str) -> Result<i64> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.timestamp())
        .map_err(|e| LibraryError::Invalid(format!("Invalid timestamp '{raw}': {e}")))
}
fn sql_epoch(raw: &str) -> ap_store::Result<i64> {
    epoch(raw).map_err(|e| StoreError::Invalid(e.to_string()))
}
fn sql_iso(seconds: i64) -> ap_store::Result<String> {
    iso(seconds).map_err(|e| StoreError::Invalid(e.to_string()))
}

fn snapshot(c: &Connection, persist_ids: bool) -> ap_store::Result<AnyPlayerStateData> {
    let mut data = stored_snapshot(c, persist_ids)?;
    strip_addresses(&mut data);
    Ok(data)
}

/// With addresses as stored, which can hold credentials.
fn stored_snapshot(c: &Connection, persist_ids: bool) -> ap_store::Result<AnyPlayerStateData> {
    let mut data = AnyPlayerStateData::default();
    let mut track_ids = c
        .prepare("SELECT wire_id FROM playlist_tracks WHERE wire_id IS NOT NULL")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<ap_store::rusqlite::Result<HashSet<_>>>()?;
    let mut source_ids = c
        .prepare("SELECT wire_id FROM union_playlist_sources WHERE wire_id IS NOT NULL")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<ap_store::rusqlite::Result<HashSet<_>>>()?;
    for p in store::list_playlists(c)? {
        let times: (Option<String>, Option<String>) = c.query_row(
            "SELECT created_at_iso,updated_at_iso FROM custom_playlists WHERE id=?1",
            [&p.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let created_at = times
            .0
            .filter(|s| sql_epoch(s).ok() == Some(p.created_at))
            .map_or_else(|| sql_iso(p.created_at), Ok)?;
        let updated_at = times
            .1
            .filter(|s| sql_epoch(s).ok() == Some(p.updated_at))
            .map_or_else(|| sql_iso(p.updated_at), Ok)?;
        let mut occurrences = HashMap::<(SourceType, String), usize>::new();
        for t in store::list_tracks(c, &p.id)? {
            let wire: (Option<String>, Option<String>, Option<String>) = c.query_row(
                "SELECT wire_id,added_at_iso,url FROM playlist_tracks WHERE id=?1",
                [t.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let occurrence = occurrences
                .entry((t.track_source, t.track_id.clone()))
                .or_default();
            let id = resolve_wire_id(wire.0, occurrence, &mut track_ids, |n| {
                config_track_row_id(&p.id, t.track_source, &t.track_id, n)
            });
            if persist_ids {
                c.execute(
                    "UPDATE playlist_tracks SET wire_id=?2 WHERE id=?1 AND wire_id IS NULL",
                    params![t.id, id],
                )?;
            }
            let added_at = wire
                .1
                .filter(|s| sql_epoch(s).ok() == Some(t.added_at))
                .map_or_else(|| sql_iso(t.added_at), Ok)?;
            data.playlist_tracks.push(PlaylistTrack {
                id,
                playlist_id: t.playlist_id,
                track_source: t.track_source,
                track_id: t.track_id,
                position: i32::try_from(t.position).unwrap_or(i32::MAX),
                added_at,
                title: t.title,
                artist: t.artist,
                album: t.album,
                duration_ms: t.duration_ms,
                image_url: t.image_url,
                url: wire.2,
            });
        }
        let mut occurrences = HashMap::<(SourceType, String), usize>::new();
        for s in store::list_union_sources(c, &p.id)? {
            let wire: (Option<String>, Option<String>) = c.query_row(
                "SELECT wire_id,added_at_iso FROM union_playlist_sources WHERE id=?1",
                [s.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let occurrence = occurrences
                .entry((s.source_type, s.source_playlist_id.clone()))
                .or_default();
            let id = resolve_wire_id(wire.0, occurrence, &mut source_ids, |n| {
                config_union_source_row_id(&p.id, s.source_type, &s.source_playlist_id, n)
            });
            if persist_ids {
                c.execute(
                    "UPDATE union_playlist_sources SET wire_id=?2 WHERE id=?1 AND wire_id IS NULL",
                    params![s.id, id],
                )?;
            }
            let added_at = wire
                .1
                .filter(|raw| sql_epoch(raw).ok() == Some(s.added_at))
                .map_or_else(|| sql_iso(s.added_at), Ok)?;
            data.union_playlist_sources.push(UnionPlaylistSource {
                id,
                union_playlist_id: s.union_playlist_id,
                source_type: s.source_type,
                source_playlist_id: s.source_playlist_id,
                position: i32::try_from(s.position).unwrap_or(i32::MAX),
                added_at,
            });
        }
        data.playlist_links.extend(
            link_store::list(c, &p.id)?
                .into_iter()
                .map(|link| join_link(p.id.clone(), link)),
        );
        data.custom_playlists.push(CustomPlaylist {
            id: p.id,
            name: p.name,
            description: p.description,
            image_url: p.image_url,
            created_at,
            updated_at,
            track_count: i32::try_from(p.track_count).unwrap_or(i32::MAX),
            playlist_type: p.playlist_type,
            is_distinct: p.is_distinct,
        });
    }
    // ColumnPreferences' legacy wire map cannot express widths; preserve widths locally.
    if c.query_row("SELECT EXISTS(SELECT 1 FROM column_preferences)", [], |r| {
        r.get::<_, bool>(0)
    })? {
        let layout = store::column_layout(c)?;
        for (position, index) in layout.column_order.iter().enumerate() {
            if let Some(key) = usize::try_from(*index)
                .ok()
                .and_then(|i| layout.columns.get(i))
            {
                data.column_preferences.insert(
                    key.clone(),
                    ColumnPreferences {
                        key: key.clone(),
                        visible: true,
                        position: i32::try_from(position).unwrap_or(i32::MAX),
                    },
                );
            }
        }
    }
    if let Some(raw) = c
        .query_row(
            "SELECT value FROM settings WHERE key='library.column_preferences'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        data.column_preferences = serde_json::from_str(&raw)?;
    }
    Ok(data)
}

/// Older versions and other devices put provider tokens into addresses.
fn strip_addresses(data: &mut AnyPlayerStateData) {
    for playlist in &mut data.custom_playlists {
        strip_in_place(&mut playlist.image_url);
    }
    for track in &mut data.playlist_tracks {
        strip_in_place(&mut track.url);
        strip_in_place(&mut track.image_url);
    }
}

/// Leaves only what may leave this device in the addresses.
fn share_addresses(data: &mut AnyPlayerStateData) {
    for playlist in &mut data.custom_playlists {
        share_in_place(&mut playlist.image_url, true);
    }
    for track in &mut data.playlist_tracks {
        let media_server = matches!(track.track_source, SourceType::Jellyfin | SourceType::Plex);
        share_in_place(&mut track.url, media_server);
        share_in_place(&mut track.image_url, media_server);
    }
}

/// Keeps the usable addresses that the same songs have in the same playlists here, and pictures of
/// playlists that come back as this device sends them.
fn keep_local_addresses(
    data: &mut AnyPlayerStateData,
    existing: &AnyPlayerStateData,
    servers: &[(SourceType, String)],
) {
    let key = |t: &PlaylistTrack| (t.playlist_id.clone(), t.track_source, t.track_id.clone());
    let mut known: HashMap<_, Vec<_>> = HashMap::new();
    for track in &existing.playlist_tracks {
        known.entry(key(track)).or_default().push(track);
    }
    for playlist in &mut data.custom_playlists {
        let known = existing.custom_playlists.iter();
        let known = known.filter(|p| p.id == playlist.id).find_map(|p| {
            let url = p.image_url.as_ref()?;
            is_sent_form(playlist.image_url.as_deref(), url).then_some(url)
        });
        if let Some(known) = known {
            playlist.image_url = Some(known.clone());
        }
    }
    let mut occurrences = HashMap::<_, usize>::new();
    for track in &mut data.playlist_tracks {
        let key = key(track);
        let Some(copies) = known.get(&key) else {
            continue;
        };
        let occurrence = occurrences.entry(key).or_default();
        let known = copies.get(*occurrence).unwrap_or(&copies[0]);
        *occurrence += 1;
        let server = servers.iter().find(|(s, _)| *s == track.track_source);
        let server = server.map(|(_, address)| address.as_str());
        keep_usable(&mut track.url, known.url.as_deref(), server);
        keep_usable(&mut track.image_url, known.image_url.as_deref(), server);
    }
}

fn apply(c: &Connection, data: &AnyPlayerStateData, replace_all: bool) -> ap_store::Result<()> {
    let incoming: HashSet<_> = data
        .custom_playlists
        .iter()
        .map(|p| p.id.as_str())
        .collect();
    if replace_all {
        for p in store::list_playlists(c)? {
            if !incoming.contains(p.id.as_str()) {
                store::delete_playlist(c, &p.id)?;
            }
        }
    }
    let links = group_links(data.playlist_links.iter().cloned());
    for p in &data.custom_playlists {
        let sources: Vec<_> = data
            .union_playlist_sources
            .iter()
            .filter(|s| s.union_playlist_id == p.id)
            .collect();
        let old_sources = store::list_union_sources(c, &p.id)?;
        let keep_cache = p.playlist_type == PlaylistType::Union
            && store::get_playlist(c, &p.id)?
                .is_some_and(|p| p.playlist_type == PlaylistType::Union)
            && old_sources
                .iter()
                .map(|s| (s.source_type, s.source_playlist_id.as_str()))
                .eq(sources
                    .iter()
                    .map(|s| (s.source_type, s.source_playlist_id.as_str())));
        store::upsert_playlist(
            c,
            &store::PlaylistRecord {
                id: p.id.clone(),
                name: p.name.clone(),
                description: p.description.clone(),
                image_url: p.image_url.clone(),
                created_at: sql_epoch(&p.created_at)?,
                updated_at: sql_epoch(&p.updated_at)?,
                track_count: i64::from(p.track_count),
                playlist_type: p.playlist_type,
                is_distinct: p.is_distinct,
            },
        )?;
        c.execute(
            "UPDATE custom_playlists SET created_at_iso=?2,updated_at_iso=?3 WHERE id=?1",
            params![p.id, p.created_at, p.updated_at],
        )?;
        c.execute("DELETE FROM playlist_tracks WHERE playlist_id=?1", [&p.id])?;
        c.execute(
            "DELETE FROM union_playlist_sources WHERE union_playlist_id=?1",
            [&p.id],
        )?;
        link_store::replace(c, &p.id, links.get(&p.id).map_or(&[], Vec::as_slice))?;
        if !keep_cache {
            catalog::remove_owner(c, &catalog::union_owner_key(&p.id))?;
        }
    }
    for t in &data.playlist_tracks {
        c.execute("INSERT INTO playlist_tracks (playlist_id,track_source,track_id,position,added_at,title,artist,album,duration_ms,image_url,wire_id,added_at_iso,url) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)", params![t.playlist_id,t.track_source.serial_name(),t.track_id,t.position,sql_epoch(&t.added_at)?,t.title,t.artist,t.album,t.duration_ms,t.image_url.as_deref().map(ap_model::strip_url_credentials),t.id,t.added_at,t.url.as_deref().map(ap_model::strip_url_credentials)])?;
    }
    for s in &data.union_playlist_sources {
        c.execute("INSERT INTO union_playlist_sources (union_playlist_id,source_type,source_playlist_id,position,added_at,wire_id,added_at_iso) VALUES (?1,?2,?3,?4,?5,?6,?7)", params![s.union_playlist_id,s.source_type.serial_name(),s.source_playlist_id,s.position,sql_epoch(&s.added_at)?,s.id,s.added_at])?;
    }
    if !data.column_preferences.is_empty() {
        let mut layout = store::column_layout(c)?;
        let mut columns: Vec<_> = data
            .column_preferences
            .values()
            .filter(|p| p.visible)
            .collect();
        columns.sort_by_key(|p| p.position);
        layout.columns = columns.into_iter().map(|p| p.key.clone()).collect();
        layout.column_order =
            (0..i64::try_from(layout.columns.len()).unwrap_or(i64::MAX)).collect();
        store::set_column_layout(c, &layout)?;
        c.execute("INSERT INTO settings (key,value) VALUES ('library.column_preferences',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [serde_json::to_string(&data.column_preferences)?])?;
    }
    Ok(())
}

fn config_entries(data: AnyPlayerStateData) -> Result<Vec<ConfigCustomPlaylist>> {
    let mut track_id: i32 = 0;
    let mut source_id: i32 = 0;
    let mut entries = vec![];
    for p in data.custom_playlists {
        let mut tracks = vec![];
        for t in data
            .playlist_tracks
            .iter()
            .filter(|t| t.playlist_id == p.id)
        {
            track_id = track_id
                .checked_add(1)
                .ok_or_else(|| LibraryError::Invalid("Too many config tracks".into()))?;
            tracks.push(ConfigTrack {
                id: track_id,
                playlist_id: t.playlist_id.clone(),
                track_source: t.track_source.serial_name().into(),
                track_id: t.track_id.clone(),
                position: t.position,
                added_at: epoch(&t.added_at)?,
                title: t.title.clone(),
                artist: t.artist.clone(),
                album: t.album.clone(),
                duration_ms: t.duration_ms,
                image_url: t.image_url.clone(),
            });
        }
        let mut union_sources = vec![];
        for s in data
            .union_playlist_sources
            .iter()
            .filter(|s| s.union_playlist_id == p.id)
        {
            source_id = source_id
                .checked_add(1)
                .ok_or_else(|| LibraryError::Invalid("Too many config sources".into()))?;
            union_sources.push(ConfigUnionSource {
                id: source_id,
                union_playlist_id: s.union_playlist_id.clone(),
                source_type: s.source_type.serial_name().into(),
                source_playlist_id: s.source_playlist_id.clone(),
                position: s.position,
                added_at: epoch(&s.added_at)?,
            });
        }
        let pairs = data
            .playlist_links
            .iter()
            .filter(|link| link.playlist_id == p.id)
            .map(|link| ConfigSongPair {
                first_source: link.first_source.serial_name().into(),
                first_track_id: link.first_track_id.clone(),
                second_source: link.second_source.serial_name().into(),
                second_track_id: link.second_track_id.clone(),
            })
            .collect();
        entries.push(ConfigCustomPlaylist {
            playlist: ConfigPlaylistEntry {
                id: p.id,
                name: p.name,
                description: p.description,
                image_url: p.image_url,
                created_at: epoch(&p.created_at)?,
                updated_at: epoch(&p.updated_at)?,
                track_count: p.track_count,
                playlist_type: p.playlist_type.serial_name().into(),
                is_distinct: p.is_distinct,
            },
            tracks,
            union_sources,
            pairs,
        });
    }
    Ok(entries)
}

fn exact_json(value: &impl serde::Serialize) -> Result<JsonElement> {
    JsonElement::parse(&serde_json::to_string(value)?)
        .map_err(|e| LibraryError::Invalid(e.to_string()))
}

// Existing wire ids survive deletion/reorder. Skip occupied occurrence ids when appending a new
// duplicate after earlier rows were removed, rather than violating the unique wire-id index.
fn resolve_wire_id(
    saved: Option<String>,
    occurrence: &mut usize,
    assigned: &mut HashSet<String>,
    derive: impl Fn(usize) -> String,
) -> String {
    if let Some(saved) = saved {
        *occurrence += 1;
        return saved;
    }
    loop {
        let id = derive(*occurrence);
        *occurrence += 1;
        if assigned.insert(id.clone()) {
            return id;
        }
    }
}

/// Runs playlist planning and application on the caller's connection. Savepoints compose with
/// an outer writer transaction, allowing sync compare/import/base recording to commit together.
/// `servers` are the addresses of the connected ones.
pub fn import_data_conn(
    c: &Connection,
    data: AnyPlayerStateData,
    policy: MergePolicy,
    dry_run: bool,
    suffix: &str,
    validate_custom_references: bool,
    servers: &[(SourceType, String)],
) -> Result<ImportSummary> {
    Ok(in_tx(c, |c| {
        let existing = snapshot(c, !dry_run)?;
        let mut plan =
            plan_playlist_import(data, &existing, policy, suffix, validate_custom_references)
                .map_err(|e| StoreError::Invalid(e.to_string()))?;
        if !dry_run {
            keep_local_addresses(&mut plan.data, &existing, servers);
            apply(c, &plan.data, policy == MergePolicy::ReplaceAll)?;
        }
        Ok(plan.summary)
    })?)
}

/// Exact sync playlists payload, evaluated in the caller's transaction.
pub fn export_playlists_json_conn(c: &Connection) -> Result<JsonElement> {
    let mut data = in_tx(c, |c| snapshot(c, true))?;
    share_addresses(&mut data);
    exact_json(&config_entries(data)?)
}

/// The signature of the playlists as older versions exported them, with addresses as stored. Only
/// for comparing with a signature that such a version recorded: what is signed can hold credentials
/// and stays in here.
pub fn old_playlists_signature_conn(c: &Connection) -> Result<String> {
    let entries = config_entries(stored_snapshot(c, false)?)?;
    Ok(signatures::playlists(Some(&exact_json(&entries)?)))
}

/// Provider URLs live in the application's keyring, not SQLite. Snapshot connections before
/// entering the writer transaction; no keyring I/O occurs here.
pub fn export_provider_config_json_conn(
    _connection: &Connection,
    stored: &IndexMap<SourceType, StoredConnection>,
) -> Result<JsonElement> {
    let server = |source| {
        stored
            .get(&source)
            .and_then(|c| c.server_url.as_ref())
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| shareable_server(s))
            .map(|s| ConfigServer {
                base_url: Some(s.into_owned()),
            })
    };
    exact_json(&ConfigProviderConfigs {
        spotify: None,
        jellyfin: server(SourceType::Jellyfin),
        plex: server(SourceType::Plex),
    })
}

/// Imports config/sync payloads in the caller's transaction. Apply `connection_updates` only
/// after that transaction commits; dry runs return no side effects. `servers` are the addresses of
/// the connected ones.
pub fn import_json_conn(
    c: &Connection,
    file: &JsonElement,
    policy: MergePolicy,
    dry_run: bool,
    servers: &[(SourceType, String)],
) -> Result<ImportSummary> {
    let config = serde_json::from_str(&file.to_string())?;
    Ok(in_tx(c, |c| {
        import_config_conn(c, config, policy, dry_run, servers)
            .map_err(|e| StoreError::Invalid(e.to_string()))
    })?)
}

/// The playlist id, the readable pairs of a sync `playlists` entry and the number of pairs with a
/// source this version does not know; `None` without any.
fn entry_pairs(entry: &JsonElement) -> Option<(&str, Vec<SongLink>, usize)> {
    let entry = entry.as_object()?;
    let JsonElement::String(id) = entry.get("playlist")?.as_object()?.get("id")? else {
        return None;
    };
    let pairs = entry.get("pairs")?.as_array()?;
    let mut unknown = 0;
    let links: Vec<_> = pairs
        .iter()
        .filter_map(|pair| serde_json::from_str(&pair.to_string()).ok())
        .filter_map(|pair| {
            let link = parse_pair(pair);
            unknown += usize::from(link.is_none());
            link
        })
        .collect();
    (!links.is_empty() || unknown > 0).then_some((id.as_str(), links, unknown))
}

/// Copies missing pairs into local playlists with the same id, keeping local links on conflict.
/// Own playlists only get pairs whose songs they still contain; combined playlists keep links
/// for songs that can return. Skips malformed pairs without changing anything else, including
/// `updated_at`. Returns a warning for each pair with an unknown source, as an import does. Runs
/// in the caller's transaction.
pub fn import_missing_pairs_conn(c: &Connection, playlists: &JsonElement) -> Result<Vec<String>> {
    let entries = playlists.as_array().unwrap_or_default();
    Ok(in_tx(c, |c| {
        let mut warnings = vec![];
        for (id, mut links, unknown) in entries.iter().filter_map(entry_pairs) {
            let Some(playlist) = store::get_playlist(c, id)? else {
                continue;
            };
            warnings.extend(std::iter::repeat_n(UNKNOWN_PAIR_SOURCE.to_owned(), unknown));
            if playlist.playlist_type == PlaylistType::Standard {
                let tracks: Vec<_> = store::list_tracks(c, id)?
                    .iter()
                    .map(store::PlaylistTrackRecord::to_track)
                    .collect();
                links = song_links::active(&links, &tracks);
            }
            if !links.is_empty() {
                let mut local = link_store::list(c, id)?;
                let count = local.len();
                song_links::add_missing(&mut local, &links);
                if local.len() != count {
                    link_store::replace(c, id, &local)?;
                }
            }
        }
        Ok(warnings)
    })?)
}

fn import_config_conn(
    c: &Connection,
    config: ConfigFile,
    policy: MergePolicy,
    dry_run: bool,
    servers: &[(SourceType, String)],
) -> Result<ImportSummary> {
    if config.export_version != CONFIG_EXPORT_VERSION {
        return Err(LibraryError::Invalid(format!(
            "Unsupported config file version: {}",
            config.export_version
        )));
    }
    let mut data = AnyPlayerStateData::default();
    let mut warnings = vec![];
    let mut tracks = HashMap::<(String, SourceType, String), usize>::new();
    let mut sources = HashMap::<(String, SourceType, String), usize>::new();
    for entry in config.custom_playlists {
        let p = entry.playlist;
        for pair in entry.pairs {
            if let Some(link) = parse_pair(pair) {
                data.playlist_links.push(join_link(p.id.clone(), link));
            } else {
                warnings.push(UNKNOWN_PAIR_SOURCE.into());
            }
        }
        let kind = parse_config_playlist_type(&p.playlist_type).unwrap_or_else(|| {
            warnings.push(format!(
                "Unknown playlist_type '{}' for playlist '{}'; defaulted to 'standard'",
                p.playlist_type, p.id
            ));
            PlaylistType::Standard
        });
        data.custom_playlists.push(CustomPlaylist {
            id: p.id,
            name: p.name,
            description: p.description,
            image_url: p.image_url,
            created_at: iso(p.created_at)?,
            updated_at: iso(p.updated_at)?,
            track_count: p.track_count,
            playlist_type: kind,
            is_distinct: p.is_distinct,
        });
        for t in entry.tracks {
            let Some(source) = parse_config_source_type(&t.track_source) else {
                warnings.push(format!(
                    "Unknown track_source '{}' for track '{}'; skipped",
                    t.track_source, t.track_id
                ));
                continue;
            };
            let occurrence = tracks
                .entry((t.playlist_id.clone(), source, t.track_id.clone()))
                .or_default();
            let id = config_track_row_id(&t.playlist_id, source, &t.track_id, *occurrence);
            *occurrence += 1;
            data.playlist_tracks.push(PlaylistTrack {
                id,
                playlist_id: t.playlist_id,
                track_source: source,
                track_id: t.track_id,
                position: t.position,
                added_at: iso(t.added_at)?,
                title: t.title,
                artist: t.artist,
                album: t.album,
                duration_ms: t.duration_ms,
                image_url: t.image_url,
                url: None,
            });
        }
        for s in entry.union_sources {
            let Some(source) = parse_config_source_type(&s.source_type) else {
                warnings.push(format!(
                    "Unknown source_type '{}' for union source '{}'; skipped",
                    s.source_type, s.source_playlist_id
                ));
                continue;
            };
            let occurrence = sources
                .entry((
                    s.union_playlist_id.clone(),
                    source,
                    s.source_playlist_id.clone(),
                ))
                .or_default();
            let id = config_union_source_row_id(
                &s.union_playlist_id,
                source,
                &s.source_playlist_id,
                *occurrence,
            );
            *occurrence += 1;
            data.union_playlist_sources.push(UnionPlaylistSource {
                id,
                union_playlist_id: s.union_playlist_id,
                source_type: source,
                source_playlist_id: s.source_playlist_id,
                position: s.position,
                added_at: iso(s.added_at)?,
            });
        }
    }
    let mut summary = import_data_conn(c, data, policy, dry_run, "cfg", false, servers)?;
    if config
        .provider_configs
        .spotify
        .is_some_and(|s| s.client_id.is_some() || s.redirect_uri.is_some())
    {
        warnings.push(
            "Spotify client_id/redirect_uri in config are app build settings — skipped".into(),
        );
    }
    for (source, server) in [
        (SourceType::Jellyfin, config.provider_configs.jellyfin),
        (SourceType::Plex, config.provider_configs.plex),
    ] {
        if let Some(server_url) = server
            .and_then(|s| s.base_url)
            .filter(|s| !s.trim().is_empty())
        {
            summary.connections_imported += 1;
            if !dry_run {
                let server_url = strip_server_credentials(&server_url).into_owned();
                summary
                    .connection_updates
                    .push(ConnectionUpdate { source, server_url });
            }
        }
    }
    summary.warnings.extend(warnings);
    Ok(summary)
}
