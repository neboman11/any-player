mod support;
use ap_library::transfer::*;
use ap_model::{
    ColumnPreferences, CustomPlaylist, PlaybackStateType, PlaybackStatus, PlaylistTrack,
    PlaylistType, RepeatMode, SourceType, UnionPlaylistSource, wire::*,
};
use std::sync::Arc;
use support::*;

fn p(id: &str, name: &str, kind: PlaylistType) -> CustomPlaylist {
    CustomPlaylist {
        id: id.into(),
        name: name.into(),
        description: None,
        image_url: None,
        created_at: "2023-11-14T22:13:20Z".into(),
        updated_at: "2023-11-14T22:13:20Z".into(),
        track_count: 1,
        playlist_type: kind,
        is_distinct: false,
    }
}
fn t(id: &str, parent: &str) -> PlaylistTrack {
    PlaylistTrack {
        id: id.into(),
        playlist_id: parent.into(),
        track_source: SourceType::Plex,
        track_id: "song".into(),
        position: 0,
        added_at: "2023-11-14T22:13:20Z".into(),
        title: "Song".into(),
        artist: "Artist".into(),
        album: None,
        duration_ms: None,
        image_url: None,
        url: None,
    }
}
fn sample() -> AnyPlayerStateData {
    AnyPlayerStateData {
        custom_playlists: vec![p("p", "local", PlaylistType::Standard)],
        playlist_tracks: vec![t("row", "p")],
        ..Default::default()
    }
}
fn envelope(data: AnyPlayerStateData) -> String {
    AnyPlayerStateEnvelope::new(
        "2026-01-01T00:00:00Z".into(),
        SourceAppInfo {
            platform: "android".into(),
            app_version: "test".into(),
        },
        data,
    )
    .to_json()
}

