//! Links between songs of a custom playlist (`playlist_song_links`). Song ids are stored
//! normalized, as in [`SongKey::of`]. Callers validate links with [`ap_model::song_links::check`].

use std::cmp::Ordering;

use ap_model::text::cmp_utf16;
use ap_model::{SongKey, SongLink, SourceType};
use rusqlite::{Connection, params};

use crate::db::in_tx;
use crate::error::Result;

/// Link order: first source, first id, second source, second id. Sources compare by wire name
/// and strings by UTF-16 code unit, as on Android.
#[must_use]
pub fn cmp_links(a: &SongLink, b: &SongLink) -> Ordering {
    let cmp_songs = |a: &SongKey, b: &SongKey| {
        a.source
            .serial_name()
            .cmp(b.source.serial_name())
            .then_with(|| cmp_utf16(&a.id, &b.id))
    };
    cmp_songs(&a.first, &b.first).then_with(|| cmp_songs(&a.second, &b.second))
}

/// The playlist's links in link order, including links whose songs are missing from it. Rows
/// with an unknown source are skipped.
pub fn list(conn: &Connection, playlist_id: &str) -> Result<Vec<SongLink>> {
    let mut stmt = conn.prepare_cached(
        "SELECT first_source, first_track_id, second_source, second_track_id
           FROM playlist_song_links WHERE playlist_id = ?1",
    )?;
    let rows = stmt
        .query_map([playlist_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get(1)?,
                r.get::<_, String>(2)?,
                r.get(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut links: Vec<SongLink> = rows
        .into_iter()
        .filter_map(|(first_source, first_id, second_source, second_id)| {
            Some(SongLink {
                first: SongKey {
                    source: SourceType::parse_lenient(&first_source)?,
                    id: first_id,
                },
                second: SongKey {
                    source: SourceType::parse_lenient(&second_source)?,
                    id: second_id,
                },
            })
        })
        .collect();
    links.sort_unstable_by(cmp_links);
    Ok(links)
}

/// Replaces every link of the playlist. `updated_at` is left alone.
pub fn replace(conn: &Connection, playlist_id: &str, links: &[SongLink]) -> Result<()> {
    in_tx(conn, |conn| {
        conn.prepare_cached("DELETE FROM playlist_song_links WHERE playlist_id = ?1")?
            .execute([playlist_id])?;
        let mut insert = conn.prepare_cached(
            "INSERT INTO playlist_song_links
               (playlist_id, first_source, first_track_id, second_source, second_track_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for SongLink { first, second } in links {
            insert.execute(params![
                playlist_id,
                first.source.serial_name(),
                first.id,
                second.source.serial_name(),
                second.id,
            ])?;
        }
        Ok(())
    })
}

/// Deletes the links into and out of `song`. The songs around it are not linked to each other.
pub fn remove_song(conn: &Connection, playlist_id: &str, song: &SongKey) -> Result<()> {
    conn.prepare_cached(
        "DELETE FROM playlist_song_links
          WHERE playlist_id = ?1
            AND ((first_source = ?2 AND first_track_id = ?3)
              OR (second_source = ?2 AND second_track_id = ?3))",
    )?
    .execute(params![playlist_id, song.source.serial_name(), song.id])?;
    Ok(())
}
