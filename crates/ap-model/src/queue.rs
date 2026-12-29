//! The app-owned queue (Android `Queue.kt`).

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;

use rand::Rng;
use rand::seq::SliceRandom;

use crate::enums::{RepeatMode, SourceType};
use crate::models::Track;
use crate::planning::{BackendKind, backend_for};

/// One queue slot. `uid` is unique within the queue even when the same track appears twice.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QueueEntry {
    pub uid: u64,
    pub track: Track,
    /// The next entry always plays right after this one.
    pub linked_to_next: bool,
}

/// The queue for every source mix.
///
/// `entries` is insertion order, `order` holds indices into `entries` in play order and `cursor`
/// is a position in `order` (`-1` = none). With shuffle off `order` is the identity permutation,
/// except after another device switched shuffle off during a DJ break: see
/// [`QueueOps::set_shuffle_after`].
/// A block is a maximal run of entries joined by `linked_to_next`; its entries are adjacent and in
/// the same sequence in `entries` and in `order`.
/// `content_version` bumps only when `entries` or `order` change; cursor moves never bump it.
/// Lists are shared (`Arc`) so cursor-only transitions are cheap to clone and publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueState {
    pub entries: Arc<[QueueEntry]>,
    pub order: Arc<[usize]>,
    pub cursor: isize,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub play_next_offset: usize,
    pub content_version: u64,
    pub next_uid: u64,
    /// Sources whose server is not connected now; not saved. See [`QueueState::backend_at`].
    pub disconnected: Vec<SourceType>,
    /// Sources whose server is connected now and can tell where a song without an address is; not
    /// saved.
    pub connected: Vec<SourceType>,
}

impl Default for QueueState {
    fn default() -> Self {
        Self {
            entries: Arc::new([]),
            order: Arc::new([]),
            cursor: -1,
            shuffle: false,
            repeat: RepeatMode::Off,
            play_next_offset: 0,
            content_version: 0,
            next_uid: 1,
            disconnected: Vec::new(),
            connected: Vec::new(),
        }
    }
}

impl QueueState {
    /// The cursor as an order position, when it points into `order`.
    #[must_use]
    pub fn cursor_pos(&self) -> Option<usize> {
        usize::try_from(self.cursor)
            .ok()
            .filter(|&c| c < self.order.len())
    }

    #[must_use]
    pub fn current(&self) -> Option<&QueueEntry> {
        self.cursor_pos().map(|c| self.entry_at(c))
    }

    /// The entry at play-order position `order_pos`. Panics when out of range.
    #[must_use]
    pub fn entry_at(&self, order_pos: usize) -> &QueueEntry {
        &self.entries[self.order[order_pos]]
    }

    /// The backend that plays the entry at play-order position `pos`. A song of a disconnected
    /// source counts as unplayable when another song of its block can be played, so that it does
    /// not stop its block. When none can, the block waits for its server, also without stream
    /// addresses, which only the server can tell. Panics when out of range.
    #[must_use]
    pub fn backend_at(&self, pos: usize) -> BackendKind {
        let track = &self.entry_at(pos).track;
        let kind = self.backend_of(track);
        if !self.disconnected.contains(&track.source) {
            return kind;
        }
        let index = self.order[pos];
        let block = first_of_block(&self.entries, index)..=last_of_block(&self.entries, index);
        if block.start() == block.end() {
            return kind;
        }
        let playable = |e: &QueueEntry| {
            !self.disconnected.contains(&e.track.source)
                && self.backend_of(&e.track) != BackendKind::Unplayable
        };
        if self.entries[block].iter().any(playable) {
            BackendKind::Unplayable
        } else {
            BackendKind::Local
        }
    }

    /// Whether the entry at play-order position `pos` is in a block of two or more songs of which
    /// none can be played until its server is connected again. Panics when out of range.
    #[must_use]
    pub fn waits_for_server(&self, pos: usize) -> bool {
        self.disconnected.contains(&self.entry_at(pos).track.source)
            && self.block_start(pos) < self.block_end(pos)
            && self.backend_at(pos) != BackendKind::Unplayable
    }

