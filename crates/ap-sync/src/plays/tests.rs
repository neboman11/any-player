use ap_model::{SourceType, wire::Play};
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use serde_json::{Value, json};

use super::*;

fn play(id: &str) -> Play {
    Play {
        id: id.into(),
        source: SourceType::Spotify,
        track_id: "song".into(),
        title: "Song".into(),
        artist: "Artist".into(),
        album: None,
        duration_ms: None,
        image_url: None,
        started_at: "2026-01-01T10:00:00Z".into(),
        ended_at: "2026-01-01T10:00:30Z".into(),
        utc_offset_minutes: 0,
        listened_ms: 30_000,
    }
}

async fn append(db: &Db, id: &'static str) {
    db.call(move |c| play_outbox::save(c, &play(id), true))
        .await
        .unwrap();
}

#[tokio::test]
async fn batches_isolate_rejected_plays_and_keep_newly_finalized_rows() {
    const GOOD: &str = "8a7d95c3-ce89-4d13-8eba-854540ed1a6d";
    const BAD: &str = "3d3bd585-87bb-466c-b941-b0105202d4c9";
    const PROXY: &str = "e7e0db18-d559-4180-aa12-f76ce819ab29";
    const MID_UPLOAD: &str = "23084406-2f8d-4245-8198-66616c164525";

    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("plays.db")).await.unwrap();
    for id in [GOOD, BAD, PROXY] {
        append(&db, id).await;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = SyncTarget::new(
        &format!("http://{}", listener.local_addr().unwrap()),
        "token",
    );
    let server_db = db.clone();
    let router = Router::new().route(
        "/v1/plays",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let db = server_db.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer token");
                assert_eq!(body["client_id"], "desktop-test");
                let plays = body["plays"].as_array().unwrap();
                if plays.len() > 1 {
                    (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({})))
                } else if plays[0]["id"] == BAD {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": {"code": "bad_request"}})),
                    )
                } else if plays[0]["id"] == PROXY {
                    (StatusCode::BAD_REQUEST, Json(json!({"unexpected": true})))
                } else {
                    assert_eq!(plays[0], serde_json::to_value(play(GOOD)).unwrap());
                    append(&db, MID_UPLOAD).await;
                    (StatusCode::OK, Json(json!({"accepted": 1})))
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let result = upload_batch(
        &SyncClient::for_plays().unwrap(),
        &db,
        &target,
        "desktop-test",
    )
    .await;
    server.abort();
    assert_eq!(result.unwrap(), Attempt::Retry);
    assert_eq!(
        db.read(play_outbox::batch).await.unwrap(),
        vec![play(PROXY), play(MID_UPLOAD)]
    );
}

#[tokio::test]
async fn configuration_change_retries_the_same_uuid_with_all_sync_domains_disabled() {
    const ID: &str = "5db85166-96ec-4a3d-9c88-f13d372d366c";

    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("plays.db")).await.unwrap();
    let settings = SettingsStore::open(db.clone()).await.unwrap();
    let secrets = Secrets::new(std::sync::Arc::new(ap_store::MemoryBackend::new()));
    secrets.load().await;
    secrets
        .set(SecretAccount::SyncToken, Some("old".into()))
        .await
        .unwrap();
    append(&db, ID).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().route(
        "/v1/plays",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let sent = sent.clone();
            async move {
                let token = headers["authorization"].to_str().unwrap().to_owned();
                let status = if token == "Bearer new" {
                    StatusCode::OK
                } else {
                    StatusCode::UNAUTHORIZED
                };
                sent.send((token, body)).unwrap();
                (status, Json(json!({"accepted": 1})))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let ready = Notify::new();
    let uploader = upload_plays(&db, &settings, &secrets, &ready);
    let changes = async {
        settings
            .update(|s| {
                s.sync.server_target = url;
                s.sync.domains.app_state = false;
                s.sync.domains.playlists = false;
                s.sync.domains.provider_configuration = false;
                s.sync.domains.settings = false;
            })
            .await
            .unwrap();
        let (token, first) = requests.recv().await.unwrap();
        assert_eq!(token, "Bearer old");
        assert_eq!(first["plays"][0]["id"], ID);
        assert_eq!(db.read(play_outbox::batch).await.unwrap(), vec![play(ID)]);
        secrets
            .set(SecretAccount::SyncToken, Some("new".into()))
            .await
            .unwrap();
        let (token, retry) = requests.recv().await.unwrap();
        assert_eq!(token, "Bearer new");
        assert_eq!(retry, first);
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            () = changes => {}
            result = uploader => panic!("uploader exited: {result:?}"),
        }
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test]
async fn no_server_keeps_the_outbox() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("plays.db")).await.unwrap();
    append(&db, "0e8c536d-0874-4ff1-8783-e912008e6601").await;
    let before = db.read(play_outbox::batch).await.unwrap();
    assert_eq!(
        upload_batch(
            &SyncClient::for_plays().unwrap(),
            &db,
            &SyncTarget::new("", ""),
            "desktop-test"
        )
        .await
        .unwrap(),
        Attempt::Empty
    );
    assert_eq!(db.read(play_outbox::batch).await.unwrap(), before);
}

#[tokio::test]
async fn stored_plays_are_checked_for_credentials_before_the_upload() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path().join("plays.db")).await.unwrap();
    let rows = [
        ("1", "https://art.invalid/a?token=S", None),
        ("2", "https://me:S@art.invalid/a", None),
        (
            "3",
            "https://art.invalid/a?w=1&foo=S",
            Some("https://art.invalid/a?w=1"),
        ),
        ("4", "https://art.invalid/a", Some("https://art.invalid/a")),
        ("5", "https:\\\\me:S@art.invalid/a", None),
        ("6", "https:me:S@art.invalid/a", None),
        ("7", "rtsp://me:S@art.invalid/a", None),
        ("8", "me:S@art.invalid/a", None),
    ];
    for (id, image, _) in rows {
        let row = Play {
            image_url: Some(image.into()),
            ..play(id)
        };
        // As an older version left it: finished, or cut off and finalized at the next start.
        db.call(move |c| play_outbox::save(c, &row, id != "4"))
            .await
            .unwrap();
    }
    db.call(|c| play_outbox::recover(c)).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().route(
        "/v1/plays",
        post(move |Json(body): Json<Value>| {
            sent.send(body).unwrap();
            async { Json(json!({"accepted": 8})) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = SyncClient::for_plays().unwrap();
    let attempt = upload_batch(&client, &db, &SyncTarget::new(&url, "t"), "desktop-test").await;
    server.abort();
    assert_eq!(attempt.unwrap(), Attempt::Progress);
    let body = requests.recv().await.unwrap();
    let plays = body["plays"].as_array().unwrap();
    assert_eq!(plays.len(), rows.len());
    for ((id, _, expected), play) in rows.iter().zip(plays) {
        assert_eq!(play["image_url"].as_str(), *expected, "{id}");
    }
}
