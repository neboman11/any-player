//! Sync merge bases (`sync_base`), last-seen server versions (`sync_version`), the targets whose
//! song pairs were restored (`sync_pairs_restored`) and the answers to playlist questions
//! (`sync_playlist_answer`), a port of Android `SyncBaseStore`.
//! One agreed target per domain: a base recorded for another target reads as absent.

use rusqlite::{Connection, OptionalExtension, params};

use crate::db::in_tx;
use crate::error::Result;

/// A sync namespace with a merge base.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SyncDomain {
    AppState,
    Playlists,
    ProviderConfiguration,
    Settings,
}

impl SyncDomain {
    pub const ALL: [Self; 4] = [
        Self::AppState,
        Self::Playlists,
        Self::ProviderConfiguration,
        Self::Settings,
    ];

    /// The `sync_base.domain` value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AppState => "app_state",
            Self::Playlists => "playlists",
            Self::ProviderConfiguration => "provider_configuration",
            Self::Settings => "settings",
        }
    }
}

/// Signatures agreed with a target: what the server held and what this device had locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSignatures {
    pub remote: String,
    pub local: String,
}

/// Begins the stored `remote_sig` of playlists whose signatures are about addresses as they may
/// leave this device. Older versions signed them as stored and as received, and recorded no format.
const SHAREABLE: &str = "2:";

/// The base of `domain` if it was recorded for `target`.
pub fn base(conn: &Connection, domain: SyncDomain, target: &str) -> Result<Option<SyncSignatures>> {
    Ok(conn
        .prepare_cached(
            "SELECT remote_sig, local_sig FROM sync_base WHERE domain = ?1 AND target = ?2",
        )?
        .query_row(params![domain.as_str(), target], |r| {
            let mut remote: String = r.get(0)?;
            if remote.starts_with(SHAREABLE) {
                remote.drain(..SHAREABLE.len());
            }
            Ok(SyncSignatures {
                remote,
                local: r.get(1)?,
            })
        })
        .optional()?)
}

/// Records the base of `domain`, replacing any base for another target. Playlists use
/// [`set_playlists_base`].
pub fn set_base(
    conn: &Connection,
    domain: SyncDomain,
    target: &str,
    remote: &str,
    local: &str,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO sync_base (domain, target, remote_sig, local_sig) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(domain) DO UPDATE SET target = excluded.target, remote_sig = excluded.remote_sig,
           local_sig = excluded.local_sig, had_pairs = 0",
    )?
    .execute(params![domain.as_str(), target, remote, local])?;
    Ok(())
}

/// Records the base of the playlists and whether either side had song pairs.
pub fn set_playlists_base(
    conn: &Connection,
    target: &str,
    base: &SyncSignatures,
    had_pairs: bool,
) -> Result<()> {
    set_base(
        conn,
        SyncDomain::Playlists,
        target,
        &format!("{SHAREABLE}{}", base.remote),
        &base.local,
    )?;
    conn.prepare_cached("UPDATE sync_base SET had_pairs = ?1 WHERE domain = ?2")?
        .execute(params![had_pairs, SyncDomain::Playlists.as_str()])?;
    Ok(())
}

/// Replaces what this device had in the base of the playlists. The rest of the base stays, also its
/// format, which `local` must have.
pub fn set_playlists_base_local(conn: &Connection, target: &str, local: &str) -> Result<()> {
    conn.prepare_cached("UPDATE sync_base SET local_sig = ?1 WHERE domain = ?2 AND target = ?3")?
        .execute(params![local, SyncDomain::Playlists.as_str(), target])?;
    Ok(())
}

/// Whether an older version recorded the base of the playlists, whose signatures can be about
/// addresses with credentials.
pub fn playlists_base_is_old(conn: &Connection, target: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM sync_base
             WHERE domain = ?1 AND target = ?2 AND substr(remote_sig, 1, length(?3)) != ?3)",
        )?
        .query_row(
            params![SyncDomain::Playlists.as_str(), target, SHAREABLE],
            |r| r.get(0),
        )?)
}

/// Whether the playlists agreed with `target` had song pairs.
pub fn playlists_base_had_pairs(conn: &Connection, target: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM sync_base
             WHERE domain = ?1 AND target = ?2 AND had_pairs != 0)",
        )?
        .query_row(params![SyncDomain::Playlists.as_str(), target], |r| {
            r.get(0)
        })?)
}