    /// Synced and imported songs of a server have no stream address: the local player asks the
    /// server for it.
    fn backend_of(&self, track: &Track) -> BackendKind {
        match backend_for(track) {
            BackendKind::Unplayable if self.connected.contains(&track.source) => BackendKind::Local,
            kind => kind,
        }
    }

    /// The first position in `positions` whose track can be played.
    #[must_use]
    pub fn first_playable(&self, mut positions: Range<usize>) -> Option<usize> {
        positions.find(|&pos| self.backend_at(pos) != BackendKind::Unplayable)
    }

    /// First play-order position of the block at `pos`; `pos` itself when out of range.
    #[must_use]
    pub fn block_start(&self, pos: usize) -> usize {
        self.order.get(pos).map_or(pos, |&index| {
            pos - (index - first_of_block(&self.entries, index))
        })
    }

    /// Last play-order position (inclusive) of the block at `pos`; `pos` itself when out of
    /// range.
    #[must_use]
    pub fn block_end(&self, pos: usize) -> usize {
        self.order.get(pos).map_or(pos, |&index| {
            pos + (last_of_block(&self.entries, index) - index)
        })
    }

    #[must_use]
    pub fn is_block_start(&self, pos: usize) -> bool {
        pos < self.order.len() && (pos == 0 || !self.entry_at(pos - 1).linked_to_next)
    }

    /// Indices into `entries` that are linked to the next entry.
    #[must_use]
    pub fn links(&self) -> BTreeSet<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| entry.linked_to_next.then_some(i))
            .collect()
    }

    /// The play-order position after the current block; 0 without a cursor.
    fn after_current_block(&self) -> usize {
        self.cursor_pos().map_or(0, |c| self.block_end(c) + 1)
    }

    /// Entries after the cursor in play order (everything when there is no cursor).
    pub fn upcoming(&self) -> impl Iterator<Item = &QueueEntry> {
        let skip = usize::try_from(self.cursor).map_or(0, |c| c + 1);
        self.order.iter().skip(skip).map(|&i| &self.entries[i])
    }

    /// Entries before the cursor in play order.
    pub fn history(&self) -> impl Iterator<Item = &QueueEntry> {
        let take = usize::try_from(self.cursor).unwrap_or(0);
        self.order.iter().take(take).map(|&i| &self.entries[i])
    }

    #[must_use]
    pub fn order_pos_of_uid(&self, uid: u64) -> Option<usize> {
        self.order.iter().position(|&i| self.entries[i].uid == uid)
    }

    /// Track ids in play order (test and debug helper).
    pub fn play_order(&self) -> impl Iterator<Item = &Track> {
        self.order.iter().map(|&i| &self.entries[i].track)
    }
}

/// Where [`QueueOps::replace_linked`] starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Start {
    /// Track index, clamped to the list.
    pub index: isize,
    /// With shuffle on and `index == 0`, starts at the first song of a random block instead,
    /// whatever `at_block_head` says.
    pub random: bool,
    /// Starts at the first song of the block that contains `index` instead of at `index` itself.
    pub at_block_head: bool,
}

/// Engine reaction to "previous" (Android `DefaultPlaybackEngine.previous`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Previous {
    /// Restart the current item.
    SeekToStart,
    /// Move the cursor to this play-order position.
    MoveTo(usize),
}

/// Positions beyond this restart the current item instead of moving back.
pub const PREVIOUS_RESTART_THRESHOLD_MS: i64 = 3_000;

pub(crate) fn to_isize(v: usize) -> isize {
    isize::try_from(v).expect("queue length fits isize")
}

/// Index of the first entry of the block that contains `index`.
fn first_of_block(entries: &[QueueEntry], index: usize) -> usize {
    let linked = entries[..index].iter().rev();
    index - linked.take_while(|entry| entry.linked_to_next).count()
}

/// Index of the last entry of the block that contains `index`.
fn last_of_block(entries: &[QueueEntry], index: usize) -> usize {
    let linked = entries[index..].iter();
    index + linked.take_while(|entry| entry.linked_to_next).count()
}

