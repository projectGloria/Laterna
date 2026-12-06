//! Watch history, preferences and what plugins store, in SQLite.
//!
//! One thread owns the only connection, so that disk writes never hold up the window or the
//! player. Other threads talk to it through a [`Storage`] handle. Without a usable database,
//! playback carries on with nothing remembered.

use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded, unbounded};
use rusqlite::{Connection, OptionalExtension, params};
use tracing::{debug, error, info, warn};

/// How long a caller waits for an answer before going on without one.
const REPLY_TIMEOUT: Duration = Duration::from_secs(1);
/// Positions closer to the start than this aren't worth resuming from.
const RESUME_MIN_SECONDS: f64 = 5.0;
/// Positions in the last 5% of a file, at most this long, count as finished.
const FINISHED_MARGIN_MAX_SECONDS: f64 = 120.0;
/// The schema version this build writes, kept in `PRAGMA user_version`.
const SCHEMA_VERSION: i32 = 3;

/// Where playback of a file stands.
#[derive(Clone, Debug, PartialEq)]
pub struct Progress {
    pub path: String,
    pub title: Option<String>,
    pub position: f64,
    pub duration: Option<f64>,
    /// Playback reached the end.
    pub ended: bool,
}

/// One row of the watch history.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEntry {
    pub path: String,
    pub title: Option<String>,
    pub position: Option<f64>,
    pub duration: Option<f64>,
    /// Unix timestamp in seconds.
    pub last_played: i64,
}

enum Command {
    Progress(Progress),
    ResumePoint {
        path: String,
        reply: Sender<Option<f64>>,
    },
    RecentHistory {
        limit: usize,
        reply: Sender<Option<Vec<HistoryEntry>>>,
    },
    RemoveHistory {
        path: String,
    },
    Preference {
        key: &'static str,
        reply: Sender<Option<String>>,
    },
    SetPreference {
        key: &'static str,
        value: String,
    },
    PluginData {
        plugin: String,
        reply: Sender<Option<Vec<(String, String)>>>,
    },
    /// `None` removes the key.
    SetPluginValue {
        plugin: String,
        key: String,
        value: Option<String>,
    },
    ClearPluginData {
        plugin: String,
    },
    Close,
}

/// Sends requests to the storage thread. Cheap to clone, and usable from any thread.
#[derive(Clone)]
pub struct Storage {
    commands: Sender<Command>,
}

/// Joins the storage thread.
pub struct StorageThread(Option<JoinHandle<()>>);

impl Storage {
    pub fn spawn() -> std::io::Result<(Self, StorageThread)> {
        let (commands, receiver) = unbounded();
        let thread = thread::Builder::new()
            .name("storage".into())
            .spawn(move || storage_thread(&receiver))?;
        Ok((Self { commands }, StorageThread(Some(thread))))
    }

    pub fn save_progress(&self, progress: Progress) {
        self.send(Command::Progress(progress));
    }

    /// Where to start `path`, if it was left partway through.
    pub fn resume_point(&self, path: &str) -> Option<f64> {
        self.ask(|reply| Command::ResumePoint {
            path: path.to_owned(),
            reply,
        })
    }

    /// Most recently played items, newest first.
    pub fn recent_history(&self, limit: usize) -> Vec<HistoryEntry> {
        self.ask(|reply| Command::RecentHistory { limit, reply })
            .unwrap_or_default()
    }

    /// Deletes one item from the watch history.
    pub fn remove_history(&self, path: &str) {
        self.send(Command::RemoveHistory {
            path: path.to_owned(),
        });
    }

    pub fn preference(&self, key: &'static str) -> Option<String> {
        self.ask(|reply| Command::Preference { key, reply })
    }

    pub fn set_preference(&self, key: &'static str, value: String) {
        self.send(Command::SetPreference { key, value });
    }

    /// Everything a plugin has stored, as keys and values.
    pub fn plugin_data(&self, plugin: &str) -> Option<Vec<(String, String)>> {
        self.ask(|reply| Command::PluginData {
            plugin: plugin.to_owned(),
            reply,
        })
    }

    pub fn set_plugin_value(&self, plugin: &str, key: String, value: Option<String>) {
        self.send(Command::SetPluginValue {
            plugin: plugin.to_owned(),
            key,
            value,
        });
    }

    pub fn clear_plugin_data(&self, plugin: &str) {
        self.send(Command::ClearPluginData {
            plugin: plugin.to_owned(),
        });
    }

