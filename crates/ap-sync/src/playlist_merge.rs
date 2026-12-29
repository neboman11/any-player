//! The one place that decides what happens to the playlists after the server was read: on
//! connecting, at the start, for an update notice, before an upload and for an answer.
//!
//! Local and remote stand for the signatures of both sides. In this order:
//!
//! | State | Step |
//! |---|---|
//! | Both sides hold the same playlists | [`Step::Agreed`] |
//! | Connecting to an account without playlists | [`Step::Upload`] |
//! | Answered for exactly these two: keep local | [`Step::Upload`] |
//! | Answered for exactly these two: use server | [`Step::Apply`] |
//! | Answered for exactly these two: not now | [`Step::Paused`] |
//! | Answered keep local, and the server has what was uploaded then | that is the new base, go on |
//! | Answered for others | the answer is void, go on as if the question were still open |
//! | The server lost all playlists | [`Step::Ask`] |
//! | Never agreed | [`Step::Apply`] without local playlists, else [`Step::Ask`] |
//! | Neither side changed since the base | [`Step::Unchanged`] |
//! | Only one side changed | [`Step::Upload`] or [`Step::Apply`] |
//! | Both changed | [`Step::Ask`]; without pairs on either side and in the base, and without an open question, a notice or a first upload gives [`Step::Upload`] |
//!
//! An answer stays stored until its step has succeeded, so an upload that failed, or whose reply
//! was lost, is decided the same way next time, also after a restart.
use crate::{field, pair_restore::restore_pairs};
use ap_library::{LibraryError, transfer::export_playlists_json_conn};
use ap_model::{json::JsonElement, signatures, wire::ConfigCustomPlaylist};
use ap_store::{
    StoreError, in_tx,
    rusqlite::Connection,
    sync_state::{self, PlaylistAnswer, SyncDomain, SyncSignatures},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Agreed,
    Unchanged,
    Apply,
    Upload,
    Ask,
    /// The user put this question off.
    Paused,
}

/// The playlists of the server.
#[derive(Clone)]
pub(crate) struct Remote {
    /// Without credentials in its addresses.
    pub playlists: JsonElement,
    pub signature: String,
    /// The signature with addresses as received, which older versions recorded.
    received: String,
    /// The signature as this device would write the same playlists, without fields that only repeat
    /// a default. For telling whether both sides are the same.
    rewritten: String,
}
impl Remote {
    /// A server without playlists has an empty list.
    pub fn of(snapshot: &JsonElement) -> Self {
        let received = field(snapshot, "playlists");
        let mut playlists = if received.as_array().is_some() {
            received.clone()
        } else {
            JsonElement::Array(vec![])
        };
        let received = signatures::playlists(Some(&playlists));
        strip_addresses(&mut playlists);
        let signature = signatures::playlists(Some(&playlists));
        Self {
            rewritten: rewrite(&playlists)
                .map_or_else(|| signature.clone(), |p| signatures::playlists(Some(&p))),
            signature,
            playlists,
            received,
        }
    }
    fn is_empty(&self) -> bool {
        self.playlists.as_array().is_some_and(<[_]>::is_empty)
    }
}

fn rewrite(playlists: &JsonElement) -> Option<JsonElement> {
    let mut entries: Vec<ConfigCustomPlaylist> =
        serde_json::from_str(&playlists.to_string()).ok()?;
    for entry in &mut entries {
        // An import numbers the rows again.
        entry.tracks.sort_by_key(|row| row.position);
        for (row, position) in entry.tracks.iter_mut().zip(0..) {
            row.position = position;
        }
        entry.union_sources.sort_by_key(|row| row.position);
        for (row, position) in entry.union_sources.iter_mut().zip(0..) {
            row.position = position;
        }
    }
    JsonElement::parse(&serde_json::to_string(&entries).ok()?).ok()
}

/// Removes credentials from every `image_url` of a playlists payload.
fn strip_addresses(value: &mut JsonElement) {
    match value {
        JsonElement::Array(items) => items.iter_mut().for_each(strip_addresses),
        JsonElement::Object(map) => {
            for (key, value) in map {
                match value {
                    JsonElement::String(url) if key.ends_with("url") => {
                        if let std::borrow::Cow::Owned(clean) = ap_model::strip_url_credentials(url)
                        {
                            *url = clean;
                        }
                    }
                    value => strip_addresses(value),
                }
            }
        }
        _ => {}
    }
}

/// How the server came to be read.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Occasion {
    /// An update notice or the first try to upload a change: the local edits are recent.
    pub recent: bool,
    /// Connecting to an account without data.
    pub seed: bool,
    /// A question is on the screen or was put off.
    pub asking: bool,
}

pub(crate) struct Decision {
    pub step: Step,
    /// What was compared, after the pair restore.
    pub compared: SyncSignatures,
    /// The answer that led to `step`.
    pub answer: Option<PlaylistAnswer>,
    pub local: JsonElement,
    /// Of the pair restore, for the user.
    pub warnings: Vec<String>,
}

