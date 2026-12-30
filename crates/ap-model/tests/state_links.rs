//! Song pairs in the `any-player-state` file.

mod common;

use ap_model::SourceType;
use ap_model::text::sha256_hex;
use ap_model::wire::{StateFileError, decode_and_verify, decode_state_file};

const UNSIGNED: &str = r#""integrity":{"sha256":""}"#;

fn sign(unsigned: &str) -> String {
    let sha = sha256_hex(unsigned);
    unsigned.replace(UNSIGNED, &format!(r#""integrity":{{"sha256":"{sha}"}}"#))
}

/// The unsigned text of the shared `playlist_links` fixture with `pair` added after its pairs.
fn unsigned_with(pair: &str) -> String {
    let fixture = common::fixture_json("state_transfer.json");
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "playlist_links")
        .unwrap();
    let text = case["integrity_input"].as_str().unwrap();
    let end = format!("]}},{UNSIGNED}");
    assert_eq!(text.matches(&end).count(), 1);
    text.replace(&end, &format!(",{pair}{end}"))
}

fn pair(playlist: &str, first_source: &str) -> String {
    format!(
        r#"{{"playlistId":"{playlist}","firstSource":"{first_source}","firstTrackId":"new","secondSource":"plex","secondTrackId":"other"}}"#
    )
}

#[test]
fn pair_with_unknown_source_is_skipped_and_counted() {
    let raw = sign(&unsigned_with(&pair("p1", "tidal")));
    let (envelope, skipped) = decode_state_file(&raw, None).unwrap();
    assert_eq!(skipped, 1);
    let links = &envelope.data.playlist_links;
    let kept: Vec<_> = links.iter().map(|l| l.first_track_id.as_str()).collect();
    assert_eq!(kept, ["a", "4uLU6hMCjMI75M1A2tKUQC"]);
    assert_eq!(decode_and_verify(&raw, None).unwrap(), envelope);
}

#[test]
fn altering_an_unknown_pair_breaks_integrity() {
    let raw = sign(&unsigned_with(&pair("p1", "tidal")));
    let altered = raw.replace("tidal", "other");
    assert!(matches!(
        decode_state_file(&altered, None),
        Err(StateFileError::IntegrityFailed)
    ));
}

#[test]
fn pair_of_a_missing_playlist_fails_after_the_integrity_check() {
    for source in ["plex", "tidal"] {
        let unsigned = unsigned_with(&pair("gone", source));
        assert!(matches!(
            decode_state_file(&unsigned, None),
            Err(StateFileError::IntegrityFailed)
        ));
        let error = decode_state_file(&sign(&unsigned), None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Malformed reference: song pair points to missing playlist gone"
        );
    }
}

#[test]
fn source_text_is_signed_as_written() {
    let raw = sign(&unsigned_with(&pair("p1", " Plex ")));
    let (envelope, skipped) = decode_state_file(&raw, None).unwrap();
    assert_eq!(skipped, 0);
    let added = envelope.data.playlist_links.last().unwrap();
    assert_eq!(added.first_track_id, "new");
    assert_eq!(added.first_source, SourceType::Plex);
}
