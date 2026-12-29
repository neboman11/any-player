//! Links between songs of a playlist (Android `SongLinks.kt`). Linked songs play back to back.
//!
//! Every function normalizes the ids in the links it is given, so a Spotify URI and its bare id
//! name the same song, and returns links with normalized ids.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::dedupe;
use crate::enums::SourceType;
use crate::ids::normalize_spotify_track_id;
use crate::models::Track;
use crate::text::cmp_utf16;

/// Identity of a song across playlists. [`SongKey::new`] and [`SongKey::of`] normalize Spotify ids.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SongKey {
    pub source: SourceType,
    pub id: String,
}

impl SongKey {
    #[must_use]
    pub fn new(source: SourceType, id: &str) -> Self {
        KeyRef::new(source, id).to_key()
    }

    #[must_use]
    pub fn of(track: &Track) -> Self {
        Self::new(track.source, &track.id)
    }
}

/// `second` always plays right after `first`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SongLink {
    pub first: SongKey,
    pub second: SongKey,
}

/// The result of [`check`]; both lists are in link order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedLinks {
    pub kept: Vec<SongLink>,
    pub rejected: Vec<SongLink>,
}

/// `order`: indices into the input tracks. `links`: positions in `order` linked to the next
/// position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrangedTracks {
    pub order: Vec<usize>,
    pub links: BTreeSet<usize>,
}

/// A borrowed [`SongKey`] whose id is always normalized.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct KeyRef<'a> {
    source: SourceType,
    id: &'a str,
}

impl<'a> KeyRef<'a> {
    fn new(source: SourceType, id: &'a str) -> Self {
        let id = if source == SourceType::Spotify {
            normalize_spotify_track_id(id)
        } else {
            id
        };
        Self { source, id }
    }

    fn of(track: &'a Track) -> Self {
        Self::new(track.source, &track.id)
    }

    fn to_key(self) -> SongKey {
        SongKey {
            source: self.source,
            id: self.id.to_owned(),
        }
    }

    fn cmp_wire(&self, other: &Self) -> Ordering {
        self.source
            .serial_name()
            .cmp(other.source.serial_name())
            .then_with(|| cmp_utf16(self.id, other.id))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct LinkRef<'a> {
    first: KeyRef<'a>,
    second: KeyRef<'a>,
}

impl<'a> LinkRef<'a> {
    fn of(link: &'a SongLink) -> Self {
        Self {
            first: KeyRef::new(link.first.source, &link.first.id),
            second: KeyRef::new(link.second.source, &link.second.id),
        }
    }

    fn cmp_wire(&self, other: &Self) -> Ordering {
        self.first
            .cmp_wire(&other.first)
            .then_with(|| self.second.cmp_wire(&other.second))
    }

    fn to_link(self) -> SongLink {
        SongLink {
            first: self.first.to_key(),
            second: self.second.to_key(),
        }
    }
}

/// Link order: first source, first id, second source, second id. Sources compare by wire name
/// and ids by UTF-16 code unit.
#[must_use]
pub fn cmp_links(a: &SongLink, b: &SongLink) -> Ordering {
    LinkRef::of(a).cmp_wire(&LinkRef::of(b))
}

/// Accepts links one by one while every song keeps at most one link out and one link in and no
/// chain closes into a loop.
#[derive(Default)]
struct Validator<'a> {
    outgoing: HashSet<KeyRef<'a>>,
    incoming: HashSet<KeyRef<'a>>,
    start_by_end: HashMap<KeyRef<'a>, KeyRef<'a>>,
    end_by_start: HashMap<KeyRef<'a>, KeyRef<'a>>,
}

impl<'a> Validator<'a> {
    fn accept(&mut self, LinkRef { first, second }: LinkRef<'a>) -> bool {
        if first == second || self.outgoing.contains(&first) || self.incoming.contains(&second) {
            return false;
        }
        let start = self.start_by_end.get(&first).copied().unwrap_or(first);
        if start == second {
            return false;
        }
        let end = self.end_by_start.remove(&second).unwrap_or(second);
        self.start_by_end.remove(&first);
        self.start_by_end.insert(end, start);
        self.end_by_start.insert(start, end);
        self.outgoing.insert(first);
        self.incoming.insert(second);
        true
    }
}

/// Sorts `links`, drops exact duplicates and splits the rest into kept and rejected.
fn check_refs(mut links: Vec<LinkRef<'_>>) -> (Vec<LinkRef<'_>>, Vec<LinkRef<'_>>) {
    links.sort_unstable_by(LinkRef::cmp_wire);
    links.dedup();
    let mut validator = Validator::default();
    links.into_iter().partition(|&link| validator.accept(link))
}