#[test]
fn keep_local_remaps_children_and_custom_references_deterministically() {
    let existing = sample();
    let mut incoming = sample();
    incoming.custom_playlists[0].name = "incoming".into();
    incoming.union_playlist_sources.push(UnionPlaylistSource {
        id: "link".into(),
        union_playlist_id: "p".into(),
        source_type: SourceType::Custom,
        source_playlist_id: "p".into(),
        position: 0,
        added_at: "now".into(),
    });
    let first = plan_playlist_import(
        incoming.clone(),
        &existing,
        MergePolicy::MergeKeepLocal,
        "import",
        true,
    )
    .unwrap();
    let second = plan_playlist_import(
        incoming,
        &existing,
        MergePolicy::MergeKeepLocal,
        "import",
        true,
    )
    .unwrap();
    assert_eq!(first.data, second.data);
    assert!(first.data.custom_playlists[0].id.starts_with("p_import_"));
    assert_ne!(first.data.playlist_tracks[0].id, "row");
    assert_eq!(
        first.data.custom_playlists[0].id,
        first.data.playlist_tracks[0].playlist_id
    );
    assert_eq!(
        first.data.custom_playlists[0].id,
        first.data.union_playlist_sources[0].source_playlist_id
    );
    assert_eq!(first.summary.tracks_added, 1);
}
#[test]
fn prefer_import_counts_updates_and_stable_positions() {
    let existing = sample();
    let mut incoming = sample();
    incoming.custom_playlists[0].name = "incoming".into();
    incoming.playlist_tracks = [5, 2, 5]
        .into_iter()
        .enumerate()
        .map(|(i, position)| {
            let mut row = t(["a", "row", "c"][i], "p");
            row.position = position;
            row
        })
        .collect();
    let plan = plan_playlist_import(
        incoming,
        &existing,
        MergePolicy::MergePreferImport,
        "import",
        true,
    )
    .unwrap();
    assert_eq!(plan.summary.playlists_updated, 1);
    assert_eq!(plan.summary.tracks_updated, 1);
    assert_eq!(plan.summary.tracks_added, 2);
    assert_eq!(
        plan.data
            .playlist_tracks
            .iter()
            .map(|t| (t.id.as_str(), t.position))
            .collect::<Vec<_>>(),
        [("row", 0), ("a", 1), ("c", 2)]
    );
}
#[tokio::test]
async fn state_roundtrip_preserves_wire_ids_iso_precision_url_columns_and_empty_unions() {
    let (_dir, db) = database().await;
    let service = TransferService::new(db, Arc::new(Connections::default()));
    let mut data = sample();
    data.custom_playlists[0].created_at = "2023-11-14T22:13:20.123Z".into();
    data.playlist_tracks[0].added_at = "2023-11-14T22:13:20.456Z".into();
    data.playlist_tracks[0].url = Some("file:///song.flac".into());
    data.custom_playlists
        .push(p("empty", "empty", PlaylistType::Union));
    data.column_preferences.insert(
        "artist".into(),
        ColumnPreferences {
            key: "artist".into(),
            visible: false,
            position: 7,
        },
    );
    let raw = envelope(data.clone());
    let summary = service
        .import_state(&raw, MergePolicy::ReplaceAll, None, false)
        .await
        .unwrap();
    assert_eq!(summary.playlists_added, 2);
    let snapshot = service.snapshot().await.unwrap();
    // Database listing order is updated_at DESC/id; compare each domain by identity.
    assert_eq!(snapshot.playlist_tracks, data.playlist_tracks);
    assert_eq!(snapshot.column_preferences, data.column_preferences);
    assert_eq!(
        snapshot
            .custom_playlists
            .iter()
            .find(|p| p.id == "p")
            .unwrap(),
        &data.custom_playlists[0]
    );
    let again = service
        .import_state(&raw, MergePolicy::MergePreferImport, None, false)
        .await
        .unwrap();
    assert_eq!(again.tracks_updated, 1);
    assert_eq!(again.tracks_added, 0);
}
#[tokio::test]
async fn config_exports_match_every_golden_fixture_byte_for_byte_and_reimport_is_idempotent() {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../../fixtures/config_ids.json")).unwrap();
    for case in fixtures["export_json"].as_array().unwrap() {
        let (_dir, db) = database().await;
        let service = TransferService::new(db, Arc::new(Connections::default()));
        let expected = case["json"].as_str().unwrap();
        let input = format!(
            "{{\"export_version\":1,\"provider_configs\":{{}},\"custom_playlists\":{expected}}}"
        );
        service
            .import_config(&input, MergePolicy::ReplaceAll, false)
            .await
            .unwrap();
        assert_eq!(
            service.export_playlists_json().await.unwrap().to_string(),
            expected,
            "{}",
            case["name"]
        );
        let first = service.snapshot().await.unwrap();
        service
            .import_config(&input, MergePolicy::ReplaceAll, false)
            .await
            .unwrap();
        assert_eq!(first, service.snapshot().await.unwrap());
    }
}
#[tokio::test]
async fn repeated_tracks_and_union_sources_get_occurrence_aware_ids() {
    let (_dir, db) = database().await;
    let service = TransferService::new(db, Arc::new(Connections::default()));
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../fixtures/config_ids.json")).unwrap();
    let mut entries: serde_json::Value =
        serde_json::from_str(fixture["export_json"][1]["json"].as_str().unwrap()).unwrap();
    let track = entries[0]["tracks"][0].clone();
    entries[0]["tracks"].as_array_mut().unwrap().push(track);
    let input =
        serde_json::json!({"export_version":1,"provider_configs":{},"custom_playlists":entries});
    service
        .import_config(&input.to_string(), MergePolicy::ReplaceAll, false)
        .await
        .unwrap();
    let data = service.snapshot().await.unwrap();
    assert_eq!(data.playlist_tracks.len(), 3);
    assert_eq!(
        data.playlist_tracks[0].id,
        config_track_row_id("p1", SourceType::Spotify, "abc", 0)
    );
    assert_eq!(
        data.playlist_tracks[1].id,
        config_track_row_id("p1", SourceType::Spotify, "abc", 1)
    );
    let mut entries: serde_json::Value =
        serde_json::from_str(fixture["export_json"][2]["json"].as_str().unwrap()).unwrap();
    let source = entries[0]["union_sources"][0].clone();
    entries[0]["union_sources"]
        .as_array_mut()
        .unwrap()
        .push(source);
    let input =
        serde_json::json!({"export_version":1,"provider_configs":{},"custom_playlists":entries});
    service
        .import_config(&input.to_string(), MergePolicy::ReplaceAll, false)
        .await
        .unwrap();
    let data = service.snapshot().await.unwrap();
    assert_eq!(
        data.union_playlist_sources[0].id,
        config_union_source_row_id("u1", SourceType::Jellyfin, "jf", 0)
    );
    assert_eq!(
        data.union_playlist_sources[1].id,
        config_union_source_row_id("u1", SourceType::Jellyfin, "jf", 1)
    );
}
#[tokio::test]
async fn dry_run_changes_neither_playlists_connections_nor_playback() {
    let (_dir, db) = database().await;
    let connections = Arc::new(Connections::default());
    let service = TransferService::new(db.clone(), connections.clone());
    let mut data = sample();
    data.connections.insert(
        SourceType::Plex,
        ExportedConnection {
            source: SourceType::Plex,
            server_url: Some("http://plex".into()),
            username: None,
            token: Some("secret".into()),
            api_key: None,
            spotify_connected: None,
            spotify_premium: None,
        },
    );
    let summary = service
        .import_state(
            &envelope(data),
            MergePolicy::ReplaceAll,
            Some("unused"),
            true,
        )
        .await
        .unwrap();
    assert_eq!(summary.playlists_added, 1);
    assert_eq!(summary.connections_imported, 1);
    assert_eq!(
        service.snapshot().await.unwrap().custom_playlists,
        [] as [ap_model::CustomPlaylist; 0]
    );
    assert!(connections.0.lock().unwrap().is_empty());
    assert!(summary.playback_settings.is_none());
    let tables = db
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'library_%'",
                [],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(tables, 0);
}
#[tokio::test]
async fn merge_replaces_children_only_for_imported_playlists_and_bad_references_are_atomic() {
    let (_dir, db) = database().await;
    let service = TransferService::new(db, Arc::new(Connections::default()));
    let mut initial = sample();
    initial
        .custom_playlists
        .push(p("keep", "keep", PlaylistType::Standard));
    initial.playlist_tracks.push(t("keep-row", "keep"));
    service
        .import_data(initial, MergePolicy::ReplaceAll, false, "import", true)
        .await
        .unwrap();
    let mut incoming = sample();
    incoming.playlist_tracks.clear();
    service
        .import_data(
            incoming,
            MergePolicy::MergePreferImport,
            false,
            "import",
            true,
        )
        .await
        .unwrap();
    let before = service.snapshot().await.unwrap();
    assert_eq!(before.playlist_tracks.len(), 1);
    assert_eq!(before.playlist_tracks[0].playlist_id, "keep");
    let mut malformed = sample();
    malformed.playlist_tracks[0].playlist_id = "missing".into();
    assert!(
        service
            .import_data(malformed, MergePolicy::ReplaceAll, false, "import", true)
            .await
            .is_err()
    );
    assert_eq!(before, service.snapshot().await.unwrap());
}
fn playback() -> PlaybackStatus {
    PlaybackStatus {
        state: PlaybackStateType::Paused,
        shuffle: true,
        repeat_mode: RepeatMode::All,
        volume: 57,
        current_track: None,
        position: 0,
        duration: 0,
        queue: vec![],
        ordered_queue: vec![],
        error_message: None,
    }
}
#[tokio::test]
async fn portable_private_and_connection_merging_follow_android_policy() {
    let (_dir, db) = database().await;
    let connections = Arc::new(Connections::default());
    for source in [SourceType::Jellyfin, SourceType::Spotify] {
        let mut c = StoredConnection::new(source);
        c.token = Some("secret".into());
        c.server_url = Some("http://local".into());
        connections.0.lock().unwrap().insert(source, c);
    }
    let service = TransferService::new(db, connections.clone());
    let portable = service
        .export_state(ExportMode::Portable, None, Some(playback()), "test")
        .await
        .unwrap();
    assert!(!portable.contains("secret"));
    assert!(
        service
            .export_state(ExportMode::Private, None, None, "test")
            .await
            .is_err()
    );
    let private = service
        .export_state(
            ExportMode::Private,
            Some("password"),
            Some(playback()),
            "test",
        )
        .await
        .unwrap();
    let decoded = decode_and_verify(&private, Some("password")).unwrap();
    assert_eq!(
        decoded.data.connections[&SourceType::Jellyfin]
            .token
            .as_deref(),
        Some("secret")
    );
    assert_eq!(decoded.data.connections[&SourceType::Spotify].token, None);
    assert!(
        service
            .import_state(&private, MergePolicy::ReplaceAll, Some("wrong"), false)
            .await
            .is_err()
    );
    let summary = service
        .import_state(&private, MergePolicy::ReplaceAll, Some("password"), false)
        .await
        .unwrap();
    assert_eq!(summary.playback_settings.unwrap().volume, 57);
    assert!(
        service
            .import_state(
                &private,
                MergePolicy::MergeKeepLocal,
                Some("password"),
                false
            )
            .await
            .unwrap()
            .playback_settings
            .is_none()
    );
    let mut data = AnyPlayerStateData::default();
    data.connections.insert(
        SourceType::Spotify,
        ExportedConnection {
            source: SourceType::Spotify,
            server_url: None,
            username: Some("new".into()),
            token: Some("ignore".into()),
            api_key: None,
            spotify_connected: Some(true),
            spotify_premium: Some(true),
        },
    );
    let summary = service
        .import_state(
            &envelope(data),
            MergePolicy::MergeKeepLocal,
            Some("pass"),
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        summary.warnings,
        ["Spotify raw access token ignored by policy"]
    );
    let stored = connections.0.lock().unwrap();
    assert_eq!(
        stored[&SourceType::Spotify].token.as_deref(),
        Some("secret")
    );
    assert_eq!(
        stored[&SourceType::Spotify].server_url.as_deref(),
        Some("http://local")
    );
}
#[tokio::test]
async fn legacy_desktop_seconds_config_import_unknown_types_and_cfg_remap() {
    let (_dir, db) = database().await;
    let connections = Arc::new(Connections::default());
    let service = TransferService::new(db, connections.clone());
    service
        .import_data(sample(), MergePolicy::ReplaceAll, false, "import", true)
        .await
        .unwrap();
    let raw = r#"{"export_version":1,"provider_configs":{"spotify":{"client_id":"build"},"plex":{"base_url":"http://plex"}},"custom_playlists":[{"playlist":{"id":"p","name":"desktop","created_at":1700000000,"updated_at":1700000001,"track_count":0,"playlist_type":"future"},"tracks":[{"id":1,"playlist_id":"p","track_source":"unknown","track_id":"bad","position":99,"added_at":1700000000,"title":"bad","artist":"bad"}]}]}"#;
    let summary = service
        .import_config(raw, MergePolicy::MergeKeepLocal, false)
        .await
        .unwrap();
    assert_eq!(summary.warnings.len(), 3);
    assert_eq!(summary.connections_imported, 1);
    let snapshot = service.snapshot().await.unwrap();
    assert_eq!(snapshot.custom_playlists.len(), 2);
    assert!(
        snapshot
            .custom_playlists
            .iter()
            .any(|p| p.id.starts_with("p_cfg_") && p.updated_at == "2023-11-14T22:13:21Z")
    );
    assert_eq!(
        service
            .export_provider_config_json()
            .await
            .unwrap()
            .to_string(),
        r#"{"plex":{"base_url":"http://plex"}}"#
    );
}
#[test]
fn summary_format_matches_android() {
    assert_eq!(
        ImportSummary::default().to_string(),
        "Import complete. playlists +0/~0, tracks +0/~0, union +0/~0, connections +0/skip 0, no warnings"
    );
}

