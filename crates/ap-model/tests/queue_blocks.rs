mod common;

use std::collections::BTreeSet;

use ap_model::{Previous, QueueOps as Q, QueueState, RepeatMode, Start, Track};
use common::{jf, play_order_ids as ids, rng};
use rand::{Rng, seq::SliceRandom};

fn tracks() -> Vec<Track> {
    ["x", "a", "b", "c", "y", "z"].map(jf).to_vec()
}

fn paired(index: isize, shuffle: bool) -> QueueState {
    Q::replace_linked(
        &QueueState {
            shuffle,
            ..QueueState::default()
        },
        tracks(),
        &BTreeSet::from([1, 2]),
        Start {
            index,
            random: false,
            at_block_head: false,
        },
        &mut rng(7),
    )
}

fn current(s: &QueueState) -> &str {
    &s.current().unwrap().track.id
}

#[test]
fn starting_on_any_song_starts_at_the_first() {
    for index in 1..=3 {
        let s = Q::replace_linked(
            &QueueState::default(),
            tracks(),
            &BTreeSet::from([1, 2]),
            Start {
                index,
                random: false,
                at_block_head: true,
            },
            &mut rng(7),
        );
        assert_eq!(current(&s), "a");
    }
}

#[test]
fn exact_start_resumes_inside_block() {
    for shuffle in [false, true] {
        let s = paired(2, shuffle);
        let pos = s.cursor_pos().unwrap();
        assert_eq!(current(&s), "b");
        assert_eq!(s.entry_at(pos - 1).track.id, "a");
        assert_eq!(s.entry_at(pos + 1).track.id, "c");
        assert_eq!(s.block_start(pos), pos - 1);
        assert_eq!(s.block_end(pos), pos + 1);
        assert!(s.is_block_start(pos - 1));
        assert!(!s.is_block_start(pos));
    }
}

#[test]
fn shuffle_moves_blocks_whole() {
    for seed in 0..200 {
        let s = Q::replace_linked(
            &QueueState {
                shuffle: true,
                ..QueueState::default()
            },
            tracks(),
            &BTreeSet::from([1, 2]),
            Start {
                index: 0,
                random: false,
                at_block_head: true,
            },
            &mut rng(seed),
        );
        assert!(
            ids(&s).windows(3).any(|w| w == ["a", "b", "c"]),
            "seed={seed}"
        );
    }
}

fn check_random_starts(at_block_head: bool) {
    let mut starts = BTreeSet::new();
    for seed in 0..200 {
        let s = Q::replace_linked(
            &QueueState {
                shuffle: true,
                ..QueueState::default()
            },
            tracks(),
            &BTreeSet::from([1, 2]),
            Start {
                index: 0,
                random: true,
                at_block_head,
            },
            &mut rng(seed),
        );
        starts.insert(current(&s).to_owned());
    }
    assert_eq!(
        starts,
        ["x", "a", "y", "z"]
            .map(str::to_owned)
            .into_iter()
            .collect()
    );
}

#[test]
fn random_start_never_starts_inside_block() {
    check_random_starts(true);
}

#[test]
fn random_start_wins_over_exact_start() {
    check_random_starts(false);
}

#[test]
fn shuffle_on_mid_block_finishes_block() {
    let s = Q::set_shuffle(&paired(2, false), true, &mut rng(7));
    assert_eq!(ids(&s)[..4], ["x", "a", "b", "c"]);
    assert_eq!(current(&s), "b");
    assert_eq!(current(&Q::advance(&s, true).unwrap()), "c");
}

#[test]
fn shuffle_off_restores_playlist_order() {
    let s = Q::set_shuffle(&paired(2, true), false, &mut rng(7));
    assert_eq!(ids(&s), ["x", "a", "b", "c", "y", "z"]);
    assert_eq!(current(&s), "b");
}

#[test]
fn play_next_lands_after_block_and_stacks_across_its_songs() {
    let s = Q::play_next(&paired(1, false), jf("p"));
    let s = Q::advance(&s, true).unwrap();
    let s = Q::play_next(&s, jf("q"));
    assert_eq!(ids(&s), ["x", "a", "b", "c", "p", "q", "y", "z"]);
}

#[test]
fn unpaired_jump_to_current_resets_play_next_stack() {
    let s = Q::replace(&QueueState::default(), tracks(), 1, &mut rng(7), false);
    let s = Q::play_next(&s, jf("p"));
    let s = Q::jump_to_uid(&s, s.current().unwrap().uid);
    assert_eq!(
        ids(&Q::play_next(&s, jf("q"))),
        ["x", "a", "q", "p", "b", "c", "y", "z"]
    );
}

