use std::collections::{BTreeSet, HashMap, HashSet};

use ap_model::song_links::{self, ArrangedTracks, CheckedLinks, SongKey, SongLink};
use ap_model::{SourceType, Track};

fn t(id: &str) -> Track {
    Track::new(id, id, id, SourceType::Custom)
}

fn l(first: &str, second: &str) -> SongLink {
    SongLink {
        first: SongKey::of(&t(first)),
        second: SongKey::of(&t(second)),
    }
}

#[test]
fn check_keeps_first_in_order_and_rejects_self_second_link_and_loop() {
    let r = song_links::check(&[
        l("b", "c"),
        l("a", "b"),
        l("a", "d"),
        l("c", "a"),
        l("x", "x"),
    ]);
    assert_eq!(r.kept, [l("a", "b"), l("b", "c")]);
    assert_eq!(
        r.rejected.into_iter().collect::<HashSet<_>>(),
        HashSet::from([l("a", "d"), l("c", "a"), l("x", "x")])
    );
}

#[test]
fn arrange_puts_follower_after_first_song() {
    let r = song_links::arrange(&[t("b"), t("x"), t("a"), t("y")], &[l("a", "b")]);
    assert_eq!(r.order, [1, 2, 0, 3]);
    assert_eq!(r.links, BTreeSet::from([1]));
}

#[test]
fn arrange_builds_chains() {
    let r = song_links::arrange(&[t("c"), t("a"), t("b")], &[l("a", "b"), l("b", "c")]);
    assert_eq!(r.order, [1, 2, 0]);
    assert_eq!(r.links, BTreeSet::from([0, 1]));
}

#[test]
fn nth_copy_joins_nth_copy_and_leftover_plays_alone() {
    let r = song_links::arrange(&[t("a"), t("a"), t("x"), t("b")], &[l("a", "b")]);
    assert_eq!(r.order, [0, 3, 1, 2]);
    assert_eq!(r.links, BTreeSet::from([0]));
}

#[test]
fn missing_song_leaves_order_alone() {
    assert_eq!(
        song_links::arrange(&[t("a"), t("x")], &[l("a", "b")]),
        ArrangedTracks {
            order: vec![0, 1],
            links: BTreeSet::new()
        }
    );
}

#[test]
fn distinct_follows_kept_copy_and_drops_collapsed_pair() {
    let (a, b) = (t("a"), t("b"));
    let a2 = Track {
        title: "a".into(),
        artist: "a".into(),
        ..t("a2")
    };
    assert_eq!(
        song_links::for_distinct(
            &[a.clone(), a2.clone(), b.clone()],
            &[a.clone(), b],
            &[l("a2", "b")]
        ),
        [l("a", "b")]
    );
    assert_eq!(
        song_links::for_distinct(&[a.clone(), a2], &[a], &[l("a", "a2")]),
        []
    );
}

#[test]
fn spotify_uri_and_id_are_the_same_song() {
    let id = "1234567890123456789012";
    let track = Track {
        source: SourceType::Spotify,
        ..t(id)
    };
    let uri = Track {
        id: format!("spotify:track:{id}"),
        ..track.clone()
    };
    assert_eq!(SongKey::of(&track), SongKey::of(&uri));
    assert_eq!(
        SongKey::of(&track),
        SongKey {
            source: SourceType::Spotify,
            id: id.into()
        }
    );
}

#[test]
fn spotify_links_match_tracks_and_return_canonical_keys() {
    let id = "1234567890123456789012";
    let track = Track {
        source: SourceType::Spotify,
        ..t(id)
    };
    let b = t("b");
    let canonical = SongLink {
        first: SongKey::of(&track),
        second: SongKey::of(&b),
    };
    let raw = SongLink {
        first: SongKey {
            source: SourceType::Spotify,
            id: format!("spotify:track:{id}"),
        },
        second: canonical.second.clone(),
    };
    let tracks = [track, b];
    let links = std::slice::from_ref(&raw);
    assert_eq!(
        song_links::check(&[raw.clone(), canonical.clone()]),
        CheckedLinks {
            kept: vec![canonical.clone()],
            rejected: vec![]
        }
    );
    assert_eq!(
        song_links::active(links, &tracks),
        std::slice::from_ref(&canonical)
    );
    assert_eq!(
        song_links::occurrences(&tracks, links),
        HashMap::from([(0, 1)])
    );
    assert_eq!(
        song_links::arrange(&tracks, links),
        ArrangedTracks {
            order: vec![0, 1],
            links: BTreeSet::from([0])
        }
    );
    assert_eq!(
        song_links::for_distinct(&tracks, &tracks, links),
        std::slice::from_ref(&canonical)
    );
    let self_link = SongLink {
        first: raw.first,
        second: canonical.first.clone(),
    };
    assert_eq!(
        song_links::check(&[self_link]).rejected,
        [SongLink {
            first: canonical.first.clone(),
            second: canonical.first
        }]
    );
}

#[test]
fn duplicates_and_utf16_order_are_deterministic() {
    let supplementary = l("\u{10000}", "x");
    let bmp = l("\u{e000}", "y");
    let checked = song_links::check(&[bmp.clone(), supplementary.clone(), bmp.clone()]);
    assert_eq!(checked.kept, [supplementary, bmp]);
    assert_eq!(checked.rejected, []);
}

#[test]
fn occurrences_match_copies_and_ignore_missing_songs() {
    assert_eq!(
        song_links::occurrences(
            &[t("a"), t("x"), t("b"), t("a"), t("b"), t("a")],
            &[l("a", "b"), l("x", "missing")]
        ),
        HashMap::from([(0, 2), (3, 4)])
    );
}

#[test]
fn hidden_link_does_not_prevent_visible_occurrence() {
    assert_eq!(
        song_links::occurrences(&[t("b"), t("c")], &[l("a", "c"), l("b", "c")]),
        HashMap::from([(0, 1)])
    );
}

#[test]
fn joining_two_existing_chains_rejects_the_closing_link() {
    let links = [l("a", "b"), l("c", "d"), l("b", "c"), l("d", "a")];
    let checked = song_links::check(&links);
    assert_eq!(checked.kept, [l("a", "b"), l("b", "c"), l("c", "d")]);
    assert_eq!(checked.rejected, [l("d", "a")]);

    // In this ordering, the join sorts after both halves rather than between them.
    let checked = song_links::check(&[l("a", "c"), l("b", "d"), l("c", "b"), l("d", "a")]);
    assert_eq!(checked.kept, [l("a", "c"), l("b", "d"), l("c", "b")]);
    assert_eq!(checked.rejected, [l("d", "a")]);
}

#[test]
fn spotify_uri_and_id_conflict() {
    let id = "1234567890123456789012";
    let link = |id: String, second: &str| SongLink {
        first: SongKey {
            source: SourceType::Spotify,
            id,
        },
        second: SongKey::of(&t(second)),
    };
    let checked = song_links::check(&[
        link(format!("spotify:track:{id}"), "c"),
        link(id.into(), "b"),
    ]);
    assert_eq!(checked.kept, [link(id.into(), "b")]);
    assert_eq!(checked.rejected, [link(id.into(), "c")]);
}
