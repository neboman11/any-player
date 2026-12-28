//! AI DJ break schedule reducer (Android `BreakSchedule.kt`).

use rand::Rng;

use crate::planning::{BackendKind, backend_for};
use crate::queue::QueueState;

/// Interval drawn after a reset: uniformly in `3..=5` blocks.
pub const INTERVAL_RANGE: std::ops::RangeInclusive<i32> = 3..=5;
/// Interval after a failure or a missed break.
pub const RETRY_INTERVAL: i32 = 3;

/// `songs_until_break` counts blocks between the current block and the break's target; a song
/// without links is a block of its own and DJ filler never counts.
/// Zero means the break plays on the next advance, before the next playable song.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakSchedule {
    pub enabled: bool,
    pub songs_until_break: i32,
    pub anchor_order_pos: isize,
    /// Queue `content_version` the anchor refers to; `-1` = none.
    pub order_version: i64,
    pub failed_on_current: bool,
    pub target_uid: Option<u64>,
}

impl Default for BreakSchedule {
    fn default() -> Self {
        Self {
            enabled: false,
            songs_until_break: RETRY_INTERVAL,
            anchor_order_pos: -1,
            order_version: -1,
            failed_on_current: false,
            target_uid: None,
        }
    }
}

/// Inputs to [`reduce`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleEvent {
    Enabled(bool),
    QueueReplaced,
    CursorMoved,
    BreakStarted,
    GenerationFailed,
}

fn version(queue: &QueueState) -> i64 {
    i64::try_from(queue.content_version).unwrap_or(i64::MAX)
}

fn to_isize(pos: usize) -> isize {
    isize::try_from(pos).unwrap_or(isize::MAX)
}

/// Non-filler blocks that start at play-order positions `from..to` (exclusive).
fn blocks_started(queue: &QueueState, from: isize, to: isize) -> i32 {
    let count = (from.max(0)..to)
        .filter_map(|p| usize::try_from(p).ok())
        .filter(|&p| queue.is_block_start(p) && !queue.entry_at(p).track.is_dj_filler)
        .count();
    i32::try_from(count).unwrap_or(i32::MAX)
}

/// The first playable song at least `skip` non-filler blocks after the block at `from`.
fn find_target(queue: &QueueState, from: usize, skip: i32) -> Option<u64> {
    let mut blocks = 0;
    let mut head = queue.block_end(from) + 1;
    while head < queue.order.len() {
        let end = queue.block_end(head);
        if !queue.entry_at(head).track.is_dj_filler {
            if blocks >= skip {
                let target = (head..=end).map(|pos| queue.entry_at(pos)).find(|entry| {
                    !entry.track.is_dj_filler
                        && backend_for(&entry.track) != BackendKind::Unplayable
                });
                if let Some(entry) = target {
                    return Some(entry.uid);
                }
            }
            blocks += 1;
        }
        head = end + 1;
    }
    None
}

/// True when the cursor is before the block that precedes the anchor's block. Going back one
/// block and returning must not count it twice, so only longer moves restart the count.
fn moved_before_previous_block(queue: &QueueState, anchor: usize) -> bool {
    queue
        .block_start(anchor)
        .checked_sub(1)
        .is_some_and(|previous| queue.cursor < to_isize(queue.block_start(previous)))
}

impl BreakSchedule {
    /// Blocks until the break target; `None` when disabled.
    #[must_use]
    pub fn songs_away(&self, queue: &QueueState) -> Option<i32> {
        if !self.enabled {
            return None;
        }
        let target = self
            .target_uid
            .and_then(|uid| queue.order_pos_of_uid(uid))
            .filter(|&pos| to_isize(pos) > queue.cursor);
        Some(target.map_or(self.songs_until_break, |pos| {
            blocks_started(queue, queue.cursor + 1, to_isize(queue.block_start(pos)))
        }))
    }
}

/// [`reduce_with`] drawing the interval from `rng` (`3..=5`).
#[must_use]
pub fn reduce<R: Rng + ?Sized>(
    s: &BreakSchedule,
    event: ScheduleEvent,
    queue: &QueueState,
    rng: &mut R,
) -> BreakSchedule {
    reduce_with(s, event, queue, || rng.random_range(INTERVAL_RANGE))
}

/// The reducer. `draw_interval` is called exactly when Android calls `random.nextInt(3, 6)`:
/// on every reset event (enable, queue replaced, break started).
#[must_use]
pub fn reduce_with(
    s: &BreakSchedule,
    event: ScheduleEvent,
    queue: &QueueState,
    draw_interval: impl FnOnce() -> i32,
) -> BreakSchedule {
    match event {
        ScheduleEvent::Enabled(false) => return BreakSchedule::default(),
        ScheduleEvent::Enabled(on) if on == s.enabled => return s.clone(),
        _ => {}
    }
    let reset = matches!(
        event,
        ScheduleEvent::Enabled(_) | ScheduleEvent::QueueReplaced | ScheduleEvent::BreakStarted
    );
    let mut next = if reset {
        BreakSchedule {
            enabled: if let ScheduleEvent::Enabled(on) = event {
                on
            } else {
                s.enabled
            },
            songs_until_break: draw_interval(),
            anchor_order_pos: queue.cursor,
            order_version: version(queue),
            failed_on_current: false,
            target_uid: s.target_uid,
        }
    } else {
        s.clone()
    };
    if !next.enabled {
        return BreakSchedule {
            target_uid: None,
            ..next
        };
    }
    if event == ScheduleEvent::GenerationFailed {
        next = BreakSchedule {
            songs_until_break: RETRY_INTERVAL,
            anchor_order_pos: queue.cursor,
            order_version: version(queue),
            failed_on_current: true,
            ..next
        };
    } else if !reset {
        let reanchor = next.order_version != version(queue)
            || usize::try_from(next.anchor_order_pos)
                .map_or(true, |anchor| moved_before_previous_block(queue, anchor));
        let delta = if reanchor || queue.cursor < 0 {
            0
        } else {
            blocks_started(queue, next.anchor_order_pos + 1, queue.cursor + 1)
        };
        let remaining = next.songs_until_break - delta;
        next = BreakSchedule {
            songs_until_break: if remaining < 0 {
                RETRY_INTERVAL
            } else {
                remaining
            },
            anchor_order_pos: if reanchor {
                queue.cursor
            } else {
                next.anchor_order_pos.max(queue.cursor)
            },
            order_version: version(queue),
            failed_on_current: if remaining < 0 {
                true
            } else if delta > 0 {
                false
            } else {
                next.failed_on_current
            },
            ..next
        };
    }
    let target = usize::try_from(queue.cursor).ok().and_then(|cursor| {
        let anchor = usize::try_from(next.anchor_order_pos).unwrap_or(0);
        find_target(queue, anchor.max(cursor), next.songs_until_break)
    });
    BreakSchedule {
        target_uid: target,
        ..next
    }
}