#[test]
fn exact_moves_within_block_keep_stack_but_starting_by_uid_uses_head() {
    let s = Q::play_next(&paired(1, true), jf("p"));
    let pos = s.cursor_pos().unwrap();
    let c = s.entry_at(pos + 2).uid;
    let s = Q::jump_to_uid(&s, s.entry_at(pos + 1).uid);
    assert_eq!(current(&s), "b");
    let s = Q::move_cursor(&s, 2);
    assert_eq!(current(&s), "c");
    let s = Q::start_at_uid(&s, c);
    assert_eq!(current(&s), "a");
    let s = Q::play_next(&s, jf("q"));
    assert_eq!(ids(&s)[..5], ["a", "b", "c", "p", "q"]);
    assert_eq!(
        s.entries
            .iter()
            .map(|e| e.track.id.as_str())
            .collect::<Vec<_>>(),
        ["x", "a", "b", "c", "p", "q", "y", "z"]
    );
}

#[test]
fn toggling_shuffle_resets_play_next_stack_in_both_directions() {
    for shuffle in [false, true] {
        let s = Q::play_next(&paired(2, shuffle), jf("p"));
        let s = Q::set_shuffle(&s, !shuffle, &mut rng(7));
        let s = Q::play_next(&s, jf("q"));
        assert_eq!(s.entries[4].track.id, "q");
        assert_eq!(
            s.entry_at(s.block_end(s.cursor_pos().unwrap()) + 1)
                .track
                .id,
            "q"
        );
    }
}

#[test]
fn advance_walks_the_block_and_skip_leaves_it() {
    let s = paired(1, false);
    assert_eq!(current(&Q::advance(&s, true).unwrap()), "b");
    assert_eq!(current(&Q::skip(&s, true).unwrap()), "y");
}

#[test]
fn skip_on_last_block() {
    let s = Q::replace_linked(
        &QueueState::default(),
        ["x", "a", "b"].map(jf).to_vec(),
        &BTreeSet::from([1]),
        Start {
            index: 1,
            random: false,
            at_block_head: true,
        },
        &mut rng(7),
    );
    assert!(Q::skip(&s, true).is_none());
    let s = Q::set_repeat(&s, RepeatMode::All);
    assert_eq!(current(&Q::skip(&s, true).unwrap()), "x");
    assert!(Q::skip(&s, false).is_none());
}

#[test]
fn replace_ignores_link_on_last_track() {
    let s = Q::replace_linked(
        &QueueState::default(),
        tracks(),
        &BTreeSet::from([1, 2, 5]),
        Start {
            index: 0,
            random: false,
            at_block_head: true,
        },
        &mut rng(7),
    );
    assert_eq!(s.links(), BTreeSet::from([1, 2]));
    assert_eq!(s.block_end(5), 5);
}

#[test]
fn repeat_all_on_one_block_wraps_only_after_its_last_song() {
    let s = Q::replace_linked(
        &QueueState {
            shuffle: true,
            repeat: RepeatMode::All,
            ..QueueState::default()
        },
        tracks()[1..4].to_vec(),
        &BTreeSet::from([0, 1]),
        Start {
            index: 1,
            random: false,
            at_block_head: false,
        },
        &mut rng(7),
    );
    let end = Q::ended(&s).unwrap();
    assert_eq!(current(&end), "c");
    assert_eq!(current(&Q::ended(&end).unwrap()), "a");
    assert_eq!(current(&Q::skip(&s, true).unwrap()), "a");
}

#[test]
fn ended_repeats_whole_block() {
    let mut s = Q::set_repeat(&paired(1, false), RepeatMode::One);
    for id in ["b", "c", "a"] {
        s = Q::ended(&s).unwrap();
        assert_eq!(current(&s), id);
    }
    for (missing, index, expected) in [(3, 2, "a"), (1, 3, "b")] {
        let mut tracks = tracks();
        tracks[missing].url = None;
        let state = Q::replace_linked(
            &s,
            tracks,
            &BTreeSet::from([1, 2]),
            Start {
                index,
                random: false,
                at_block_head: false,
            },
            &mut rng(7),
        );
        assert_eq!(current(&Q::ended(&state).unwrap()), expected);
    }
}