    /// Has the storage thread finish what was sent before, then close the database.
    pub fn close(&self) {
        self.send(Command::Close);
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            warn!("storage request dropped: the storage thread has stopped");
        }
    }

    fn ask<T>(&self, command: impl FnOnce(Sender<Option<T>>) -> Command) -> Option<T> {
        let (reply, answer) = bounded(1);
        self.send(command(reply));
        match answer.recv_timeout(REPLY_TIMEOUT) {
            Ok(value) => value,
            Err(RecvTimeoutError::Timeout) => {
                warn!("the storage thread didn't answer in time");
                None
            }
            // It dropped the request, having no database.
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }
}

impl StorageThread {
    /// Waits for the thread. Call [`Storage::close`] first.
    pub fn join(mut self) {
        if let Some(thread) = self.0.take()
            && thread.join().is_err()
        {
            error!("the storage thread panicked");
        }
    }
}

fn storage_thread(commands: &Receiver<Command>) {
    let db = database_path().and_then(|path| match open(&path) {
        Ok(db) => {
            info!(
                "storage: {} (SQLite {})",
                path.display(),
                rusqlite::version()
            );
            Some(db)
        }
        Err(err) => {
            error!(
                "could not open {}, nothing will be remembered: {err}",
                path.display()
            );
            None
        }
    });
    for command in commands {
        if matches!(command, Command::Close) {
            break;
        }
        // Without a database, requests are dropped, and callers see no answer.
        if let Some(db) = &db
            && let Err(err) = execute(db, command)
        {
            error!("storage: {err}");
        }
    }
    if let Some(db) = db
        && let Err((_, err)) = db.close()
    {
        error!("could not close the database: {err}");
    }
    debug!("storage thread finished");
}

/// `LATERNA_DB` if set, otherwise `laterna.db` in a Laterna folder in local app data.
fn database_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LATERNA_DB") {
        return Some(path.into());
    }
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        error!("LOCALAPPDATA isn't set, nothing will be remembered");
        return None;
    };
    Some(PathBuf::from(local).join("Laterna").join("laterna.db"))
}

/// Disk path for a history item's cached thumbnail (`%LOCALAPPDATA%\Laterna\thumbs\<hash>.jpg`).
pub fn history_thumb_path(key: &str) -> Option<PathBuf> {
    let dir = database_path()?.parent()?.join("thumbs");
    let hash = fnv1a_nocase(key);
    Some(dir.join(format!("{hash:016x}.jpg")))
}

/// Stable 64-bit FNV-1a hash (ASCII case-insensitive to match SQLite `COLLATE NOCASE`).
fn fnv1a_nocase(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte.to_ascii_lowercase());
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn open(path: &std::path::Path) -> rusqlite::Result<Connection> {
    if let Some(folder) = path.parent()
        && let Err(err) = std::fs::create_dir_all(folder)
    {
        // Opening reports the problem, if there is one.
        warn!("could not create {}: {err}", folder.display());
    }
    let db = Connection::open(path)?;
    // Another instance may be writing at the same moment.
    db.busy_timeout(Duration::from_secs(2))?;
    let mode: String = db.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        warn!("the database uses journal mode {mode}, not WAL");
    }
    // In WAL mode this is still safe against corruption, and commits don't wait for the disk.
    db.pragma_update(None, "synchronous", "NORMAL")?;
    migrate(&db)?;
    Ok(db)
}