#[tokio::test]
async fn all_android_state_vectors_import_without_losing_wire_data() {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../../fixtures/state_transfer.json")).unwrap();
    for case in fixtures["cases"].as_array().unwrap() {
        let (_dir, db) = database().await;
        let service = TransferService::new(db, Arc::new(Connections::default()));
        let raw = case["envelope_json"].as_str().unwrap();
        let expected = decode_and_verify(raw, None).unwrap();
        service
            .import_state(raw, MergePolicy::ReplaceAll, None, false)
            .await
            .unwrap();
        let mut actual = service.snapshot().await.unwrap();
        let mut playlists = expected.data.custom_playlists;
        actual.custom_playlists.sort_by(|a, b| a.id.cmp(&b.id));
        playlists.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(actual.custom_playlists, playlists, "{}", case["name"]);
        assert_eq!(
            actual.playlist_tracks, expected.data.playlist_tracks,
            "{}",
            case["name"]
        );
        assert_eq!(
            actual.union_playlist_sources, expected.data.union_playlist_sources,
            "{}",
            case["name"]
        );
        assert_eq!(
            actual.column_preferences, expected.data.column_preferences,
            "{}",
            case["name"]
        );
    }
}

#[tokio::test]
async fn malformed_files_do_not_mutate_database_and_legacy_seed_imports() {
    let (_dir, db) = database().await;
    let service = TransferService::new(db, Arc::new(Connections::default()));
    let legacy = include_str!("../../../fixtures/legacy-state.json");
    assert_eq!(
        service
            .import_state(legacy, MergePolicy::MergePreferImport, None, true)
            .await
            .unwrap(),
        ImportSummary::default()
    );
    service
        .import_data(sample(), MergePolicy::ReplaceAll, false, "import", true)
        .await
        .unwrap();
    let before = service.snapshot().await.unwrap();
    let raw = envelope(sample()).replace("\"local\"", "\"tampered\"");
    assert!(
        service
            .import_state(&raw, MergePolicy::ReplaceAll, None, false)
            .await
            .is_err()
    );
    assert!(
        service
            .import_config(
                r#"{"export_version":2,"provider_configs":{}}"#,
                MergePolicy::ReplaceAll,
                false
            )
            .await
            .is_err()
    );
    assert_eq!(before, service.snapshot().await.unwrap());
}

#[tokio::test]
async fn keep_local_repeated_import_is_stable_and_keeps_local_children() {
    let (_dir, db) = database().await;
    let service = TransferService::new(db, Arc::new(Connections::default()));
    service
        .import_data(sample(), MergePolicy::ReplaceAll, false, "import", true)
        .await
        .unwrap();
    let mut incoming = sample();
    incoming.custom_playlists[0].name = "incoming".into();
    incoming.playlist_tracks[0].title = "Imported".into();
    service
        .import_data(
            incoming.clone(),
            MergePolicy::MergeKeepLocal,
            false,
            "import",
            true,
        )
        .await
        .unwrap();
    let first = service.snapshot().await.unwrap();
    service
        .import_data(incoming, MergePolicy::MergeKeepLocal, false, "import", true)
        .await
        .unwrap();
    assert_eq!(first, service.snapshot().await.unwrap());
    assert_eq!(
        first
            .playlist_tracks
            .iter()
            .find(|t| t.playlist_id == "p")
            .unwrap()
            .title,
        "Song"
    );
}

#[tokio::test]
async fn exported_local_wire_ids_survive_remove_reorder_and_append() {
    let (_dir, db) = database().await;
    let catalog = ap_library::CatalogRepository::new(db.clone(), vec![])
        .await
        .unwrap();
    let playlists = ap_library::PlaylistRepository::new(db.clone(), catalog)
        .await
        .unwrap();
    let service = TransferService::new(db, Arc::new(Connections::default()));
    let p = playlists
        .create("local", PlaylistType::Standard)
        .await
        .unwrap();
    let track = track("same", SourceType::Plex);
    playlists
        .add_tracks(&p.id, vec![track.clone(), track.clone()])
        .await
        .unwrap();
    let before = service.snapshot().await.unwrap();
    playlists.remove_track_at(&p.id, 0).await.unwrap();
    playlists.add_tracks(&p.id, vec![track]).await.unwrap();
    let after = service.snapshot().await.unwrap();
    assert_eq!(after.playlist_tracks[0].id, before.playlist_tracks[1].id);
    assert_ne!(after.playlist_tracks[0].id, after.playlist_tracks[1].id);
}

