//! Persist listening checkpoints locally; shutdown waits for SQLite, never the uploader.
use std::sync::Arc;

use ap_model::{SourceType, wire::Play};
use ap_playback::ListeningEvent;
use ap_store::{Db, Secrets, SettingsStore, play_outbox};
use chrono::{DateTime, Local, SecondsFormat, Utc};
use tokio::{
    sync::{Mutex, Notify, mpsc},
    task::JoinHandle,
};

pub(super) struct PlayHistory {
    recorder: Mutex<JoinHandle<()>>,
    uploader: JoinHandle<()>,
}

impl PlayHistory {
    pub(super) fn start(
        db: Db,
        settings: Arc<SettingsStore>,
        secrets: Arc<Secrets>,
        mut events: mpsc::UnboundedReceiver<ListeningEvent>,
    ) -> Self {
        let ready = Arc::new(Notify::new());
        let writer_ready = ready.clone();
        let writer_db = db.clone();
        let recorder = tokio::spawn(async move {
            let mut id = None;
            while let Some(event) = events.recv().await {
                let uuid = id.get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
                let finalized = event.finalized;
                let play = to_play(uuid.clone(), &event);
                if finalized {
                    id = None;
                }
                if writer_db
                    .call(move |c| play_outbox::save(c, &play, finalized))
                    .await
                    .is_err()
                {
                    tracing::warn!("Could not save listening history");
                } else if finalized {
                    writer_ready.notify_one();
                }
            }
        });
        let uploader = tokio::spawn(async move {
            if ap_sync::upload_plays(&db, &settings, &secrets, &ready)
                .await
                .is_err()
            {
                tracing::warn!("Listening history uploader could not initialize");
            }
        });
        Self {
            recorder: Mutex::new(recorder),
            uploader,
        }
    }

    pub(super) async fn finish(&self) {
        self.uploader.abort();
        let _ = (&mut *self.recorder.lock().await).await;
    }
}

impl Drop for PlayHistory {
    fn drop(&mut self) {
        self.uploader.abort();
        self.recorder.get_mut().abort();
    }
}

fn to_play(id: String, event: &ListeningEvent) -> Play {
    let track = &event.track;
    let started = DateTime::<Utc>::from(event.started_at);
    let ended = DateTime::<Utc>::from(event.ended_at);
    Play {
        id,
        source: track.source,
        track_id: track.id.clone(),
        title: track.title.clone(),
        artist: track.artist.clone(),
        album: track.album.clone(),
        duration_ms: event.duration_ms,
        image_url: if track.source == SourceType::Spotify {
            track.for_sharing().image_url.clone()
        } else {
            None
        },
        started_at: started.to_rfc3339_opts(SecondsFormat::Millis, true),
        ended_at: ended.to_rfc3339_opts(SecondsFormat::Millis, true),
        utc_offset_minutes: started.with_timezone(&Local).offset().local_minus_utc() / 60,
        listened_ms: i64::try_from(event.listened.as_millis()).unwrap_or(i64::MAX),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn album_art_is_sent_only_for_spotify() {
        let at = SystemTime::UNIX_EPOCH;
        let event = |track| ListeningEvent {
            track: Arc::new(track),
            started_at: at,
            ended_at: at + Duration::from_secs(30),
            duration_ms: None,
            listened: Duration::from_secs(30),
            finalized: true,
        };
        for source in [SourceType::Spotify, SourceType::Plex, SourceType::Jellyfin] {
            let mut track = ap_model::Track::new("id", "Title", "Artist", source);
            let image = "https://example.invalid/art";
            track.image_url = Some(image.into());
            track.url = Some("https://example.invalid/stream?token=secret".into());
            let play = to_play("id".into(), &event(track.clone()));
            assert_eq!(
                play.image_url.as_deref(),
                (source == SourceType::Spotify).then_some(image)
            );
            track.image_url = Some("https://example.invalid/art?token=secret".into());
            let private = to_play("id".into(), &event(track));
            assert_eq!(private.image_url, None, "it needs a credential");
        }
    }
}
