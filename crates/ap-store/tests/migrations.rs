mod common;

use std::path::Path;

use ap_model::{PlaylistType, SourceType};
use ap_store::migrations::SCHEMA_VERSION;
use ap_store::rusqlite::{Connection, params};
use ap_store::{Db, StoreError, playlists, queue};
use common::{LegacySchema, TestEnv, dump, track, write_legacy_db};

const NEW_TABLES: [&str; 14] = [
    "sync_playlist_answer",
    "playlist_song_links",
    "sync_pairs_restored",
    "play_outbox",
    "settings",
    "queue_entries",
    "queue_meta",
    "cached_playlists",
    "cached_track_owners",
    "cached_tracks",
    "sync_base",
    "sync_version",
    "dj_passage_state",
    "track_gain",
];

/// Undoes the migrations after version 3 on a file written by this build.
const DOWNGRADE_TO_V3: &str = "
    DROP TABLE sync_playlist_answer;
    ALTER TABLE sync_base DROP COLUMN had_pairs;
    DROP TABLE playlist_song_links;
    DROP TABLE sync_pairs_restored;
    ALTER TABLE queue_entries DROP COLUMN linked_to_next;
    PRAGMA user_version = 3;";

fn pragma_i64(db: &Path, pragma: &str) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(&format!("PRAGMA {pragma}"), [], |r| r.get(0))
        .unwrap()
}