/// Appends the whole block of each entry index in `heads` to `order`.
fn push_blocks(order: &mut Vec<usize>, entries: &[QueueEntry], heads: &[usize]) {
    for &head in heads {
        order.extend(head..=last_of_block(entries, head));
    }
}

/// Pure queue transitions. Every function returns a new state; `None` means "no move".
pub struct QueueOps;

impl QueueOps {
    /// [`Self::replace_linked`] for tracks without links. `random_start` is for user-initiated
    /// play; restore/sync paths keep the given start.
    #[must_use]
    pub fn replace<R: Rng + ?Sized>(
        s: &QueueState,
        tracks: Vec<Track>,
        start_index: isize,
        rng: &mut R,
        random_start: bool,
    ) -> QueueState {
        let start = Start {
            index: start_index,
            random: random_start,
            at_block_head: true,
        };
        Self::replace_linked(s, tracks, &BTreeSet::new(), start, rng)
    }

    /// Replaces the queue with `tracks`, where each index in `links` is linked to the next track
    /// (a link on the last track is ignored). With shuffle on the block of the start track comes
    /// first and the other blocks are shuffled after it.
    #[must_use]
    pub fn replace_linked<R: Rng + ?Sized>(
        s: &QueueState,
        tracks: Vec<Track>,
        links: &BTreeSet<usize>,
        start: Start,
        rng: &mut R,
    ) -> QueueState {
        let len = tracks.len();
        let next_uid = s.next_uid;
        let entries: Arc<[QueueEntry]> = tracks
            .into_iter()
            .zip(next_uid..)
            .enumerate()
            .map(|(i, (track, uid))| QueueEntry {
                uid,
                track,
                linked_to_next: i + 1 < len && links.contains(&i),
            })
            .collect();
        let base = QueueState {
            entries,
            play_next_offset: 0,
            content_version: s.content_version + 1,
            next_uid: next_uid + len as u64,
            ..s.clone()
        };
        if len == 0 {
            return QueueState {
                order: Arc::new([]),
                cursor: -1,
                ..base
            };
        }
        let exact = usize::try_from(start.index.clamp(0, to_isize(len - 1))).unwrap_or(0);
        let head = first_of_block(&base.entries, exact);
        if !s.shuffle {
            return QueueState {
                order: (0..len).collect(),
                cursor: to_isize(if start.at_block_head { head } else { exact }),
                ..base
            };
        }
        let mut heads: Vec<usize> = (0..len)
            .filter(|&i| i == 0 || !base.entries[i - 1].linked_to_next)
            .collect();
        let pick_random = start.random && start.index == 0;
        let first = if pick_random && heads.len() > 1 {
            heads[rng.random_range(0..heads.len())]
        } else {
            head
        };
        heads.retain(|&i| i != first);
        heads.shuffle(rng);
        let mut order = Vec::with_capacity(len);
        push_blocks(&mut order, &base.entries, &[first]);
        push_blocks(&mut order, &base.entries, &heads);
        QueueState {
            order: order.into(),
            cursor: if start.at_block_head || pick_random {
                0
            } else {
                to_isize(exact - head)
            },
            ..base
        }
    }

    /// Inserts `track` after the current block + `play_next_offset` in insertion and in play
    /// order, so consecutive calls stack in call order. An empty queue becomes a single current
    /// entry.
    #[must_use]
    pub fn play_next(s: &QueueState, track: Track) -> QueueState {
        QueueState {
            play_next_offset: if s.entries.is_empty() {
                0
            } else {
                s.play_next_offset + 1
            },
            ..Self::insert_after(s, s.cursor_pos(), s.play_next_offset, track)
        }
    }

