//! One-time copy of song pairs from a sync target (Android `PairRestore.kt`). App versions
//! without song pairs dropped them on import but recorded the playlists as in sync, so a normal
//! merge would never fetch them and the next upload would erase them.
use ap_library::{
    LibraryError,
    transfer::{
        export_playlists_json_conn, import_missing_pairs_conn, old_playlists_signature_conn,
    },
};
use ap_model::{json::JsonElement, signatures};
use ap_store::{
    StoreError, in_tx,
    rusqlite::Connection,
    sync_state::{self, SyncDomain},
};

/// Does nothing once `target`, an account on a server, is marked. Otherwise copies the pairs in
/// `playlists`, its current payload, into matching local playlists without replacing existing
/// links and marks it, all or nothing. Restored pairs alone do not count as a local
/// change; local edits from before the copy still do. Returns warnings for the user.
pub(crate) fn restore_pairs(
    conn: &Connection,
    playlists: &JsonElement,
    target: &str,
) -> ap_store::Result<Vec<String>> {
    in_tx(conn, |conn| {
        if sync_state::pairs_restored(conn, target)? {
            return Ok(vec![]);
        }
        let library_error = |error: LibraryError| StoreError::Invalid(error.to_string());
        // In the format of the base.
        let old = sync_state::playlists_base_is_old(conn, target)?;
        let local_signature = || {
            if old {
                old_playlists_signature_conn(conn)
            } else {
                export_playlists_json_conn(conn).map(|local| signatures::playlists(Some(&local)))
            }
            .map_err(library_error)
        };
        let before = local_signature()?;
        let warnings = import_missing_pairs_conn(conn, playlists).map_err(library_error)?;
        if let Some(base) = sync_state::base(conn, SyncDomain::Playlists, target)?
            && base.local == before
        {
            sync_state::set_playlists_base_local(conn, target, &local_signature()?)?;
        }
        sync_state::mark_pairs_restored(conn, target)?;
        Ok(warnings)
    })
}