fn migrate(db: &Connection) -> rusqlite::Result<()> {
    let version: i32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        warn!("the database is from a newer Laterna (schema {version}), using it as it is");
        return Ok(());
    }
    if version < 1 {
        db.execute_batch(
            "BEGIN;
             CREATE TABLE history (
                 path TEXT PRIMARY KEY COLLATE NOCASE,
                 -- Where to resume, in seconds. NULL starts from the beginning.
                 position REAL,
                 duration REAL,
                 -- Unix time, in seconds.
                 last_played INTEGER NOT NULL
             );
             CREATE INDEX history_last_played ON history (last_played);
             CREATE TABLE preferences (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             PRAGMA user_version = 1;
             COMMIT;",
        )?;
        info!("created the database schema");
    }
    if version < 2 {
        db.execute_batch(
            "BEGIN;
             -- Keyed by the plugin's file name. Values are JSON.
             CREATE TABLE plugin_data (
                 plugin TEXT NOT NULL,
                 key TEXT NOT NULL,
                 value TEXT NOT NULL,
                 PRIMARY KEY (plugin, key)
             ) WITHOUT ROWID;
             PRAGMA user_version = 2;
             COMMIT;",
        )?;
        info!("added plugin storage to the database");
    }
    if version < 3 {
        let has_title = db
            .prepare("PRAGMA table_info(history)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .any(|name| name.as_deref() == Ok("title"));
        if !has_title {
            db.execute("ALTER TABLE history ADD COLUMN title TEXT", [])?;
        }
        db.pragma_update(None, "user_version", 3)?;
        info!("added title column to history");
    }
    Ok(())
}

fn execute(db: &Connection, command: Command) -> rusqlite::Result<()> {
    match command {
        Command::Progress(progress) => {
            let resume = resume_point(&progress);
            let title = progress
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty());
            debug!(path = progress.path, ?resume, "saving progress");
            db.prepare_cached(
                "INSERT INTO history (path, title, position, duration, last_played)
                 VALUES (?1, ?2, ?3, ?4, unixepoch())
                 ON CONFLICT (path) DO UPDATE SET
                     title = coalesce(excluded.title, title),
                     position = excluded.position,
                     duration = coalesce(excluded.duration, duration),
                     last_played = excluded.last_played",
            )?
            .execute(params![progress.path, title, resume, progress.duration])?;
        }
        Command::ResumePoint { path, reply } => {
            let position = db
                .prepare_cached("SELECT position FROM history WHERE path = ?1")?
                .query_row([&path], |row| row.get::<_, Option<f64>>(0))
                .optional()?
                .flatten();
            let _ = reply.send(position);
        }
        Command::RecentHistory { limit, reply } => {
            let entries = db
                .prepare_cached(
                    "SELECT path, title, position, duration, last_played
                     FROM history
                     ORDER BY last_played DESC
                     LIMIT ?1",
                )?
                .query_map([limit as i64], |row| {
                    Ok(HistoryEntry {
                        path: row.get(0)?,
                        title: row.get(1)?,
                        position: row.get(2)?,
                        duration: row.get(3)?,
                        last_played: row.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let _ = reply.send(Some(entries));
        }
        Command::RemoveHistory { path } => {
            db.prepare_cached("DELETE FROM history WHERE path = ?1")?
                .execute([&path])?;
        }
        Command::Preference { key, reply } => {
            let value = db
                .prepare_cached("SELECT value FROM preferences WHERE key = ?1")?
                .query_row([key], |row| row.get(0))
                .optional()?;
            let _ = reply.send(value);
        }
        Command::SetPreference { key, value } => {
            db.prepare_cached(
                "INSERT INTO preferences (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            )?
            .execute([key, &value])?;
        }
        Command::PluginData { plugin, reply } => {
            let data = db
                .prepare_cached("SELECT key, value FROM plugin_data WHERE plugin = ?1")?
                .query_map([&plugin], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let _ = reply.send(Some(data));
        }
        Command::SetPluginValue {
            plugin,
            key,
            value: Some(value),
        } => {
            db.prepare_cached(
                "INSERT INTO plugin_data (plugin, key, value) VALUES (?1, ?2, ?3)
                 ON CONFLICT (plugin, key) DO UPDATE SET value = excluded.value",
            )?
            .execute([&plugin, &key, &value])?;
        }
        Command::SetPluginValue {
            plugin,
            key,
            value: None,
        } => {
            db.prepare_cached("DELETE FROM plugin_data WHERE plugin = ?1 AND key = ?2")?
                .execute([&plugin, &key])?;
        }
        Command::ClearPluginData { plugin } => {
            db.prepare_cached("DELETE FROM plugin_data WHERE plugin = ?1")?
                .execute([&plugin])?;
        }
        Command::Close => {}
    }
    Ok(())
}

/// Where to pick `progress` up again: `None` near the start, at the end, or close to it.
fn resume_point(progress: &Progress) -> Option<f64> {
    let position = progress.position;
    if progress.ended || !position.is_finite() || position < RESUME_MIN_SECONDS {
        return None;
    }
    if let Some(duration) = progress.duration.filter(|d| d.is_finite() && *d > 0.0) {
        let margin = (duration * 0.05).min(FINISHED_MARGIN_MAX_SECONDS);
        if duration - position <= margin {
            return None;
        }
    }
    Some(position)
}

/// Integers as text, for preferences.
pub fn encode_ints(values: &[i32]) -> String {
    values
        .iter()
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The reverse of [`encode_ints`], if `text` holds exactly `N` integers.
pub fn decode_ints<const N: usize>(text: &str) -> Option<[i32; N]> {
    let mut values = [0; N];
    let mut parts = text.split_whitespace();
    for value in &mut values {
        *value = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(position: f64, duration: Option<f64>, ended: bool) -> Progress {
        Progress {
            path: String::from("C:\\a.mkv"),
            title: Some(String::from("Example")),
            position,
            duration,
            ended,
        }
    }

    #[test]
    fn resumes_only_partway_through() {
        assert_eq!(
            resume_point(&progress(600.0, Some(7200.0), false)),
            Some(600.0)
        );
        assert_eq!(resume_point(&progress(600.0, None, false)), Some(600.0));
        assert_eq!(resume_point(&progress(4.0, Some(7200.0), false)), None);
        assert_eq!(resume_point(&progress(600.0, Some(7200.0), true)), None);
        // The margin is 5%, at most two minutes.
        assert_eq!(
            resume_point(&progress(7079.0, Some(7200.0), false)),
            Some(7079.0)
        );
        assert_eq!(resume_point(&progress(7081.0, Some(7200.0), false)), None);
        assert_eq!(
            resume_point(&progress(94.0, Some(100.0), false)),
            Some(94.0)
        );
        assert_eq!(resume_point(&progress(96.0, Some(100.0), false)), None);
        assert_eq!(resume_point(&progress(f64::NAN, Some(100.0), false)), None);
    }

    #[test]
    fn ints_round_trip() {
        assert_eq!(encode_ints(&[-8, 0, 1936, 1031]), "-8 0 1936 1031");
        assert_eq!(
            decode_ints::<4>("-8 0 1936 1031"),
            Some([-8, 0, 1936, 1031])
        );
        assert_eq!(decode_ints::<4>("1 2 3"), None);
        assert_eq!(decode_ints::<2>("1 2 3"), None);
        assert_eq!(decode_ints::<1>("x"), None);
    }

    #[test]
    fn database_keeps_history_and_preferences() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        migrate(&db)?;
        let (reply, answer) = bounded(1);
        execute(&db, Command::Progress(progress(600.0, Some(7200.0), false)))?;
        // Paths compare without regard to case, as Windows does.
        execute(
            &db,
            Command::ResumePoint {
                path: String::from("c:\\A.MKV"),
                reply: reply.clone(),
            },
        )?;
        assert_eq!(answer.try_recv(), Ok(Some(600.0)));
        // Reaching the end starts the file over next time.
        execute(&db, Command::Progress(progress(7200.0, None, true)))?;
        execute(
            &db,
            Command::ResumePoint {
                path: String::from("C:\\a.mkv"),
                reply,
            },
        )?;
        assert_eq!(answer.try_recv(), Ok(None));

        let (reply, answer) = bounded(1);
        execute(
            &db,
            Command::SetPreference {
                key: "k",
                value: String::from("1"),
            },
        )?;
        execute(
            &db,
            Command::SetPreference {
                key: "k",
                value: String::from("2"),
            },
        )?;
        execute(&db, Command::Preference { key: "k", reply })?;
        assert_eq!(answer.try_recv(), Ok(Some(String::from("2"))));
        Ok(())
    }

    #[test]
    fn upgrades_a_version_1_database() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        migrate(&db)?;
        db.execute_batch("DROP TABLE plugin_data; PRAGMA user_version = 1;")?;
        execute(
            &db,
            Command::SetPreference {
                key: "k",
                value: "kept".into(),
            },
        )?;
        migrate(&db)?;
        let version: i32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        assert_eq!(version, SCHEMA_VERSION);
        let (reply, answer) = bounded(1);
        execute(&db, Command::Preference { key: "k", reply })?;
        assert_eq!(answer.try_recv(), Ok(Some(String::from("kept"))));
        execute(
            &db,
            Command::SetPluginValue {
                plugin: "a.js".into(),
                key: "x".into(),
                value: Some("1".into()),
            },
        )?;
        Ok(())
    }

    #[test]
    fn plugins_keep_their_own_data() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        migrate(&db)?;
        let set = |plugin: &str, key: &str, value: Option<&str>| Command::SetPluginValue {
            plugin: plugin.into(),
            key: key.into(),
            value: value.map(String::from),
        };
        execute(&db, set("a.js", "x", Some("1")))?;
        execute(&db, set("a.js", "x", Some("2")))?;
        execute(&db, set("a.js", "y", Some("\"y\"")))?;
        execute(&db, set("a.js", "y", None))?;
        execute(&db, set("b.js", "x", Some("3")))?;
        let data = |plugin: &str| -> rusqlite::Result<Option<Vec<(String, String)>>> {
            let (reply, answer) = bounded(1);
            execute(
                &db,
                Command::PluginData {
                    plugin: plugin.into(),
                    reply,
                },
            )?;
            Ok(answer.try_recv().ok().flatten())
        };
        assert_eq!(data("a.js")?, Some(vec![("x".into(), "2".into())]));
        assert_eq!(data("b.js")?, Some(vec![("x".into(), "3".into())]));
        execute(
            &db,
            Command::ClearPluginData {
                plugin: "a.js".into(),
            },
        )?;
        assert_eq!(data("a.js")?, Some(vec![]));
        assert_eq!(data("b.js")?, Some(vec![("x".into(), "3".into())]));
        Ok(())
    }
}
