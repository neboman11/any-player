//! Song pairs of the queue on the wire (`queue_links`, Android `QueueLinks.kt`). Each item names
//! an entry that is linked to the next one, and both songs, so a list left over from another
//! queue does nothing.
use crate::{field, object, text};
use ap_model::{QueueState, SongKey, Track, json::JsonElement};
use std::collections::BTreeSet;

pub(crate) fn encode(queue: &QueueState) -> JsonElement {
    let entries = &queue.entries;
    JsonElement::Array(
        entries
            .iter()
            .zip(entries.iter().skip(1))
            .enumerate()
            .filter(|(_, (first, _))| first.linked_to_next)
            .map(|(index, (first, second))| {
                let (first, second) = (SongKey::of(&first.track), SongKey::of(&second.track));
                let source = |key: &SongKey| JsonElement::String(key.source.serial_name().into());
                object([
                    ("index", JsonElement::Number(index.to_string())),
                    ("first_source", source(&first)),
                    ("first_track_id", JsonElement::String(first.id)),
                    ("second_source", source(&second)),
                    ("second_track_id", JsonElement::String(second.id)),
                ])
            })
            .collect(),
    )
}

/// The positions that `data` links to the next track. `pair` gives the position of the song that was
/// sent at an index, the song and the one after it. Items that do not match them are dropped.
/// `None` when the sender does not know song pairs.
pub(crate) fn decode<'a>(
    data: &JsonElement,
    pair: impl Fn(usize) -> Option<(usize, &'a Track, &'a Track)>,
) -> Option<BTreeSet<usize>> {
    let items = field(data, "queue_links").as_array()?;
    Some(
        items
            .iter()
            .filter_map(|item| {
                let (position, first, second) = pair(field(item, "index").as_index()?)?;
                (names(item, "first_source", "first_track_id", first)
                    && names(item, "second_source", "second_track_id", second))
                .then_some(position)
            })
            .collect(),
    )
}

fn names(item: &JsonElement, source: &str, id: &str, track: &Track) -> bool {
    let key = SongKey::of(track);
    text(field(item, source)) == Some(key.source.serial_name())
        && text(field(item, id)) == Some(key.id.as_str())
}
