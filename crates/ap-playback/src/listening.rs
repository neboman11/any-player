//! Monotonic measurement at the playback actor, before watch updates can coalesce.

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use ap_model::{PlaybackStateType, Track};
use tokio::{sync::mpsc, time::Instant};

use crate::state::{PlayerState, PositionAnchor};

/// A threshold checkpoint or the final measured listen for the same occurrence.
pub struct ListeningEvent {
    pub track: Arc<Track>,
    pub started_at: SystemTime,
    pub ended_at: SystemTime,
    pub duration_ms: Option<i64>,
    pub listened: Duration,
    pub finalized: bool,
}

struct Segment {
    at: Instant,
    anchor: PositionAnchor,
    remaining: Option<Duration>,
}

impl Segment {
    fn listened(&self, now: Instant) -> Duration {
        let elapsed = now.saturating_duration_since(self.at);
        self.remaining
            .map_or(elapsed, |remaining| elapsed.min(remaining))
    }
}

struct Current {
    uid: u64,
    track: Arc<Track>,
    started_at: SystemTime,
    duration_ms: Option<i64>,
    listened: Duration,
    segment: Option<Segment>,
    checkpointed: bool,
}

impl Current {
    fn threshold(&self) -> Duration {
        let max = Duration::from_secs(30);
        self.duration_ms.map_or(max, |d| max.min(millis(d) / 2))
    }

    fn listened_at(&self, now: Instant) -> Duration {
        self.listened
            + self
                .segment
                .as_ref()
                .map_or(Duration::ZERO, |s| s.listened(now))
    }

    fn event(&self, listened: Duration, finalized: bool) -> ListeningEvent {
        ListeningEvent {
            track: self.track.clone(),
            started_at: self.started_at,
            ended_at: SystemTime::now().max(self.started_at),
            duration_ms: self.duration_ms,
            listened,
            finalized,
        }
    }
}