pub(crate) fn has_pairs(playlists: &JsonElement) -> bool {
    let entries = playlists.as_array().unwrap_or_default();
    entries.iter().any(|entry| {
        let pairs = field(entry, "pairs").as_array();
        pairs.is_some_and(|pairs| !pairs.is_empty())
    })
}

pub(crate) fn local_playlists(conn: &Connection) -> ap_store::Result<(JsonElement, String)> {
    let local = export_playlists_json_conn(conn)
        .map_err(|error: LibraryError| StoreError::Invalid(error.to_string()))?;
    let signature = signatures::playlists(Some(&local));
    Ok((local, signature))
}

/// Records that `target` and this device agree.
pub(crate) fn agree(
    conn: &Connection,
    target: &str,
    base: &SyncSignatures,
    had_pairs: bool,
) -> ap_store::Result<()> {
    sync_state::set_playlists_base(conn, target, base, had_pairs)?;
    sync_state::clear_playlist_answer(conn, target)
}

/// Restores dropped pairs, decides and records what is settled by that alone. Runs in the caller's
/// transaction, which must also hold the import for [`Step::Apply`].
pub(crate) fn decide(
    conn: &Connection,
    target: &str,
    remote: &Remote,
    occasion: Occasion,
) -> ap_store::Result<Decision> {
    in_tx(conn, |conn| {
        let (_, before) = local_playlists(conn)?;
        let warnings = restore_pairs(conn, &remote.playlists, target)?;
        let (local, local_sig) = local_playlists(conn)?;
        let compared = SyncSignatures {
            remote: remote.signature.clone(),
            local: local_sig,
        };
        let remote_pairs = has_pairs(&remote.playlists);
        let mut answer = None;
        let step = if compared.local == compared.remote || compared.local == remote.rewritten {
            agree(conn, target, &compared, remote_pairs)?;
            Step::Agreed
        } else if occasion.seed && remote.is_empty() {
            // The base holds even if the first upload needs another try.
            let empty = SyncSignatures {
                remote: compared.remote.clone(),
                local: compared.remote.clone(),
            };
            agree(conn, target, &empty, false)?;
            Step::Upload
        } else {
            let mut asking = occasion.asking;
            match sync_state::playlist_answer(conn, target)? {
                Some((about, given))
                    if about.remote == compared.remote
                        && (about.local == before || about.local == compared.local) =>
                {
                    if about != compared {
                        // The restore is not a change by the user.
                        sync_state::set_playlist_answer(conn, target, &compared, given)?;
                    }
                    answer = Some(given);
                }
                Some((about, PlaylistAnswer::KeepLocal)) if about.local == compared.remote => {
                    let arrived = SyncSignatures {
                        remote: compared.remote.clone(),
                        local: compared.remote.clone(),
                    };
                    agree(conn, target, &arrived, remote_pairs)?;
                    asking = false;
                }
                Some(_) => {
                    sync_state::clear_playlist_answer(conn, target)?;
                    asking = true;
                }
                None => {}
            }
            match answer {
                Some(PlaylistAnswer::KeepLocal) => Step::Upload,
                Some(PlaylistAnswer::UseServer) => Step::Apply,
                Some(PlaylistAnswer::Dismissed) => Step::Paused,
                None => {
                    let base = known_base(conn, target, remote)?;
                    let paired = remote_pairs
                        || has_pairs(&local)
                        || sync_state::playlists_base_had_pairs(conn, target)?;
                    merge(
                        !local.as_array().unwrap_or_default().is_empty(),
                        remote.is_empty(),
                        &compared.local,
                        &compared.remote,
                        base.as_ref(),
                        occasion.recent && !paired && !asking,
                    )
                }
            }
        };
        Ok(Decision {
            step,
            compared,
            answer,
            local,
            warnings,
        })
    })
}

/// The base, moved to addresses without credentials if it was recorded with them.
fn known_base(
    conn: &Connection,
    target: &str,
    remote: &Remote,
) -> ap_store::Result<Option<SyncSignatures>> {
    let base = sync_state::base(conn, SyncDomain::Playlists, target)?;
    Ok(base.map(|base| {
        if base.remote == remote.received {
            SyncSignatures {
                remote: remote.signature.clone(),
                ..base
            }
        } else {
            base
        }
    }))
}

/// The last rows of the table: compares both sides with the base.
pub(crate) fn merge(
    local_nonempty: bool,
    remote_empty: bool,
    local: &str,
    remote: &str,
    base: Option<&SyncSignatures>,
    local_wins: bool,
) -> Step {
    if local_nonempty && remote_empty && base.is_none_or(|b| remote != b.remote) {
        return Step::Ask;
    }
    let Some(base) = base else {
        return if local_nonempty {
            Step::Ask
        } else {
            Step::Apply
        };
    };
    match (local != base.local, remote != base.remote) {
        (false, false) => Step::Unchanged,
        (false, true) => Step::Apply,
        (true, true) if !local_wins => Step::Ask,
        (true, _) => Step::Upload,
    }
}