#[tokio::test]
async fn sync_export_import_and_base_record_share_one_writer_transaction() {
    let (_dir, db) = database().await;
    let service = TransferService::new(db.clone(), Arc::new(Connections::default()));
    service
        .import_data(sample(), MergePolicy::ReplaceAll, false, "import", true)
        .await
        .unwrap();
    db.call(|c| {
        ap_store::in_tx(c, |c| {
            let rows = export_playlists_json_conn(c)
                .map_err(|e| ap_store::StoreError::Invalid(e.to_string()))?;
            let mut stored = indexmap::IndexMap::new();
            let mut connection = StoredConnection::new(SourceType::Plex);
            connection.server_url = Some("http://plex".into());
            stored.insert(SourceType::Plex, connection);
            let providers = export_provider_config_json_conn(c, &stored)
                .map_err(|e| ap_store::StoreError::Invalid(e.to_string()))?;
            let file = ap_model::json::JsonElement::parse(&format!(
                r#"{{"export_version":1,"provider_configs":{providers},"custom_playlists":{rows}}}"#
            ))
            .unwrap();
            let summary = import_json_conn(c, &file, MergePolicy::ReplaceAll, false, &[])
                .map_err(|e| ap_store::StoreError::Invalid(e.to_string()))?;
            assert_eq!(summary.playlists_updated, 1);
            assert_eq!(
                summary.connection_updates,
                [ConnectionUpdate {
                    source: SourceType::Plex,
                    server_url: "http://plex".into()
                }]
            );
            assert_eq!(export_playlists_json_conn(c).unwrap(), rows);
            c.execute(
                "INSERT INTO settings (key,value) VALUES ('test.sync.base','1')",
                [],
            )?;
            Ok(())
        })
    })
    .await
    .unwrap();
    let before = service.snapshot().await.unwrap();
    assert!(
        db.call(|c| ap_store::in_tx(c, |c| {
            let file =
                ap_model::json::JsonElement::parse(r#"{"export_version":1,"provider_configs":{}}"#)
                    .unwrap();
            import_json_conn(c, &file, MergePolicy::ReplaceAll, false, &[])
                .map_err(|e| ap_store::StoreError::Invalid(e.to_string()))?;
            c.execute(
                "UPDATE settings SET value='2' WHERE key='test.sync.base'",
                [],
            )?;
            Err::<(), _>(ap_store::StoreError::Invalid(
                "rollback sync transaction".into(),
            ))
        }))
        .await
        .is_err()
    );
    assert_eq!(service.snapshot().await.unwrap(), before);
    let base = db
        .read(|c| {
            Ok(c.query_row(
                "SELECT value FROM settings WHERE key='test.sync.base'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(base, "1");
}

fn song(row: &str, parent: &str, (source, id): (SourceType, &str), position: i32) -> PlaylistTrack {
    PlaylistTrack {
        track_source: source,
        track_id: id.into(),
        position,
        title: id.into(),
        ..t(row, parent)
    }
}
fn pair(
    parent: &str,
    (first_source, first): (SourceType, &str),
    (second_source, second): (SourceType, &str),
) -> PlaylistSongLink {
    PlaylistSongLink {
        playlist_id: parent.into(),
        first_source,
        first_track_id: first.into(),
        second_source,
        second_track_id: second.into(),
    }
}
const A: (SourceType, &str) = (SourceType::Plex, "a");
const B: (SourceType, &str) = (SourceType::Spotify, "b");
const C: (SourceType, &str) = (SourceType::Plex, "c");
/// Playlist `p` with the songs A, B and C.
fn songs(links: Vec<PlaylistSongLink>) -> AnyPlayerStateData {
    let mut playlist = p("p", "local", PlaylistType::Standard);
    playlist.track_count = 3;
    AnyPlayerStateData {
        custom_playlists: vec![playlist],
        playlist_tracks: vec![
            song("row-a", "p", A, 0),
            song("row-b", "p", B, 1),
            song("row-c", "p", C, 2),
        ],
        playlist_links: links,
        ..Default::default()
    }
}
async fn service_with(
    data: AnyPlayerStateData,
) -> (tempfile::TempDir, ap_store::Db, TransferService) {
    let (dir, db) = database().await;
    let service = TransferService::new(db.clone(), Arc::new(Connections::default()));
    service
        .import_data(data, MergePolicy::ReplaceAll, false, "import", true)
        .await
        .unwrap();
    (dir, db, service)
}
fn config(entries: &str) -> String {
    format!(r#"{{"export_version":1,"provider_configs":{{}},"custom_playlists":{entries}}}"#)
}

#[tokio::test]
async fn pairs_round_trip_through_config_and_state_file() {
    // Not in link order: plex sorts before spotify.
    let data = songs(vec![pair("p", B, C), pair("p", A, B)]);
    let ordered = [pair("p", A, B), pair("p", B, C)];
    let (_dir, _db, source) = service_with(data).await;

    let entries = source.export_playlists_json().await.unwrap().to_string();
    assert!(entries.contains(
        r#""pairs":[{"first_source":"plex","first_track_id":"a","second_source":"spotify","second_track_id":"b"},{"first_source":"spotify","first_track_id":"b","second_source":"plex","second_track_id":"c"}]"#
    ));
    let (_dir, _db, target) = service_with(AnyPlayerStateData::default()).await;
    target
        .import_config(&config(&entries), MergePolicy::ReplaceAll, false)
        .await
        .unwrap();
    assert_eq!(target.snapshot().await.unwrap().playlist_links, ordered);

    let state = source
        .export_state(ExportMode::Portable, None, None, "test")
        .await
        .unwrap();
    let (_dir, _db, target) = service_with(AnyPlayerStateData::default()).await;
    let summary = target
        .import_state(&state, MergePolicy::ReplaceAll, None, false)
        .await
        .unwrap();
    assert_eq!(summary.warnings, [] as [String; 0]);
    assert_eq!(target.snapshot().await.unwrap().playlist_links, ordered);
}

#[tokio::test]
async fn state_export_sorts_all_pairs_by_link_order_then_playlist() {
    let tied = [pair("y", B, C), pair("z", B, C)];
    let (_dir, _db, service) = service_with(AnyPlayerStateData {
        custom_playlists: ["y", "z"]
            .map(|id| p(id, id, PlaylistType::Standard))
            .into(),
        playlist_links: vec![tied[1].clone(), tied[0].clone(), pair("z", A, B)],
        ..Default::default()
    })
    .await;
    let state = service
        .export_state(ExportMode::Portable, None, None, "test")
        .await
        .unwrap();
    let links = decode_and_verify(&state, None).unwrap().data.playlist_links;
    let [y, z] = tied;
    assert_eq!(links, [pair("z", A, B), y, z]);
}

#[test]
fn renamed_copy_keeps_pairs() {
    let existing = songs(vec![]);
    let mut incoming = songs(vec![pair("p", A, B)]);
    incoming.custom_playlists[0].name = "incoming".into();
    let plan = plan_playlist_import(
        incoming,
        &existing,
        MergePolicy::MergeKeepLocal,
        "import",
        true,
    )
    .unwrap();
    let id = &plan.data.custom_playlists[0].id;
    assert_ne!(id, "p");
    assert_eq!(plan.data.playlist_links, [pair(id, A, B)]);
}

#[tokio::test]
async fn keep_local_treats_different_pairs_as_a_conflict() {
    let (none, a_b, a_c) = (vec![], vec![pair("p", A, B)], vec![pair("p", A, C)]);
    for (local, incoming) in [(a_b.clone(), none.clone()), (none, a_b.clone()), (a_b, a_c)] {
        let (_dir, _db, service) = service_with(songs(local.clone())).await;
        let before = service.snapshot().await.unwrap();
        let summary = service
            .import_data(
                songs(incoming.clone()),
                MergePolicy::MergeKeepLocal,
                false,
                "import",
                true,
            )
            .await
            .unwrap();
        assert_eq!(summary.playlists_added, 1);
        let after = service.snapshot().await.unwrap();
        let copy = after.custom_playlists.iter().find(|p| p.id != "p").unwrap();
        let of = |id: &str| {
            let tracks = after.playlist_tracks.iter().filter(|t| t.playlist_id == id);
            let links = after.playlist_links.iter().filter(|l| l.playlist_id == id);
            (
                tracks.cloned().collect::<Vec<_>>(),
                links.cloned().collect::<Vec<_>>(),
            )
        };
        assert!(after.custom_playlists.contains(&before.custom_playlists[0]));
        assert_eq!(of("p"), (before.playlist_tracks, local));
        let (tracks, links) = of(&copy.id);
        assert_eq!(tracks.len(), 3);
        let expected: Vec<_> = incoming
            .into_iter()
            .map(|link| PlaylistSongLink {
                playlist_id: copy.id.clone(),
                ..link
            })
            .collect();
        assert_eq!(links, expected);
    }
}

#[tokio::test]
async fn keep_local_picks_a_free_id_when_the_file_holds_its_own_conflict_copy() {
    let import = async |service: &TransferService, data| {
        let keep = MergePolicy::MergeKeepLocal;
        service
            .import_data(data, keep, false, "import", true)
            .await
            .unwrap()
    };
    // A device that kept both versions exports p and its conflict copy.
    let (_dir, _db, other) = service_with(songs(vec![pair("p", A, B)])).await;
    import(&other, songs(vec![pair("p", A, C)])).await;
    let file = other.snapshot().await.unwrap();
    assert_eq!(file.custom_playlists.len(), 2);

    // Here p differs again, so that it gets a copy too.
    let (_dir, _db, service) = service_with(songs(vec![])).await;
    let before = service.snapshot().await.unwrap();
    import(&service, file.clone()).await;
    let after = service.snapshot().await.unwrap();
    assert_eq!(after.custom_playlists.len(), 3);
    assert!(after.custom_playlists.contains(&before.custom_playlists[0]));
    let mut links: Vec<_> = after
        .playlist_links
        .iter()
        .map(|l| l.second_track_id.clone())
        .collect();
    links.sort();
    assert_eq!(links, ["b", "c"], "both versions arrive");
    // The same file again changes nothing.
    import(&service, file).await;
    assert_eq!(service.snapshot().await.unwrap(), after);
}

#[tokio::test]
async fn keep_local_keeps_identity_when_validated_pairs_match() {
    let (_dir, _db, service) = service_with(songs(vec![pair("p", A, B), pair("p", B, C)])).await;
    let before = service.snapshot().await.unwrap();
    let uri_b = (SourceType::Spotify, "spotify:track:b");
    let summary = service
        .import_data(
            songs(vec![pair("p", B, C), pair("p", A, uri_b), pair("p", C, C)]),
            MergePolicy::MergeKeepLocal,
            false,
            "import",
            true,
        )
        .await
        .unwrap();
    assert_eq!(summary.playlists_added, 0);
    assert_eq!(service.snapshot().await.unwrap(), before);
}

#[tokio::test]
async fn invalid_pairs_warn() {
    let (_dir, _db, service) = service_with(AnyPlayerStateData::default()).await;
    let raw = config(
        r#"[{"playlist":{"id":"p","name":"Incoming","created_at":1,"updated_at":2,"track_count":3,"playlist_type":"standard"},
        "tracks":[{"id":1,"playlist_id":"p","track_source":"plex","track_id":"a","position":0,"added_at":1,"title":"A","artist":"X"},
                  {"id":2,"playlist_id":"p","track_source":"spotify","track_id":"spotify:track:b","position":1,"added_at":1,"title":"B","artist":"X"},
                  {"id":3,"playlist_id":"p","track_source":"spotify","track_id":"c","position":2,"added_at":1,"title":"C","artist":"X"}],
        "pairs":[{"first_source":"plex","first_track_id":"a","second_source":"spotify","second_track_id":"c"},
                 {"first_source":"plex","first_track_id":"a","second_source":"spotify","second_track_id":"spotify:track:b"},
                 {"first_source":"plex","first_track_id":"a","second_source":"spotify","second_track_id":"b"},
                 {"first_source":"spotify","first_track_id":"b","second_source":"plex","second_track_id":"a"},
                 {"first_source":"spotify","first_track_id":"c","second_source":"spotify","second_track_id":"c"},
                 {"first_source":"tidal","first_track_id":"a","second_source":"plex","second_track_id":"b"}]}]"#,
    );
    let summary = service
        .import_config(&raw, MergePolicy::ReplaceAll, false)
        .await
        .unwrap();
    let invalid = "Skipped invalid song pair in playlist 'Incoming'";
    assert_eq!(
        summary.warnings,
        [
            invalid,
            invalid,
            invalid,
            "Unknown source in song pair; skipped"
        ]
    );
    let data = service.snapshot().await.unwrap();
    assert_eq!(data.playlist_links, [pair("p", A, B)]);
    assert_eq!(data.playlist_tracks[1].track_id, "spotify:track:b");
}

#[tokio::test]
async fn state_file_with_unknown_sources_imports_the_other_pairs() {
    let custom = (SourceType::Custom, "x");
    let mut data = songs(vec![
        pair("p", A, B),
        pair("p", C, C),
        pair("p", custom, A),
        pair("p", C, custom),
    ]);
    data.connections.insert(
        SourceType::Spotify,
        ExportedConnection {
            source: SourceType::Spotify,
            server_url: None,
            username: None,
            token: Some("raw".into()),
            api_key: None,
            spotify_connected: None,
            spotify_premium: None,
        },
    );
    let signed = AnyPlayerStateEnvelope::new(
        "2026-01-01T00:00:00Z".into(),
        SourceAppInfo {
            platform: "android".into(),
            app_version: "test".into(),
        },
        data,
    );
    // A newer version signed its file with a source this version does not know.
    let hash = &signed.integrity.sha256;
    let unsigned = signed
        .to_json()
        .replace(hash, "")
        .replace(r#"Source":"custom""#, r#"Source":"tidal""#);
    let hash = ap_model::text::sha256_hex(&unsigned);
    let raw = unsigned.replace(r#""sha256":"""#, &format!(r#""sha256":"{hash}""#));

    let (_dir, _db, service) = service_with(AnyPlayerStateData::default()).await;
    let summary = service
        .import_state(&raw, MergePolicy::ReplaceAll, Some("pass"), false)
        .await
        .unwrap();
    assert_eq!(
        summary.warnings,
        [
            "Skipped invalid song pair in playlist 'local'",
            "Unknown source in song pair; skipped",
            "Unknown source in song pair; skipped",
            "Spotify raw access token ignored by policy",
        ]
    );
    let links = service.snapshot().await.unwrap().playlist_links;
    assert_eq!(links, [pair("p", A, B)]);
}

#[test]
fn pair_of_a_playlist_outside_the_file_fails_the_import() {
    let existing = songs(vec![]);
    let incoming = AnyPlayerStateData {
        playlist_links: vec![pair("p", A, B)],
        ..Default::default()
    };
    let error = plan_playlist_import(
        incoming,
        &existing,
        MergePolicy::MergePreferImport,
        "import",
        true,
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Malformed reference: song pair points to missing playlist p"
    );
}

#[tokio::test]
async fn empty_pairs_are_not_written() {
    let (_dir, _db, service) = service_with(songs(vec![])).await;
    let entries = service.export_playlists_json().await.unwrap().to_string();
    assert!(!entries.contains("pairs"));
    let state = service
        .export_state(ExportMode::Portable, None, None, "test")
        .await
        .unwrap();
    assert!(!state.contains("playlistLinks"));
}

#[tokio::test]
async fn replace_all_import_replaces_pairs() {
    let (_dir, _db, service) = service_with(songs(vec![pair("p", A, B)])).await;
    for links in [vec![pair("p", B, C)], vec![]] {
        service
            .import_state(
                &envelope(songs(links.clone())),
                MergePolicy::ReplaceAll,
                None,
                false,
            )
            .await
            .unwrap();
        assert_eq!(service.snapshot().await.unwrap().playlist_links, links);
    }
}

#[tokio::test]
async fn import_without_pairs_does_not_leave_a_hidden_pair() {
    let (_dir, db, service) = service_with(songs(vec![pair("p", A, B)])).await;
    let mut only_a = songs(vec![]);
    only_a.playlist_tracks.truncate(1);
    service
        .import_data(
            only_a,
            MergePolicy::MergePreferImport,
            false,
            "import",
            true,
        )
        .await
        .unwrap();
    let catalog = ap_library::CatalogRepository::new(db.clone(), vec![])
        .await
        .unwrap();
    let playlists = ap_library::PlaylistRepository::new(db, catalog)
        .await
        .unwrap();
    playlists
        .add_tracks("p", vec![track(B.1, B.0)])
        .await
        .unwrap();
    let selection = playlists.playback_selection("p", None).await.unwrap();
    assert_eq!(selection.tracks.len(), 2);
    assert!(selection.links.is_empty());
}

#[tokio::test]
async fn imported_spotify_uri_matches_its_normalized_pair() {
    let uri_b = (SourceType::Spotify, "spotify:track:b");
    let mut data = songs(vec![pair("p", uri_b, A)]);
    data.playlist_tracks[1].track_id = uri_b.1.into();
    let (_dir, db, service) = service_with(data).await;
    let stored = service.snapshot().await.unwrap();
    assert_eq!(stored.playlist_links, [pair("p", B, A)]);
    assert_eq!(stored.playlist_tracks[1].track_id, uri_b.1);
    let catalog = ap_library::CatalogRepository::new(db.clone(), vec![])
        .await
        .unwrap();
    let playlists = ap_library::PlaylistRepository::new(db, catalog)
        .await
        .unwrap();
    let selection = playlists.playback_selection("p", None).await.unwrap();
    let ids: Vec<_> = selection.tracks.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, [uri_b.1, "a", "c"]);
    assert_eq!(selection.links, [0].into());
}

#[tokio::test]
async fn missing_pairs_are_copied_into_matching_playlists() {
    let (mut remote, mut local) = (songs(vec![pair("p", A, B)]), songs(vec![]));
    for (id, remote_link, local_link) in [
        ("kept", pair("kept", A, B), Some(pair("kept", B, C))),
        ("remote-only", pair("remote-only", A, B), None),
    ] {
        let playlist = p(id, id, PlaylistType::Standard);
        remote.custom_playlists.push(playlist.clone());
        remote.playlist_links.push(remote_link);
        if let Some(link) = local_link {
            local.custom_playlists.push(playlist);
            local.playlist_links.push(link);
        }
    }
    local.custom_playlists[0].name = "edited".into();
    local.custom_playlists[0].updated_at = "2024-01-01T00:00:00.5Z".into();
    let (_dir, _db, server) = service_with(remote).await;
    let payload = server.export_playlists_json().await.unwrap();

    let (_dir, db, service) = service_with(local).await;
    let mut expected = service.snapshot().await.unwrap();
    expected.playlist_links.push(pair("p", A, B));
    db.call(move |c| {
        import_missing_pairs_conn(c, &payload)
            .map_err(|e| ap_store::StoreError::Invalid(e.to_string()))
    })
    .await
    .unwrap();
    let mut actual = service.snapshot().await.unwrap();
    for data in [&mut actual, &mut expected] {
        data.playlist_links
            .sort_by(|a, b| a.playlist_id.cmp(&b.playlist_id));
    }
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn restore_adds_each_compatible_pair_without_displacing_local_pairs() {
    let (_dir, db, service) = service_with(songs(vec![pair("p", B, C)])).await;
    let mut expected = service.snapshot().await.unwrap();
    expected.playlist_links.push(pair("p", A, B));
    expected
        .playlist_links
        .sort_by(|a, b| a.first_track_id.cmp(&b.first_track_id));
    // a→c competes for c, and c→a would close the chain after a→b is copied.
    let payload = ap_model::json::JsonElement::parse(
        r#"[{"playlist":{"id":"p"},"pairs":[
          {"first_source":"plex","first_track_id":"c","second_source":"plex","second_track_id":"a"},
          {"first_source":"plex","first_track_id":"a","second_source":"plex","second_track_id":"c"},
          {"first_source":"plex","first_track_id":"a","second_source":"spotify","second_track_id":"b"}
        ]}]"#,
    ).unwrap();
    db.call(move |c| {
        import_missing_pairs_conn(c, &payload)
            .map_err(|e| ap_store::StoreError::Invalid(e.to_string()))
    })
    .await
    .unwrap();
    let mut actual = service.snapshot().await.unwrap();
    actual
        .playlist_links
        .sort_by(|a, b| a.first_track_id.cmp(&b.first_track_id));
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn restore_skips_malformed_entries_and_pairs() {
    let (_dir, db, service) = service_with(songs(vec![])).await;
    // Only the id and the pairs are read: the other fields of `p` are missing.
    let payload = ap_model::JsonElement::parse(
        r#"[
          null,
          {"pairs":[]},
          {"playlist":{"id":"other"},"pairs":"broken"},
          {"playlist":{"id":"p"},"pairs":[
            "broken",
            {"first_source":"plex","first_track_id":"a"},
            {"first_source":"tidal","first_track_id":"a","second_source":"plex","second_track_id":"c"},
            {"first_source":"plex","first_track_id":"a","second_source":"spotify","second_track_id":"b"}
          ]}
        ]"#,
    )
    .unwrap();
    db.call(move |c| {
        import_missing_pairs_conn(c, &payload)
            .map_err(|e| ap_store::StoreError::Invalid(e.to_string()))
    })
    .await
    .unwrap();
    assert_eq!(
        service.snapshot().await.unwrap().playlist_links,
        [pair("p", A, B)]
    );
}

/// Runs the pair restore on a local playlist `p` with the songs A and B but without C.
async fn restore_without_c(
    kind: PlaylistType,
    pairs: Vec<PlaylistSongLink>,
) -> (tempfile::TempDir, ap_store::Db, TransferService) {
    let (_dir, _db, server) = service_with(songs(pairs)).await;
    let payload = server.export_playlists_json().await.unwrap();
    let mut local = songs(vec![]);
    local.custom_playlists[0].playlist_type = kind;
    local.playlist_tracks.truncate(2);
    if kind == PlaylistType::Union {
        local.playlist_tracks.clear();
    }
    let (dir, db, service) = service_with(local).await;
    db.call(move |c| {
        if kind == PlaylistType::Union {
            let cached = [track(A.1, A.0), track(B.1, B.0)];
            ap_store::catalog::replace_tracks(
                c,
                &ap_store::catalog::union_owner_key("p"),
                &cached,
                1,
            )?;
        }
        import_missing_pairs_conn(c, &payload)
            .map_err(|e| ap_store::StoreError::Invalid(e.to_string()))
    })
    .await
    .unwrap();
    (dir, db, service)
}

#[tokio::test]
async fn restore_skips_pairs_of_a_song_removed_from_an_own_playlist() {
    let (_dir, db, service) =
        restore_without_c(PlaylistType::Standard, vec![pair("p", A, C)]).await;
    let none = [] as [PlaylistSongLink; 0];
    assert_eq!(service.snapshot().await.unwrap().playlist_links, none);

    db.call(|c| ap_store::playlists::add_tracks(c, "p", &[track(C.1, C.0)]))
        .await
        .unwrap();
    assert_eq!(service.snapshot().await.unwrap().playlist_links, none);
}

#[tokio::test]
async fn restore_ignores_a_pair_with_a_missing_song_that_conflicts_with_a_valid_one() {
    // The pair with the missing song comes first in link order and would take the place.
    let (_dir, db, service) = service_with(songs(vec![])).await;
    db.call(|c| {
        c.execute("DELETE FROM playlist_tracks WHERE track_id = 'a'", [])?;
        let payload = ap_model::JsonElement::parse(
            r#"[{"playlist":{"id":"p"},"pairs":[
              {"first_source":"plex","first_track_id":"a","second_source":"plex","second_track_id":"c"},
              {"first_source":"spotify","first_track_id":"b","second_source":"plex","second_track_id":"c"}
            ]}]"#,
        )
        .unwrap();
        import_missing_pairs_conn(c, &payload)
            .map_err(|e| ap_store::StoreError::Invalid(e.to_string()))
    })
    .await
    .unwrap();
    assert_eq!(
        service.snapshot().await.unwrap().playlist_links,
        [pair("p", B, C)]
    );
}