fn millis(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

pub(crate) struct Recorder {
    tx: mpsc::UnboundedSender<ListeningEvent>,
    current: Option<Current>,
}

impl Recorder {
    pub(crate) fn new(tx: mpsc::UnboundedSender<ListeningEvent>) -> Self {
        Self { tx, current: None }
    }

    pub(crate) fn rebind(&mut self, uid: u64, track: &Track) {
        if let Some(current) = &mut self.current
            && current.track.same_track(track)
        {
            current.uid = uid;
        }
    }

    pub(crate) fn observe(
        &mut self,
        entry: Option<(u64, &Track)>,
        player: &PlayerState,
        seeking: bool,
        now: Instant,
    ) {
        let song = entry.filter(|(_, track)| !track.is_dj_filler);
        if self
            .current
            .as_ref()
            .is_some_and(|c| Some(c.uid) != song.map(|(uid, _)| uid))
        {
            self.finish(now);
        }
        let Some((uid, track)) = song else { return };
        let playing = player.status == PlaybackStateType::Playing && !seeking;
        if self.current.is_none() && !playing {
            return;
        }
        let duration_ms = Some(player.duration_ms)
            .filter(|&d| d > 0)
            .or_else(|| track.duration_ms.filter(|&d| d > 0));
        let c = self.current.get_or_insert_with(|| Current {
            uid,
            track: Arc::new(track.clone()),
            started_at: SystemTime::now(),
            duration_ms,
            listened: Duration::ZERO,
            segment: None,
            checkpointed: false,
        });
        if playing
            && c.duration_ms == duration_ms
            && c.segment
                .as_ref()
                .is_some_and(|s| s.anchor == player.anchor)
        {
            return;
        }
        c.duration_ms = duration_ms.or(c.duration_ms);
        c.listened = c.listened_at(now);
        c.segment = playing.then(|| Segment {
            at: now,
            anchor: player.anchor,
            remaining: c
                .duration_ms
                .map(|d| millis(d.saturating_sub(player.position_at(now)))),
        });
        self.checkpoint(now);
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        let c = self.current.as_ref().filter(|c| !c.checkpointed)?;
        let s = c.segment.as_ref()?;
        let needed = c.threshold().saturating_sub(c.listened);
        (s.remaining.is_none_or(|remaining| needed <= remaining)).then(|| s.at + needed)
    }

    pub(crate) fn checkpoint(&mut self, now: Instant) {
        if let Some(c) = &mut self.current
            && !c.checkpointed
        {
            let listened = c.listened_at(now);
            if listened >= c.threshold() {
                let _ = self.tx.send(c.event(listened, false));
                c.checkpointed = true;
            }
        }
    }

    pub(crate) fn finish(&mut self, now: Instant) {
        if let Some(c) = self.current.take() {
            let listened = c.listened_at(now);
            if c.checkpointed || listened >= c.threshold() {
                let _ = self.tx.send(c.event(listened, true));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ap_model::SourceType;

    fn song(duration_ms: Option<i64>) -> Track {
        let mut track = Track::new("song", "Song", "Artist", SourceType::Plex);
        track.duration_ms = duration_ms;
        track
    }

    fn state(now: Instant, status: PlaybackStateType, position_ms: i64) -> PlayerState {
        PlayerState {
            status,
            anchor: PositionAnchor {
                position_ms,
                at: now,
            },
            ..PlayerState::default()
        }
    }

    #[test]
    fn threshold_for_short_long_and_unknown() {
        for (duration_ms, threshold_ms) in [
            (Some(10_000), 5_000),
            (Some(120_000), 30_000),
            (None, 30_000),
        ] {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut recorder = Recorder::new(tx);
            let now = Instant::now();
            let track = song(duration_ms);
            let playing = state(now, PlaybackStateType::Playing, 0);
            recorder.observe(Some((1, &track)), &playing, false, now);
            let due = now + Duration::from_millis(threshold_ms);
            assert_eq!(recorder.deadline(), Some(due));
            recorder.checkpoint(due - Duration::from_millis(1));
            assert!(rx.try_recv().is_err());
            recorder.checkpoint(due);
            let event = rx.try_recv().unwrap();
            assert!(!event.finalized);
            assert_eq!(event.listened, Duration::from_millis(threshold_ms));
        }
    }

    #[test]
    fn excludes_pauses_seeks_and_buffering_and_caps_an_uninterrupted_stretch() {
        use PlaybackStateType::{Buffering, Paused, Playing};

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut recorder = Recorder::new(tx);
        let start = Instant::now();
        let track = song(Some(40_000));
        let mut update = |s, status, pos, seeking| {
            let now = start + Duration::from_secs(s);
            recorder.observe(Some((1, &track)), &state(now, status, pos), seeking, now);
        };
        update(0, Playing, 0, false);
        update(10, Paused, 10_000, false);
        update(30, Buffering, 10_000, false);
        update(40, Playing, 10_000, false);
        update(43, Playing, 30_000, true);
        update(55, Playing, 30_000, false);
        recorder.finish(start + Duration::from_secs(100));
        let event = rx.try_recv().unwrap();
        assert!(event.finalized);
        assert_eq!(event.listened, Duration::from_secs(23));
    }

    #[test]
    fn no_plays_for_restore_dj_breaks_or_filler() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut recorder = Recorder::new(tx);
        let now = Instant::now();
        let restored = song(None);
        let mut filler = restored.clone();
        filler.is_dj_filler = true;
        recorder.observe(
            Some((1, &restored)),
            &state(now, PlaybackStateType::Paused, 0),
            false,
            now,
        );
        let playing = state(now, PlaybackStateType::Playing, 0);
        recorder.observe(None, &playing, false, now);
        recorder.observe(Some((2, &filler)), &playing, false, now);
        recorder.finish(now + Duration::from_secs(60));
        assert!(rx.try_recv().is_err());
    }
}