fn table_names(db: &Path) -> Vec<String> {
    Connection::open(db)
        .unwrap()
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn count(db: &Db, sql: &'static str) -> impl Future<Output = i64> {
    let db = db.clone();
    async move {
        db.read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn migrating_version_two_preserves_settings_and_adds_an_empty_outbox() {
    let env = TestEnv::new();
    let path = env.paths.db_path();
    drop(env.db().await);
    let old = Connection::open(&path).unwrap();
    old.execute_batch(DOWNGRADE_TO_V3).unwrap();
    old.execute_batch(
        "DROP TABLE IF EXISTS play_outbox;
         INSERT INTO settings VALUES ('sentinel', '42');
         PRAGMA user_version=2;",
    )
    .unwrap();
    drop(old);

    let db = Db::open(&path).await.unwrap();
    assert_eq!(pragma_i64(&path, "user_version"), SCHEMA_VERSION);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM play_outbox").await, 0);
    assert_eq!(
        count(&db, "SELECT value + 0 FROM settings WHERE key = 'sentinel'").await,
        42
    );
}

#[tokio::test]
async fn migration_five_knows_whether_the_agreed_playlists_had_pairs() {
    for paired in [false, true] {
        let env = TestEnv::new();
        let path = env.paths.db_path();
        drop(env.db().await);
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "DROP TABLE sync_playlist_answer;
             ALTER TABLE sync_base DROP COLUMN had_pairs;
             INSERT INTO sync_base VALUES ('playlists', 't', 'r', 'l'), ('settings', 't', 'r', 'l');
             INSERT INTO custom_playlists (id, name, created_at, updated_at) VALUES ('p', 'P', 1, 1);
             PRAGMA user_version = 4;",
        )
        .unwrap();
        if paired {
            old.execute_batch(
                "INSERT INTO playlist_song_links VALUES ('p', 'plex', 'a', 'plex', 'b')",
            )
            .unwrap();
        }
        drop(old);
        let db = Db::open(&path).await.unwrap();
        let had_pairs = db
            .read(|c| ap_store::sync_state::playlists_base_had_pairs(c, "t"))
            .await
            .unwrap();
        assert_eq!(had_pairs, paired);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM sync_base").await, 2);
    }
}

#[tokio::test]
async fn migrates_v3_to_v4_keeping_queue_and_playlists() {
    let env = TestEnv::new();
    let path = env.paths.db_path();
    drop(env.db().await);
    let old = Connection::open(&path).unwrap();
    old.execute_batch(DOWNGRADE_TO_V3).unwrap();
    old.execute_batch(
        "INSERT INTO custom_playlists (id, name, created_at, updated_at, track_count, playlist_type)
             VALUES ('own', 'Own', 1, 2, 2, 'standard'), ('mix', 'Mix', 3, 4, 2, 'union');
         INSERT INTO playlist_tracks (playlist_id, track_source, track_id, position, added_at, title, artist, wire_id)
             VALUES ('own', 'plex', 'a', 0, 5, 'A', 'Artist', 'row-a'), ('own', 'spotify', 'b', 1, 6, 'B', 'Artist', NULL);
         INSERT INTO union_playlist_sources (union_playlist_id, source_type, source_playlist_id, position, added_at)
             VALUES ('mix', 'custom', 'own', 0, 7);",
    )
    .unwrap();
    for (uid, id) in [(4, "a"), (9, "b")] {
        let json = ap_store::persisted_track_json(&track(id, SourceType::Plex)).unwrap();
        old.execute(
            "INSERT INTO queue_entries (uid, seq, track_json) VALUES (?1, ?1, ?2)",
            params![uid, json],
        )
        .unwrap();
    }
    old.execute(
        "INSERT INTO queue_meta (id, order_uids, cursor_uid, content_version) VALUES (0, '9,4', 4, 11)",
        [],
    )
    .unwrap();
    drop(old);
    let before = dump(&path);

    let db = Db::open(&path).await.unwrap();
    assert_eq!(pragma_i64(&path, "user_version"), SCHEMA_VERSION);
    let expected: Vec<String> = before
        .into_iter()
        .map(|row| {
            if row.starts_with("queue_entries:") {
                format!("{row} | Integer(0)")
            } else {
                row
            }
        })
        .collect();
    assert_eq!(dump(&path), expected);
    let restored = db.read(queue::load).await.unwrap();
    assert_eq!(restored.current().unwrap().track.id, "a");
    assert_eq!(&*restored.order, &[1, 0]);
    assert!(restored.entries.iter().all(|e| !e.linked_to_next));
}

#[tokio::test]
async fn fresh_empty_db_gets_full_v1_schema() {
    let env = TestEnv::new();
    let db = env.db().await;
    let path = env.paths.db_path();
    assert_eq!(pragma_i64(&path, "user_version"), SCHEMA_VERSION);
    let tables = table_names(&path);
    for t in NEW_TABLES.iter().chain(&[
        "custom_playlists",
        "provider_playlist_preferences",
        "playlist_tracks",
        "union_playlist_sources",
        "column_preferences",
    ]) {
        assert!(tables.iter().any(|n| n == t), "missing {t}: {tables:?}");
    }
    let (fk, mode): (i64, String) = db
        .call(|c| {
            Ok((
                c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?,
                c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(fk, 1);
    assert_eq!(mode, "wal");
    assert_eq!(
        db.call(|c| playlists::list_playlists(c)).await.unwrap(),
        [] as [ap_store::playlists::PlaylistRecord; 0]
    );
}

async fn assert_migrated_current_fixture(db: &Db, path: &Path) {
    assert_eq!(pragma_i64(path, "user_version"), SCHEMA_VERSION);
    // Wire metadata columns (migration 1 → 2) exist and are empty for legacy rows.
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM playlist_tracks WHERE wire_id IS NOT NULL OR url IS NOT NULL OR added_at_iso IS NOT NULL"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM union_playlist_sources WHERE wire_id IS NOT NULL OR added_at_iso IS NOT NULL"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM custom_playlists WHERE created_at_iso IS NOT NULL OR updated_at_iso IS NOT NULL"
        )
        .await,
        0
    );
    // Orphans gone.
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id = 'gone'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM union_playlist_sources WHERE union_playlist_id = 'gone'"
        )
        .await,
        0
    );

    let lists = db.read(playlists::list_playlists).await.unwrap();
    let by_id = |id: &str| lists.iter().find(|p| p.id == id).unwrap().clone();
    // STANDARD counters recomputed; the UNION counter is left alone.
    assert_eq!(by_id("road").track_count, 4);
    assert_eq!(by_id("empty").track_count, 0);
    assert_eq!(by_id("dist").track_count, 2);
    assert_eq!(by_id("mix").track_count, 3);
    assert_eq!(by_id("mix").playlist_type, PlaylistType::Union);
    assert!(by_id("dist").is_distinct);
    // Legacy timestamps (epoch seconds) untouched.
    assert_eq!(
        (by_id("road").created_at, by_id("road").updated_at),
        (1_700_000_000, 1_700_000_100)
    );

    // Dense positions; ties broken by row id; duplicates kept.
    let road = db
        .read(|c| playlists::list_tracks(c, "road"))
        .await
        .unwrap();
    assert_eq!(
        road.iter().map(|t| t.position).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert_eq!(road.iter().map(|t| t.id).collect::<Vec<_>>(), [1, 2, 3, 4]);
    assert_eq!(
        road.iter().map(|t| t.track_id.as_str()).collect::<Vec<_>>(),
        ["a", "b", "a", "c"]
    );
    assert_eq!(road[1].track_source, SourceType::Jellyfin);
    let dist = db
        .read(|c| playlists::list_tracks(c, "dist"))
        .await
        .unwrap();
    assert_eq!(
        dist.iter()
            .map(|t| (t.track_id.as_str(), t.position))
            .collect::<Vec<_>>(),
        [("d", 0), ("e", 1)]
    );

    let sources = db
        .read(|c| playlists::list_union_sources(c, "mix"))
        .await
        .unwrap();
    assert_eq!(
        sources
            .iter()
            .map(|s| (s.source_type, s.source_playlist_id.as_str(), s.position))
            .collect::<Vec<_>>(),
        [
            (SourceType::Spotify, "sp1", 0),
            (SourceType::Jellyfin, "jf1", 1),
            (SourceType::Custom, "road", 2)
        ]
    );
    assert!(
        db.read(|c| playlists::provider_playlist_distinct(c, SourceType::Spotify, "sp1"))
            .await
            .unwrap()
    );
    let layout = db.read(playlists::column_layout).await.unwrap();
    assert_eq!(layout.columns, ["title", "artist", "source"]);
    assert_eq!(layout.column_order, [2, 0, 1]);
    assert_eq!(layout.column_widths.get("artist"), Some(&180));

    // Foreign keys are enforced now: deleting a playlist cascades.
    assert!(
        db.call(|c| playlists::delete_playlist(c, "road"))
            .await
            .unwrap()
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id = 'road'"
        )
        .await,
        0
    );
    let fk_err = db
        .call(|c| {
            Ok(c.execute(
                "INSERT INTO playlist_tracks (playlist_id, track_source, track_id, position, added_at, title, artist)
                 VALUES ('nope', 'spotify', 'z', 0, 0, 't', 'a')",
                [],
            )?)
        })
        .await;
    assert!(matches!(fk_err, Err(StoreError::Sqlite(_))), "{fk_err:?}");
    for t in NEW_TABLES {
        assert!(table_names(path).iter().any(|n| n == t), "missing {t}");
    }
}

#[tokio::test]
async fn migrates_generated_legacy_db() {
    let env = TestEnv::new();
    write_legacy_db(&env.paths.db_path(), LegacySchema::Current);
    assert_eq!(pragma_i64(&env.paths.db_path(), "user_version"), 0);
    let db = env.db().await;
    assert_migrated_current_fixture(&db, &env.paths.db_path()).await;
}

#[tokio::test]
async fn migrates_early_legacy_db_missing_columns_and_tables() {
    let env = TestEnv::new();
    write_legacy_db(&env.paths.db_path(), LegacySchema::Early);
    let db = env.db().await;
    let cols: Vec<String> = db
        .read(|c| {
            Ok(
                c.prepare("SELECT name FROM pragma_table_info('custom_playlists')")?
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<_, _>>()?,
            )
        })
        .await
        .unwrap();
    assert!(cols.contains(&"playlist_type".to_owned()) && cols.contains(&"is_distinct".to_owned()));
    let lists = db.read(playlists::list_playlists).await.unwrap();
    assert_eq!(lists.len(), 2);
    assert!(
        lists
            .iter()
            .all(|p| p.playlist_type == PlaylistType::Standard && !p.is_distinct)
    );
    assert_eq!(
        lists.iter().find(|p| p.id == "road").unwrap().track_count,
        4
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id = 'gone'"
        )
        .await,
        0
    );
    // Tables the early schema lacked now exist and work.
    let union = db
        .call(|c| {
            playlists::create_playlist(c, &playlists::NewPlaylist::new("U", PlaylistType::Union))
        })
        .await
        .unwrap();
    db.call(move |c| playlists::add_union_source(c, &union.id, SourceType::Plex, "p1"))
        .await
        .unwrap();
    db.call(|c| playlists::set_provider_playlist_distinct(c, SourceType::Plex, "p1", true))
        .await
        .unwrap();
}

#[tokio::test]
async fn reopening_is_a_no_op() {
    let env = TestEnv::new();
    write_legacy_db(&env.paths.db_path(), LegacySchema::Current);
    drop(env.db().await);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let before = dump(&env.paths.db_path());
    let db = env.db().await;
    assert_eq!(db.read(playlists::list_playlists).await.unwrap().len(), 4);
    drop(db);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(dump(&env.paths.db_path()), before);
}

#[tokio::test]
async fn newer_schema_is_refused_and_untouched() {
    let env = TestEnv::new();
    let path = env.paths.db_path();
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE future (x); PRAGMA user_version = 99;")
        .unwrap();
    let err = Db::open(&path).await.unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::SchemaTooNew {
                found: 99,
                supported: SCHEMA_VERSION
            }
        ),
        "{err:?}"
    );
    assert_eq!(pragma_i64(&path, "user_version"), 99);
}

#[tokio::test]
async fn failed_migration_rolls_back_completely() {
    let env = TestEnv::new();
    let path = env.paths.db_path();
    write_legacy_db(&path, LegacySchema::Current);
    // A pre-existing `settings` table makes step 6 fail after steps 2–5 already ran.
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE settings (k TEXT)")
        .unwrap();
    let before = dump(&path);
    let err = Db::open(&path).await.unwrap_err();
    assert!(
        matches!(err, StoreError::Migration { version: 1, .. }),
        "{err:?}"
    );
    assert_eq!(pragma_i64(&path, "user_version"), 0);
    assert_eq!(
        dump(&path),
        before,
        "a failed step must leave the legacy data untouched"
    );
}