#[tokio::test]
async fn restore_keeps_the_part_of_a_chain_that_is_still_in_an_own_playlist() {
    let (_dir, _db, service) = restore_without_c(
        PlaylistType::Standard,
        vec![pair("p", A, B), pair("p", B, C)],
    )
    .await;
    assert_eq!(
        service.snapshot().await.unwrap().playlist_links,
        [pair("p", A, B)]
    );
}

#[tokio::test]
async fn restore_keeps_hidden_pairs_of_a_combined_playlist() {
    let (_dir, _db, service) = restore_without_c(PlaylistType::Union, vec![pair("p", A, C)]).await;
    assert_eq!(
        service.snapshot().await.unwrap().playlist_links,
        [pair("p", A, C)]
    );
}

/// Every address that a file or the sync server can receive, with a token as older versions and
/// Android wrote it.
fn data_with_tokens() -> AnyPlayerStateData {
    let mut data = sample();
    let url = |path: &str| {
        Some(format!(
            "http://me:FAKE-TOKEN@plex/{path}?X-Plex-Token=FAKE-TOKEN&w=1"
        ))
    };
    data.custom_playlists[0].image_url = url("cover");
    data.playlist_tracks[0].image_url = Some(
        "http://plex/photo?url=%2Fthumb%3FX-Plex-Token%3DFAKE-TOKEN&api_key=FAKE-TOKEN".into(),
    );
    data.playlist_tracks[0].url = url("song");
    data
}
#[tokio::test]
async fn no_export_contains_a_token() {
    let (_dir, db) = database().await;
    let connections = Arc::new(Connections::default());
    let service = TransferService::new(db.clone(), connections.clone());
    let mut plex = StoredConnection::new(SourceType::Plex);
    plex.server_url = Some("https://me:FAKE-TOKEN@plex:1/base?X-Plex-Token=FAKE-TOKEN".into());
    plex.token = Some("CONNECTION-TOKEN".into());
    connections.put(plex.clone()).await.unwrap();
    service
        .import_data(
            data_with_tokens(),
            MergePolicy::ReplaceAll,
            false,
            "import",
            true,
        )
        .await
        .unwrap();
    // Rows of a version that stored the addresses as they came.
    db.call(|c| {
        Ok(c.execute_batch(
            "UPDATE playlist_tracks SET url='http://plex/a?X-Plex-Token=FAKE-TOKEN',
                                        image_url='http://plex/b?api_key=FAKE-TOKEN';
             UPDATE custom_playlists SET image_url='http://plex/c?x-emby-token=FAKE-TOKEN';",
        )?)
    })
    .await
    .unwrap();
    let mut song = ap_model::Track::new("song", "Song", "Artist", SourceType::Plex);
    song.url = Some("http://plex/a?X-Plex-Token=FAKE-TOKEN".into());
    song.image_url = Some("http://plex/b?X-Plex-Token=FAKE-TOKEN&w=1".into());
    let playback = PlaybackStatus {
        state: PlaybackStateType::Paused,
        shuffle: true,
        repeat_mode: RepeatMode::Off,
        volume: 50,
        current_track: Some(song.clone()),
        position: 0,
        duration: 0,
        queue: vec![song.clone()],
        ordered_queue: vec![song],
        error_message: None,
    };
    let export = |mode, pass| service.export_state(mode, pass, Some(playback.clone()), "test");
    let portable = export(ExportMode::Portable, None).await.unwrap();
    let private = export(ExportMode::Private, Some("pass")).await.unwrap();
    let private = decode_state_file(&private, Some("pass")).unwrap().0.data;
    assert_eq!(
        private.connections[&SourceType::Plex].server_url,
        plex.server_url,
        "the encrypted file restores the connection"
    );
    let private = AnyPlayerStateData {
        connections: indexmap::IndexMap::new(),
        ..private
    };
    for (name, output) in [
        ("portable state", portable),
        ("private state", serde_json::to_string(&private).unwrap()),
        ("config", service.export_config().await.unwrap()),
        (
            "playlist sync",
            service.export_playlists_json().await.unwrap().to_string(),
        ),
        (
            "provider sync",
            service
                .export_provider_config_json()
                .await
                .unwrap()
                .to_string(),
        ),
    ] {
        assert!(!output.contains("TOKEN"), "{name}: {output}");
        assert!(output.contains("plex"), "{name}: {output}");
    }
}
#[tokio::test]
async fn received_server_address_without_credentials_keeps_the_working_one() {
    let (_dir, db) = database().await;
    let connections = Arc::new(Connections::default());
    let service = TransferService::new(db, connections.clone());
    let mut plex = StoredConnection::new(SourceType::Plex);
    plex.server_url = Some("https://me:pw@plex/base".into());
    connections.put(plex).await.unwrap();
    let url = || {
        connections.0.lock().unwrap()[&SourceType::Plex]
            .server_url
            .clone()
            .unwrap()
    };
    let own = service.export_config().await.unwrap();
    service
        .import_config(&own, MergePolicy::MergeKeepLocal, false)
        .await
        .unwrap();
    let own = service
        .export_state(ExportMode::Portable, None, None, "test")
        .await
        .unwrap();
    service
        .import_state(&own, MergePolicy::MergeKeepLocal, None, false)
        .await
        .unwrap();
    assert_eq!(url(), "https://me:pw@plex/base");
    let moved = r#"{"export_version":1,"provider_configs":{"plex":{"base_url":"https://x:y@other"}},"custom_playlists":[]}"#;
    service
        .import_config(moved, MergePolicy::MergeKeepLocal, false)
        .await
        .unwrap();
    assert_eq!(url(), "https://other");
}
#[tokio::test]
async fn exports_leave_out_addresses_that_need_a_credential_and_imports_keep_them() {
    let (_dir, db) = database().await;
    let service = TransferService::new(db.clone(), Arc::new(Connections::default()));
    let mut data = sample();
    data.playlist_tracks[0].url = Some("http://files/a.mp3?token=FAKE-TOKEN".into());
    data.playlist_tracks[0].image_url = Some("http://files/a.jpg?token=FAKE-TOKEN".into());
    let stored = data.playlist_tracks[0].clone();
    service
        .import_data(data, MergePolicy::ReplaceAll, false, "import", true)
        .await
        .unwrap();
    let mut song = ap_model::Track::new("song", "Song", "Artist", SourceType::Plex);
    song.url.clone_from(&stored.url);
    song.image_url = Some("http://plex/a.jpg?foo=FAKE-TOKEN&w=1".into());
    let playback = PlaybackStatus {
        state: PlaybackStateType::Paused,
        shuffle: false,
        repeat_mode: RepeatMode::Off,
        volume: 50,
        current_track: Some(song.clone()),
        position: 0,
        duration: 0,
        queue: vec![song.clone()],
        ordered_queue: vec![song],
        error_message: None,
    };
    let state = service
        .export_state(ExportMode::Portable, None, Some(playback), "test")
        .await
        .unwrap();
    let config = service.export_config().await.unwrap();
    for file in [&state, &config] {
        assert!(!file.contains("FAKE-TOKEN"), "{file}");
    }
    assert!(state.contains("http://plex/a.jpg?w=1"));
    // The addresses go on working here, also when the files come back.
    let state = service.import_state(&state, MergePolicy::ReplaceAll, None, false);
    state.await.unwrap();
    let config = service.import_config(&config, MergePolicy::ReplaceAll, false);
    config.await.unwrap();
    let tracks = service.snapshot().await.unwrap().playlist_tracks;
    let track = tracks
        .iter()
        .find(|t| t.track_id == stored.track_id)
        .unwrap();
    assert_eq!(
        (&track.url, &track.image_url),
        (&stored.url, &stored.image_url)
    );
}
#[tokio::test]
async fn no_export_contains_a_password_in_an_unusual_spelling() {
    let (_dir, db) = database().await;
    let connections = Arc::new(Connections::default());
    let service = TransferService::new(db, connections.clone());
    let odd = |path: &str| Some(format!("http:\\\\me:FAKE-TOKEN@plex\\{path}"));
    for (server, exported) in [
        (odd("base").unwrap(), true),
        ("me:FAKE-TOKEN@plex:1/base".into(), false),
    ] {
        let mut plex = StoredConnection::new(SourceType::Plex);
        plex.server_url = Some(server);
        connections.put(plex).await.unwrap();
        let mut data = sample();
        data.custom_playlists[0].image_url = odd("cover");
        data.playlist_tracks[0].url = Some("rtsp://me:FAKE-TOKEN@cam/a".into());
        data.playlist_tracks[0].image_url = Some("me:FAKE-TOKEN@plex/a.jpg".into());
        service
            .import_data(data, MergePolicy::ReplaceAll, false, "import", true)
            .await
            .unwrap();
        let mut song = ap_model::Track::new("song", "Song", "Artist", SourceType::Plex);
        song.url = odd("song");
        song.image_url = odd("art");
        let playback = PlaybackStatus {
            state: PlaybackStateType::Paused,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            volume: 50,
            current_track: Some(song.clone()),
            position: 0,
            duration: 0,
            queue: vec![song.clone()],
            ordered_queue: vec![song],
            error_message: None,
        };
        let state = service
            .export_state(ExportMode::Portable, None, Some(playback), "test")
            .await
            .unwrap();
        let config = service.export_config().await.unwrap();
        let providers = service.export_provider_config_json().await.unwrap();
        for output in [&state, &config, &providers.to_string()] {
            assert!(!output.contains("FAKE-TOKEN"), "{output}");
        }
        assert_eq!(providers.to_string().contains("http://plex/base"), exported);
        assert!(state.contains("http://plex/art"), "{state}");
    }
}
#[tokio::test]
async fn a_picture_that_comes_back_as_it_was_sent_keeps_its_address() {
    let (_dir, db) = database().await;
    let service = TransferService::new(db, Arc::new(Connections::default()));
    for (known, received, kept) in [
        (
            "http://me:pw@h/a.jpg?w=1&foo=1",
            Some("http://h/a.jpg?w=1"),
            true,
        ),
        ("http://h/a.jpg?token=FAKE-TOKEN", None, true),
        ("http://h/a.jpg?foo=1", Some("http://h/b.jpg"), false),
        ("http://h/a.jpg?foo=1", None, false),
    ] {
        let import = async |url: Option<&str>| {
            let mut data = sample();
            data.custom_playlists[0].image_url = url.map(str::to_owned);
            let import = service.import_data(data, MergePolicy::ReplaceAll, false, "import", true);
            import.await.unwrap();
            let stored = service.snapshot().await.unwrap().custom_playlists;
            stored[0].image_url.clone()
        };
        let stored = import(Some(known)).await;
        let expected = if kept {
            stored
        } else {
            received.map(str::to_owned)
        };
        assert_eq!(import(received).await, expected, "{known}, {received:?}");
    }
}