    /// Inserts `track` after the block at play-order position `pos` (at the front without one) and
    /// the `offset` songs that were inserted there before it, in insertion and in play order. Does
    /// not count as "play next" stacking after the current block.
    #[must_use]
    pub fn insert_after(
        s: &QueueState,
        pos: Option<usize>,
        offset: usize,
        track: Track,
    ) -> QueueState {
        let entry = QueueEntry {
            uid: s.next_uid,
            track,
            linked_to_next: false,
        };
        if s.entries.is_empty() {
            return QueueState {
                entries: Arc::new([entry]),
                order: Arc::new([0]),
                cursor: 0,
                content_version: s.content_version + 1,
                next_uid: s.next_uid + 1,
                ..s.clone()
            };
        }
        let after_block = pos.map_or(0, |pos| s.block_end(pos) + 1);
        let order_insert = (after_block + offset).min(s.order.len());
        let entry_insert = (after_block.checked_sub(1).map_or(0, |end| s.order[end] + 1) + offset)
            .min(s.entries.len());
        let mut entries = s.entries.to_vec();
        entries.insert(entry_insert, entry);
        let mut order: Vec<usize> = s
            .order
            .iter()
            .map(|&i| if i >= entry_insert { i + 1 } else { i })
            .collect();
        order.insert(order_insert, entry_insert);
        QueueState {
            entries: entries.into(),
            order: order.into(),
            content_version: s.content_version + 1,
            next_uid: s.next_uid + 1,
            ..s.clone()
        }
    }

    /// The block at `pos` started although an edit had just put other songs between the current
    /// song and it. Moves those songs behind the block, as if the edit came after its start, and
    /// returns their number. Songs added to play next are recognised by themselves; `shuffled`
    /// tells that shuffle was switched on while this block was next.
    pub fn start_overtaking_block(s: &mut QueueState, pos: usize, shuffled: bool) -> usize {
        let Some(cursor) = s.cursor_pos() else {
            return 0;
        };
        let first = cursor + 1;
        let (start, end) = (s.block_start(pos), s.block_end(pos));
        if s.block_start(cursor) != s.block_end(cursor) || start == end || start <= first {
            return 0;
        }
        let count = start - first;
        let added = count == s.play_next_offset;
        if !added && !shuffled {
            return 0;
        }
        let insert = s.order[first];
        let after_block = s.order[end] + 1;
        let order = Arc::make_mut(&mut s.order);
        order[first..=end].rotate_left(count);
        if added {
            let (span, shift) = if after_block <= insert {
                (after_block..insert + count, insert - after_block)
            } else {
                (insert..after_block, count)
            };
            Arc::make_mut(&mut s.entries)[span.clone()].rotate_left(shift);
            for i in order.iter_mut().filter(|i| span.contains(i)) {
                *i = span.start + (*i - span.start + span.len() - shift) % span.len();
            }
        }
        s.content_version += 1;
        count
    }

    /// Moves to the next play-order position; repeat ALL wraps when `wrap`. `None` at the end.
    #[must_use]
    pub fn advance(s: &QueueState, wrap: bool) -> Option<QueueState> {
        Self::move_forward(s, s.cursor + 1, wrap)
    }

    /// Moves to the first song of the next block; repeat ALL wraps when `wrap`. `None` at the
    /// end.
    #[must_use]
    pub fn skip(s: &QueueState, wrap: bool) -> Option<QueueState> {
        Self::move_forward(s, to_isize(s.after_current_block()), wrap)
    }

    fn move_forward(s: &QueueState, next: isize, wrap: bool) -> Option<QueueState> {
        if next < to_isize(s.order.len()) {
            Some(Self::move_cursor(s, next))
        } else if wrap && s.repeat == RepeatMode::All && !s.order.is_empty() {
            Some(Self::move_cursor(s, 0))
        } else {
            None
        }
    }

    /// The natural end of the current song. With repeat ONE the last playable song of a block of
    /// two or more goes back to the first playable one; everything else is
    /// [`advance`](Self::advance) with wrapping. A single song on repeat ONE is not special here:
    /// see [`loops_current_song`](Self::loops_current_song).
    #[must_use]
    pub fn ended(s: &QueueState) -> Option<QueueState> {
        if let Some(cursor) = s.cursor_pos().filter(|_| s.repeat == RepeatMode::One) {
            let (start, end) = (s.block_start(cursor), s.block_end(cursor));
            if start < end
                && s.first_playable(cursor + 1..end + 1).is_none()
                && let Some(first) = s.first_playable(start..end + 1)
            {
                return Some(Self::move_cursor(s, to_isize(first)));
            }
        }
        Self::advance(s, true)
    }

