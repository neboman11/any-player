use ap_model::{SourceType, wire::Play};
use ap_store::{Db, play_outbox};

#[tokio::test]
async fn crash_recovery_finalizes_only_the_last_saved_listen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plays.db");
    let db = Db::open(&path).await.unwrap();
    let play = Play {
        id: "0e8c536d-0874-4ff1-8783-e912008e6601".into(),
        source: SourceType::Plex,
        track_id: "song".into(),
        title: "Title".into(),
        artist: "Artist".into(),
        album: None,
        duration_ms: Some(180_000),
        image_url: None,
        started_at: "2026-12-26T10:00:00Z".into(),
        ended_at: "2026-12-26T10:00:30Z".into(),
        utc_offset_minutes: -360,
        listened_ms: 30_000,
    };
    let checkpoint = play.clone();
    db.call(move |c| play_outbox::save(c, &checkpoint, false))
        .await
        .unwrap();
    assert_eq!(db.read(play_outbox::batch).await.unwrap(), [] as [Play; 0]);
    drop(db);

    let db = Db::open(path).await.unwrap();
    db.call(|c| play_outbox::recover(c)).await.unwrap();
    assert_eq!(db.read(play_outbox::batch).await.unwrap(), vec![play]);
}