/// The addresses of two copies of a song after another device has changed the playlist. `before` and
/// `after` name the copies; `sent` is what that device has of them.
#[tokio::test]
async fn copies_of_a_song_in_a_playlist_keep_their_own_addresses() {
    let full = |copy: &str| {
        (
            Some(format!("http://home/{copy}.mp3?static=true&proxy=LOCAL")),
            (!copy.starts_with('-')).then(|| format!("http://home/{copy}.jpg?w=1&proxy=LOCAL")),
        )
    };
    for connected in [false, true] {
        for policy in [MergePolicy::ReplaceAll, MergePolicy::MergePreferImport] {
            let (_dir, db) = database().await;
            let connections = Arc::new(Connections::default());
            if connected {
                let mut server = StoredConnection::new(SourceType::Plex);
                server.server_url = Some("http://home".into());
                connections.put(server).await.unwrap();
            }
            let service = TransferService::new(db.clone(), connections);
            // Another playlist holds the same song, and has nothing to do with it.
            let import = async |rows: Vec<(Option<String>, Option<String>)>, policy| {
                let mut data = sample();
                data.custom_playlists
                    .push(p("other", "other", PlaylistType::Standard));
                let mut other = t("other", "other");
                (other.url, other.image_url) = full("other");
                data.playlist_tracks = vec![other];
                for (i, (url, image_url)) in rows.into_iter().enumerate() {
                    let mut row = t(&format!("row{i}"), "p");
                    row.position = i32::try_from(i).unwrap();
                    (row.url, row.image_url) = (url, image_url);
                    data.playlist_tracks.push(row);
                }
                let import = service.import_data(data, policy, false, "import", true);
                import.await.unwrap();
                let rows = service.snapshot().await.unwrap().playlist_tracks;
                let rows = rows.into_iter().filter(|row| row.playlist_id == "p");
                rows.map(|row| (row.url, row.image_url)).collect::<Vec<_>>()
            };
            for (before, after) in [
                (&["one", "two"][..], &["two"][..]),
                (&["one", "two"], &["one"]),
                (&["one", "two"], &["two", "one"]),
                (&["one", "two", "three"], &["three", "one"]),
                (&["one", "two"], &["one", "two"]),
                (&["-", "two"], &["two", "-"]),
                (&["-", "two"], &["-", "two"]),
                (&["one", "-"], &["one", "-"]),
            ] {
                let case = format!("{connected} {policy:?} {before:?} {after:?}");
                db.call(|c| Ok(c.execute_batch("DELETE FROM custom_playlists")?))
                    .await
                    .unwrap();
                let rows = |copies: &[&str]| copies.iter().map(|copy| full(copy)).collect();
                let stored: Vec<_> = import(rows(before), MergePolicy::ReplaceAll).await;
                assert_eq!(stored, rows(before), "{case}");
                let shared: Vec<_> = rows(after)
                    .into_iter()
                    .map(|(url, image): (Option<String>, Option<String>)| {
                        let share = |url: String| {
                            let url = ap_model::credentials::shareable_url(&url, true);
                            url.unwrap().into_owned()
                        };
                        (url.map(share), image.map(share))
                    })
                    .collect();
                // The same playlist again changes nothing.
                for _ in 0..2 {
                    assert_eq!(import(shared.clone(), policy).await, rows(after), "{case}");
                }
            }
            // Pictures that are left out or unknown do not tell the copies apart.
            let (one, two) = (full("one"), full("two"));
            let new = "http://home/new.jpg?w=1";
            let shared = "http://home/two.jpg?w=1";
            for (received, expected) in [
                ([None, None], [one.1.clone(), two.1.clone()]),
                (
                    [Some("http://elsewhere/x.jpg"); 2],
                    [one.1.clone(), two.1.clone()],
                ),
                // The one that is left over belongs to the other copy.
                (
                    [Some(shared), Some(new)],
                    [
                        two.1.clone(),
                        if connected {
                            Some(new.to_owned())
                        } else {
                            one.1.clone()
                        },
                    ],
                ),
            ] {
                import(vec![one.clone(), two.clone()], MergePolicy::ReplaceAll).await;
                let rows = received.map(|image| (None, image.map(str::to_owned)));
                let images = import(rows.to_vec(), policy).await.into_iter();
                let images: Vec<_> = images.map(|(_, image)| image).collect();
                assert_eq!(images, expected, "{connected} {received:?}");
            }
        }
    }
}