#[test]
fn ended_on_single_song_with_repeat_one_matches_advance() {
    let s = Q::set_repeat(&paired(0, false), RepeatMode::One);
    assert_eq!(Q::ended(&s), Q::advance(&s, true));
    assert_eq!(current(&Q::ended(&s).unwrap()), "a");
    assert!(Q::ended(&Q::move_cursor(&s, 5)).is_none());
}

#[test]
fn loops_current_song_only_for_singles() {
    assert!(!Q::loops_current_song(&paired(0, false)));
    assert!(Q::loops_current_song(&Q::set_repeat(
        &paired(0, false),
        RepeatMode::One
    )));
    for pos in 1..=3 {
        assert!(!Q::loops_current_song(&Q::set_repeat(
            &paired(pos, false),
            RepeatMode::One
        )));
    }
    assert!(!Q::loops_current_song(&Q::set_repeat(
        &QueueState::default(),
        RepeatMode::One
    )));
}

#[test]
fn previous_rules() {
    use Previous::{MoveTo, SeekToStart};
    for (index, ms, expected) in [
        (3, 0, MoveTo(1)),
        (2, 9_000, MoveTo(1)),
        (1, 3_001, SeekToStart),
        (1, 3_000, MoveTo(0)),
        (4, 0, MoveTo(1)),
        (0, 0, SeekToStart),
    ] {
        assert_eq!(Q::previous(&paired(index, false), ms), expected);
    }
}

#[test]
fn previous_skips_unplayable_first_song() {
    let mut tracks = tracks();
    tracks[1].url = None;
    let s = Q::replace_linked(
        &QueueState::default(),
        tracks,
        &BTreeSet::from([1, 2]),
        Start {
            index: 3,
            random: false,
            at_block_head: false,
        },
        &mut rng(7),
    );
    assert_eq!(Q::previous(&s, 0), Previous::MoveTo(2));
    assert_eq!(Q::previous(&Q::move_cursor(&s, 2), 0), Previous::MoveTo(0));
    assert_eq!(Q::previous(&Q::move_cursor(&s, 4), 0), Previous::MoveTo(2));
}

#[test]
fn unpaired_shuffle_matches_plain_shuffle() {
    let mut random = rng(7);
    let mut expected_random = rng(7);
    let s = Q::replace(
        &QueueState {
            shuffle: true,
            ..QueueState::default()
        },
        tracks(),
        2,
        &mut random,
        false,
    );
    let mut rest = vec![0, 1, 3, 4, 5];
    rest.shuffle(&mut expected_random);
    assert_eq!(s.order[1..], rest);
    assert_eq!(random.random::<u64>(), expected_random.random::<u64>());
}

#[test]
fn block_overtaking_an_edit_leaves_the_queue_as_if_it_started_first() {
    let list = |s: &QueueState| {
        let entries: Vec<_> = s.entries.iter().map(|e| e.track.id.clone()).collect();
        (entries, s.order.to_vec(), s.play_next_offset)
    };
    for seed in 0..50 {
        let start = Start {
            index: 0,
            random: false,
            at_block_head: true,
        };
        let empty = QueueState {
            shuffle: seed > 0,
            ..QueueState::default()
        };
        let links = BTreeSet::from([1, 2, 4]);
        let mut at_x = Q::replace_linked(&empty, tracks(), &links, start, &mut rng(seed));
        assert_eq!(current(&at_x), "x");
        let add = |s: &QueueState| Q::play_next(&Q::play_next(s, jf("p")), jf("q"));
        let started_first = add(&Q::advance(&at_x, false).unwrap());
        at_x = add(&at_x);
        assert_eq!(Q::start_overtaking_block(&mut at_x, 3, false), 2);
        let mut overtaken = Q::move_cursor(&at_x, 1);
        overtaken.play_next_offset = 2;
        assert_eq!(list(&overtaken), list(&started_first), "seed {seed}");
        assert_eq!(current(&overtaken), current(&started_first));
    }
}

#[test]
fn previous_from_a_dj_filler_goes_to_the_first_song_of_the_block_before_it() {
    let mut tracks = tracks();
    tracks[4].is_dj_filler = true;
    let start = Start {
        index: 5,
        random: false,
        at_block_head: false,
    };
    let links = BTreeSet::from([1, 2]);
    let empty = QueueState::default();
    let at_z = Q::replace_linked(&empty, tracks, &links, start, &mut rng(7));
    assert_eq!(Q::previous(&at_z, 0), Previous::MoveTo(4));
    let at_filler = Q::move_cursor(&at_z, 4);
    assert_eq!(Q::previous(&at_filler, 0), Previous::MoveTo(1));
}
