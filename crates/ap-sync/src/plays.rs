//! The listening-history outbox is independent of snapshot sync and domain selection.
use std::time::Duration;

use ap_model::{SourceType, credentials::share_in_place, wire::PlaysUpload};
use ap_store::{Db, Secrets, SettingsStore, play_outbox, secrets::SecretAccount};
use tokio::{
    sync::Notify,
    time::{Instant, sleep_until},
};

use crate::{Result, SyncClient, SyncTarget, client::PlayUpload};

const MIN_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// Drain finalized rows at startup and whenever a play is finalized or credentials change.
/// Cancelling this task is safe: retries use the same IDs and deletes are transactional.
pub async fn upload_plays(
    db: &Db,
    settings: &SettingsStore,
    secrets: &Secrets,
    ready: &Notify,
) -> Result<()> {
    let client = SyncClient::for_plays()?;
    let mut settings = settings.subscribe();
    let mut secrets = secrets.subscribe();
    let mut config = None;
    let mut due = None;
    let mut backoff = MIN_BACKOFF;
    loop {
        let current = {
            let settings = settings.borrow_and_update();
            let secrets = secrets.borrow_and_update();
            let token = secrets.get(SecretAccount::SyncToken);
            secrets
                .loaded
                .then(|| (settings.sync.clone(), token.map(str::to_owned)))
        };
        let next = current.as_ref().map(|(s, token)| {
            (
                SyncTarget::new(&s.server_target, token.as_deref().unwrap_or_default()),
                s.client_id.as_str(),
            )
        });
        if config
            .as_ref()
            .map(|(t, id): &(SyncTarget, String)| (t, id.as_str()))
            != next.as_ref().map(|(t, id)| (t, *id))
        {
            config = next.map(|(t, id)| (t, id.to_owned()));
            due = Some(Instant::now());
            backoff = MIN_BACKOFF;
        }
        let configured = config.as_ref().filter(|(t, _)| !t.server_target.is_empty());
        if let (Some((target, id)), Some(at)) = (configured, due)
            && at <= Instant::now()
        {
            let (snapshot, token) = current.as_ref().expect("configured");
            let attempt = tokio::select! {
                result = upload_batch(&client, db, target, id) => result,
                change = settings.wait_for(|s| s.sync.server_target != snapshot.server_target || s.sync.client_id != snapshot.client_id) => {
                    if change.is_err() { return Ok(()); }
                    continue;
                },
                change = secrets.wait_for(|s| s.get(SecretAccount::SyncToken) != token.as_deref()) => {
                    if change.is_err() { return Ok(()); }
                    continue;
                },
            };
            match attempt {
                Ok(Attempt::Empty) => due = None,
                Ok(Attempt::Progress) => {
                    due = Some(Instant::now());
                    backoff = MIN_BACKOFF;
                }
                Ok(Attempt::Retry) | Err(_) => {
                    due = Some(Instant::now() + backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
            continue;
        }
        tokio::select! {
            () = ready.notified() => { due.get_or_insert_with(Instant::now); }
            change = settings.changed() => { if change.is_err() { return Ok(()); } }
            change = secrets.changed() => { if change.is_err() { return Ok(()); } }
            () = sleep_until(due.unwrap_or_else(Instant::now)), if configured.is_some() && due.is_some() => {}
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Attempt {
    Empty,
    Progress,
    Retry,
}

async fn upload_batch(
    client: &SyncClient,
    db: &Db,
    target: &SyncTarget,
    client_id: &str,
) -> Result<Attempt> {
    if target.server_target.is_empty() {
        return Ok(Attempt::Empty);
    }
    let mut batch = db.read(play_outbox::batch).await?;
    if batch.is_empty() {
        return Ok(Attempt::Empty);
    }
    for play in &mut batch {
        // Older versions stored addresses with credentials.
        let media_server = matches!(play.source, SourceType::Jellyfin | SourceType::Plex);
        share_in_place(&mut play.image_url, media_server);
    }
    let mut pending = vec![batch.as_slice()];
    let mut outcome = Attempt::Progress;
    while let Some(plays) = pending.pop() {
        match client
            .post_plays(target, PlaysUpload { client_id, plays })
            .await?
        {
            PlayUpload::Accepted | PlayUpload::BadRequest => {
                let ids = plays.iter().map(|play| play.id.clone()).collect::<Vec<_>>();
                db.call(move |conn| play_outbox::remove(conn, &ids)).await?;
            }
            PlayUpload::Split if plays.len() > 1 => {
                let (left, right) = plays.split_at(plays.len() / 2);
                pending.extend([right, left]);
            }
            PlayUpload::Split => outcome = Attempt::Retry,
            PlayUpload::Retry => return Ok(Attempt::Retry),
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests;