fn to_links(links: Vec<LinkRef<'_>>) -> Vec<SongLink> {
    links.into_iter().map(LinkRef::to_link).collect()
}

/// Keeps the links that can hold together, preferring earlier ones in link order. Rejects a
/// self-link, a second link out of or into a song and a link that closes a loop. Exact
/// duplicates are dropped silently.
#[must_use]
pub fn check(links: &[SongLink]) -> CheckedLinks {
    let (kept, rejected) = check_refs(links.iter().map(LinkRef::of).collect());
    CheckedLinks {
        kept: to_links(kept),
        rejected: to_links(rejected),
    }
}

/// Adds compatible links in wire order without displacing any existing links.
pub fn add_missing(existing: &mut Vec<SongLink>, candidates: &[SongLink]) {
    let mut validator = Validator::default();
    for link in existing.iter() {
        validator.accept(LinkRef::of(link));
    }
    let mut candidates: Vec<_> = candidates.iter().map(LinkRef::of).collect();
    candidates.sort_unstable_by(LinkRef::cmp_wire);
    candidates.retain(|&link| validator.accept(link));
    existing.extend(candidates.into_iter().map(LinkRef::to_link));
}

/// The distinct links whose two songs are both in `tracks`, in input order.
#[must_use]
pub fn active(links: &[SongLink], tracks: &[Track]) -> Vec<SongLink> {
    if links.is_empty() {
        return Vec::new();
    }
    let keys: HashSet<KeyRef<'_>> = tracks.iter().map(KeyRef::of).collect();
    let mut seen = HashSet::new();
    links
        .iter()
        .map(LinkRef::of)
        .filter(|link| keys.contains(&link.first) && keys.contains(&link.second))
        .filter(|&link| seen.insert(link))
        .map(LinkRef::to_link)
        .collect()
}

/// Maps the track index of the nth copy of a link's first song to that of the nth copy of its
/// second song. Links with a missing song are ignored before conflicts are checked.
#[must_use]
pub fn occurrences(tracks: &[Track], links: &[SongLink]) -> HashMap<usize, usize> {
    let mut next = HashMap::new();
    if links.is_empty() {
        return next;
    }
    let mut indices: HashMap<KeyRef<'_>, Vec<usize>> = HashMap::new();
    for (index, track) in tracks.iter().enumerate() {
        indices.entry(KeyRef::of(track)).or_default().push(index);
    }
    let present = links
        .iter()
        .map(LinkRef::of)
        .filter(|link| indices.contains_key(&link.first) && indices.contains_key(&link.second))
        .collect();
    let (kept, _) = check_refs(present);
    for link in kept {
        let (first, second) = (&indices[&link.first], &indices[&link.second]);
        next.extend(first.iter().copied().zip(second.iter().copied()));
    }
    next
}

/// Places each linked song right after the song it follows, at the position of its block's first
/// song.
#[must_use]
pub fn arrange(tracks: &[Track], links: &[SongLink]) -> ArrangedTracks {
    let next = occurrences(tracks, links);
    let followers: HashSet<usize> = next.values().copied().collect();
    let mut order = Vec::with_capacity(tracks.len());
    let mut linked = BTreeSet::new();
    for index in (0..tracks.len()).filter(|index| !followers.contains(index)) {
        order.push(index);
        let mut current = index;
        while let Some(&follower) = next.get(&current) {
            linked.insert(order.len() - 1);
            order.push(follower);
            current = follower;
        }
    }
    ArrangedTracks {
        order,
        links: linked,
    }
}

/// Moves links to the copies left after deduplication: `kept` is `all` without title|artist
/// duplicates. Links with a missing song and links that no longer hold are dropped.
#[must_use]
pub fn for_distinct(all: &[Track], kept: &[Track], links: &[SongLink]) -> Vec<SongLink> {
    if links.is_empty() {
        return Vec::new();
    }
    let mut kept_by_dedupe_key: HashMap<String, KeyRef<'_>> = HashMap::new();
    for track in kept {
        kept_by_dedupe_key
            .entry(dedupe::key(&track.title, &track.artist))
            .or_insert_with(|| KeyRef::of(track));
    }
    let mut kept_copy: HashMap<KeyRef<'_>, KeyRef<'_>> = HashMap::new();
    for track in all {
        if let Some(&target) = kept_by_dedupe_key.get(&dedupe::key(&track.title, &track.artist)) {
            kept_copy.entry(KeyRef::of(track)).or_insert(target);
        }
    }
    let moved = links
        .iter()
        .map(LinkRef::of)
        .filter_map(|link| {
            Some(LinkRef {
                first: *kept_copy.get(&link.first)?,
                second: *kept_copy.get(&link.second)?,
            })
        })
        .collect();
    to_links(check_refs(moved).0)
}
