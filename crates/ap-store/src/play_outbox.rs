//! Unfinished plays retain their last checkpoint; only finalized rows can be uploaded.
use ap_model::wire::Play;
use rusqlite::{Connection, params};

use crate::{Result, in_tx};

const BATCH_SIZE: i32 = 200;

pub fn save(conn: &Connection, play: &Play, finalized: bool) -> Result<()> {
    conn.execute(
        "INSERT INTO play_outbox (id, play_json, finalized) VALUES (?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET play_json = excluded.play_json, finalized = excluded.finalized",
        params![play.id, serde_json::to_string(play)?, finalized],
    )?;
    Ok(())
}

/// Finalize a crashed process's last checkpoints using their saved end times, not restart time.
pub fn recover(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE play_outbox SET finalized = 1 WHERE finalized = 0",
        [],
    )?;
    Ok(())
}

pub fn batch(conn: &Connection) -> Result<Vec<Play>> {
    let mut statement = conn
        .prepare("SELECT play_json FROM play_outbox WHERE finalized = 1 ORDER BY rowid LIMIT ?1")?;
    let mut rows = statement.query([BATCH_SIZE])?;
    let mut batch = Vec::new();
    while let Some(row) = rows.next()? {
        batch.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
    }
    Ok(batch)
}

pub fn remove(conn: &Connection, ids: &[String]) -> Result<()> {
    in_tx(conn, |c| {
        let mut delete = c.prepare("DELETE FROM play_outbox WHERE id = ?1 AND finalized = 1")?;
        for id in ids {
            delete.execute([id])?;
        }
        Ok(())
    })
}