    /// True when repeat ONE repeats just the current song, because it is a block of its own.
    #[must_use]
    pub fn loops_current_song(s: &QueueState) -> bool {
        s.repeat == RepeatMode::One
            && s.cursor_pos()
                .is_some_and(|c| s.is_block_start(c) && !s.entry_at(c).linked_to_next)
    }

    /// Moves to the previous play-order position; `None` at the start.
    #[must_use]
    pub fn back(s: &QueueState) -> Option<QueueState> {
        (s.cursor > 0).then(|| Self::move_cursor(s, s.cursor - 1))
    }

    /// Makes the entry with `uid` current; an unknown uid leaves the state unchanged.
    #[must_use]
    pub fn jump_to_uid(s: &QueueState, uid: u64) -> QueueState {
        match s.order_pos_of_uid(uid) {
            Some(pos) => Self::move_cursor(s, to_isize(pos)),
            None => s.clone(),
        }
    }

    /// Takes `tracks` over as new details of the songs of the queue, when these are the same songs
    /// with the same links and `index` holds the current one. The entries keep their uids, so the
    /// player goes on. The flag tells that another copy of the current song became current.
    #[must_use]
    pub fn take_over_details(
        s: &QueueState,
        tracks: &[Track],
        links: &BTreeSet<usize>,
        index: usize,
    ) -> Option<(QueueState, bool)> {
        let current = s.current()?;
        let same = tracks.len() == s.entries.len()
            && tracks.get(index)?.same_track(&current.track)
            && s.entries
                .iter()
                .zip(tracks)
                .all(|(e, t)| e.track.same_track(t))
            && *links == s.links();
        if !same {
            return None;
        }
        let (mut next, moved) = match Self::move_to_copy(s, index) {
            Some(next) => (next, true),
            None => (s.clone(), false),
        };
        if next.entries.iter().zip(tracks).any(|(e, t)| e.track != *t) {
            for (entry, track) in Arc::make_mut(&mut next.entries).iter_mut().zip(tracks) {
                entry.track.clone_from(track);
            }
            next.content_version = s.content_version + 1;
        }
        Some((next, moved))
    }

    /// Makes the entry at `index` current when it is another copy of the current song. The two
    /// copies swap their uids, so the player keeps the item it plays.
    #[must_use]
    pub fn move_to_copy(s: &QueueState, index: usize) -> Option<QueueState> {
        let from = s.order[s.cursor_pos()?];
        let copy = s.entries.get(index)?;
        if from == index || !copy.track.same_track(&s.entries[from].track) {
            return None;
        }
        let pos = s.order_pos_of_uid(copy.uid)?;
        let mut entries = s.entries.to_vec();
        entries[index].uid = s.entries[from].uid;
        entries[from].uid = copy.uid;
        let moved = QueueState {
            entries: entries.into(),
            content_version: s.content_version + 1,
            ..s.clone()
        };
        Some(Self::move_cursor(&moved, to_isize(pos)))
    }

    /// Starts the block that contains the entry with `uid` at its first song; an unknown uid
    /// leaves the state unchanged.
    #[must_use]
    pub fn start_at_uid(s: &QueueState, uid: u64) -> QueueState {
        match s.order_pos_of_uid(uid) {
            Some(pos) => Self::move_cursor(s, to_isize(s.block_start(pos))),
            None => s.clone(),
        }
    }

    /// On: history and the whole current block keep their play-order positions and the other
    /// blocks are shuffled after them.
    /// Off: order becomes the identity and the cursor follows the current entry.
    #[must_use]
    pub fn set_shuffle<R: Rng + ?Sized>(s: &QueueState, on: bool, rng: &mut R) -> QueueState {
        Self::set_shuffle_after(s, on, None, rng)
    }

