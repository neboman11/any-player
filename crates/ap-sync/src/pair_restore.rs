//! One-time copy of song pairs from a sync server (Android `PairRestore.kt`). App versions
//! without song pairs dropped them on import but recorded the playlists as in sync, so a normal
//! merge would never fetch them and the next upload would erase them.
use ap_library::{
    LibraryError,
    transfer::{export_playlists_json_conn, import_missing_pairs_conn},
};
use ap_model::{json::JsonElement, signatures};
use ap_store::{
    StoreError, in_tx,
    rusqlite::Connection,
    sync_state::{self, SyncDomain},
};

/// Does nothing once the server of `target` is marked. Otherwise copies the pairs in `playlists`,
/// the server's current payload, into local playlists without any and marks the server, all or
/// nothing. The copied pairs are part of the agreed state, so they do not count as a local
/// change; local edits from before the copy still do.
pub(crate) fn restore_pairs(
    conn: &Connection,
    playlists: &JsonElement,
    target: &str,
) -> ap_store::Result<()> {
    in_tx(conn, |conn| {
        if sync_state::pairs_restored(conn, target)? {
            return Ok(());
        }
        let library_error = |error: LibraryError| StoreError::Invalid(error.to_string());
        let local_signature = || {
            export_playlists_json_conn(conn)
                .map(|local| signatures::playlists(Some(&local)))
                .map_err(library_error)
        };
        let before = local_signature()?;
        import_missing_pairs_conn(conn, playlists).map_err(library_error)?;
        if let Some(base) = sync_state::base(conn, SyncDomain::Playlists, target)?
            && base.local == before
        {
            sync_state::set_base(
                conn,
                SyncDomain::Playlists,
                target,
                &base.remote,
                &local_signature()?,
            )?;
        }
        sync_state::mark_pairs_restored(conn, target)
    })
}