/// What the user said when both sides had changed the playlists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistAnswer {
    KeepLocal,
    UseServer,
    /// Not now. The same question is not asked again.
    Dismissed,
}

impl PlaylistAnswer {
    const fn as_str(self) -> &'static str {
        match self {
            Self::KeepLocal => "local",
            Self::UseServer => "server",
            Self::Dismissed => "dismissed",
        }
    }
}

/// Stands in place of a [`PlaylistAnswer`] for a question that has none, or none that still counts.
/// Without a meaning for [`playlist_answer`].
const OPEN: &str = "open";

/// The answer to the last playlist question of `target`, with the playlists it was about.
pub fn playlist_answer(
    conn: &Connection,
    target: &str,
) -> Result<Option<(SyncSignatures, PlaylistAnswer)>> {
    Ok(conn
        .prepare_cached(
            "SELECT remote_sig, local_sig, answer FROM sync_playlist_answer WHERE target = ?1",
        )?
        .query_row([target], |r| {
            let about = SyncSignatures {
                remote: r.get(0)?,
                local: r.get(1)?,
            };
            let answer: String = r.get(2)?;
            Ok((about, answer))
        })
        .optional()?
        .and_then(|(about, text)| {
            use PlaylistAnswer::{Dismissed, KeepLocal, UseServer};
            [KeepLocal, UseServer, Dismissed]
                .into_iter()
                .find(|answer| answer.as_str() == text)
                .map(|answer| (about, answer))
        }))
}

pub fn set_playlist_answer(
    conn: &Connection,
    target: &str,
    about: &SyncSignatures,
    answer: PlaylistAnswer,
) -> Result<()> {
    set_answer(conn, target, about, answer.as_str())
}

fn set_answer(conn: &Connection, target: &str, about: &SyncSignatures, answer: &str) -> Result<()> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO sync_playlist_answer (target, remote_sig, local_sig, answer)
         VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![target, about.remote, about.local, answer])?;
    Ok(())
}

/// Records that a question about these playlists waits for an answer, in place of an earlier one.
pub fn set_playlist_question(
    conn: &Connection,
    target: &str,
    about: &SyncSignatures,
) -> Result<()> {
    set_answer(conn, target, about, OPEN)
}

/// Whether a playlist question of `target` has come up and was not settled since, whatever was
/// answered.
pub fn playlist_question_unsettled(conn: &Connection, target: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM sync_playlist_answer WHERE target = ?1)")?
        .query_row([target], |r| r.get(0))?)
}

/// The question is settled.
pub fn clear_playlist_answer(conn: &Connection, target: &str) -> Result<()> {
    conn.prepare_cached("DELETE FROM sync_playlist_answer WHERE target = ?1")?
        .execute([target])?;
    Ok(())
}

/// The last server version seen for `target`.
pub fn version(conn: &Connection, target: &str) -> Result<Option<i64>> {
    Ok(conn
        .prepare_cached("SELECT version FROM sync_version WHERE target = ?1")?
        .query_row([target], |r| r.get(0))
        .optional()?)
}

pub fn record_version(conn: &Connection, target: &str, version: i64) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO sync_version (target, version) VALUES (?1, ?2)
         ON CONFLICT(target) DO UPDATE SET version = excluded.version",
    )?
    .execute(params![target, version])?;
    Ok(())
}

/// Whether the song pairs dropped by older app versions were already copied back from `target`
/// (`<server>#<account>`). Every account has its own server data.
pub fn pairs_restored(conn: &Connection, target: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM sync_pairs_restored WHERE target = ?1)")?
        .query_row([target], |r| r.get(0))?)
}

pub fn mark_pairs_restored(conn: &Connection, target: &str) -> Result<()> {
    conn.prepare_cached("INSERT OR IGNORE INTO sync_pairs_restored (target) VALUES (?1)")?
        .execute([target])?;
    Ok(())
}

/// Forgets the version and every base recorded for `target`.
pub fn clear_target(conn: &Connection, target: &str) -> Result<()> {
    in_tx(conn, |conn| {
        conn.execute("DELETE FROM sync_version WHERE target = ?1", [target])?;
        conn.execute("DELETE FROM sync_base WHERE target = ?1", [target])?;
        Ok(())
    })
}