    /// [`Self::set_shuffle`] that also keeps the songs between the current block and play-order
    /// position `keep`, which must be the start of a block, next. So `order` need not be the
    /// identity after switching off: see [`Self::take_over_order`].
    #[must_use]
    pub fn set_shuffle_after<R: Rng + ?Sized>(
        s: &QueueState,
        on: bool,
        keep: Option<usize>,
        rng: &mut R,
    ) -> QueueState {
        if on == s.shuffle {
            return s.clone();
        }
        let (order, cursor): (Arc<[usize]>, isize) = if on {
            let keep = s.after_current_block().max(keep.unwrap_or(0));
            let mut heads: Vec<usize> = (keep..s.order.len())
                .filter(|&pos| s.is_block_start(pos))
                .map(|pos| s.order[pos])
                .collect();
            heads.shuffle(rng);
            let mut order = Vec::with_capacity(s.order.len());
            order.extend_from_slice(&s.order[..keep]);
            push_blocks(&mut order, &s.entries, &heads);
            (order.into(), s.cursor)
        } else {
            let next = s.after_current_block()..keep.unwrap_or(0);
            let next = s.order.get(next).unwrap_or_default();
            let mut order: Vec<usize> = (0..s.entries.len()).collect();
            order.retain(|i| !next.contains(i));
            let position = |order: &[usize], pos: usize| {
                let index = s.order[pos];
                order.iter().position(|&i| i == index).unwrap_or_default()
            };
            let cursor = s.cursor_pos();
            let insert = cursor.map_or(0, |c| position(&order, s.block_end(c)) + 1);
            order.splice(insert..insert, next.iter().copied());
            let cursor = cursor.map_or(-1, |c| to_isize(position(&order, c)));
            (order.into(), cursor)
        };
        QueueState {
            shuffle: on,
            order,
            cursor,
            play_next_offset: 0,
            content_version: s.content_version + 1,
            ..s.clone()
        }
    }

    /// Makes the play order the insertion order.
    #[must_use]
    pub fn take_over_order(s: QueueState) -> QueueState {
        if s.order.iter().enumerate().all(|(pos, &index)| pos == index) {
            return s;
        }
        QueueState {
            entries: s.order.iter().map(|&i| s.entries[i].clone()).collect(),
            order: (0..s.order.len()).collect(),
            ..s
        }
    }

    #[must_use]
    pub fn set_repeat(s: &QueueState, mode: RepeatMode) -> QueueState {
        QueueState {
            repeat: mode,
            ..s.clone()
        }
    }

    /// Android engine `previous()` for the queue. In a later song of a block: its first playable
    /// song. Otherwise restart past 3 s, else move to the first playable song of the closest
    /// earlier block that has one, or restart when there is none.
    #[must_use]
    pub fn previous(s: &QueueState, position_ms: i64) -> Previous {
        let Some(cursor) = s.cursor_pos() else {
            return Previous::SeekToStart;
        };
        let mut head = s.block_start(cursor);
        if let Some(first) = s.first_playable(head..cursor) {
            return Previous::MoveTo(first);
        }
        if position_ms > PREVIOUS_RESTART_THRESHOLD_MS {
            return Previous::SeekToStart;
        }
        while head > 0 {
            let end = head;
            head = s.block_start(end - 1);
            if let Some(first) = s.first_playable(head..end) {
                return Previous::MoveTo(first);
            }
        }
        Previous::SeekToStart
    }

    /// Makes play-order position `pos` current and never bumps `content_version`. "Play next"
    /// stacking resets unless the move stays inside a block of two or more songs.
    #[must_use]
    pub fn move_cursor(s: &QueueState, pos: isize) -> QueueState {
        let stays_in_block = s.play_next_offset > 0
            && s.cursor_pos().is_some_and(|c| {
                let (start, end) = (s.block_start(c), s.block_end(c));
                start < end && (to_isize(start)..=to_isize(end)).contains(&pos)
            });
        QueueState {
            cursor: pos,
            play_next_offset: if stays_in_block {
                s.play_next_offset
            } else {
                0
            },
            ..s.clone()
        }
    }
}
