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
/// Must exceed SQLite's `busy_timeout` (2s) so contended reads don't spuriously time out as `None`.
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);
/// Maximum number of decoded RGBA avatars/thumbnails retained in SQLite `image_cache`.
const MAX_IMAGE_CACHE_ROWS: i64 = 256;
/// Positions closer to the start than this aren't worth resuming from.
const RESUME_MIN_SECONDS: f64 = 5.0;
/// Positions in the last 5% of a file, at most this long, count as finished.
const FINISHED_MARGIN_MAX_SECONDS: f64 = 120.0;
/// The schema version this build writes, kept in `PRAGMA user_version`.
const SCHEMA_VERSION: i32 = 7;

/// Lifetime channel points & watch time earned via Laterna for one channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelPointsRecord {
    pub site_id: i32,
    pub channel: String,
    pub total_points: u32,
    pub watch_secs: u64,
    pub last_updated: i64,
}

/// Decoded RGBA image persisted in SQLite `image_cache`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Where playback of a file stands.
#[derive(Clone, Debug, PartialEq)]
pub struct Progress {
    pub path: String,
    pub title: Option<String>,
    pub channel: Option<String>,
    pub channel_id: Option<String>,
    pub position: f64,
    pub duration: Option<f64>,
    /// Playback reached the end.
    pub ended: bool,
    pub is_personal: bool,
}

/// One row of the watch history.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEntry {
    pub path: String,
    pub title: Option<String>,
    pub channel: Option<String>,
    pub channel_id: Option<String>,
    pub position: Option<f64>,
    pub duration: Option<f64>,
    /// Unix timestamp in seconds.
    pub last_played: i64,
    pub is_personal: bool,
}

enum Command {
    Progress(Progress),
    /// Inserts or refreshes metadata/timestamp without clobbering an existing resume `position`.
    TouchHistory(Progress),
    ResumePoint {
        path: String,
        reply: Sender<Option<f64>>,
    },
    RecentHistory {
        limit: usize,
        personal: bool,
        reply: Sender<Option<Vec<HistoryEntry>>>,
    },
    AllHistory {
        include_personal: bool,
        reply: Sender<Option<Vec<HistoryEntry>>>,
    },
    HistoryEntryByPath {
        path: String,
        reply: Sender<Option<Option<HistoryEntry>>>,
    },
    UpdateHistoryItem {
        path: String,
        title: Option<String>,
        channel: Option<String>,
        custom_title: bool,
    },
    SetHistoryPersonal {
        path: String,
        personal: bool,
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
    AddChannelPoints {
        site_id: i32,
        channel: String,
        delta: u32,
    },
    AddChannelWatchSecs {
        site_id: i32,
        channel: String,
        delta_secs: u64,
    },
    #[allow(dead_code)]
    ChannelStats {
        site_id: i32,
        channel: String,
        reply: Sender<Option<(u32, u64)>>,
    },
    AllChannelPoints {
        reply: Sender<Option<Vec<ChannelPointsRecord>>>,
    },
    CachedImage {
        key: String,
        reply: Sender<Option<Option<CachedImage>>>,
    },
    /// Remembers the file of a finished download.
    AddDownload {
        page: String,
        quality: String,
        file: String,
    },
    /// The qualities and files of a page's video, newest first.
    Downloads {
        page: String,
        reply: Sender<Option<Vec<(String, String)>>>,
    },
    SaveCachedImage {
        key: String,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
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

    /// Inserts or refreshes a history entry on load without overwriting an existing resume point.
    pub fn touch_history(&self, progress: Progress) {
        self.send(Command::TouchHistory(progress));
    }

    /// Where to start `path`, if it was left partway through.
    pub fn resume_point(&self, path: &str) -> Option<f64> {
        self.ask(|reply| Command::ResumePoint {
            path: path.to_owned(),
            reply,
        })
    }

    /// Most recently played non-personal items, newest first.
    pub fn recent_history(&self, limit: usize) -> Vec<HistoryEntry> {
        self.ask(|reply| Command::RecentHistory {
            limit,
            personal: false,
            reply,
        })
        .unwrap_or_default()
    }

    /// Most recently played personal items, newest first.
    pub fn recent_personal_history(&self, limit: usize) -> Vec<HistoryEntry> {
        self.ask(|reply| Command::RecentHistory {
            limit,
            personal: true,
            reply,
        })
        .unwrap_or_default()
    }

    /// All history rows for Smart Search (`Ctrl+F`).
    pub fn all_history(&self, include_personal: bool) -> Vec<HistoryEntry> {
        self.ask(|reply| Command::AllHistory {
            include_personal,
            reply,
        })
        .unwrap_or_default()
    }

    /// Looks up a single history row by its path/URL.
    pub fn history_entry(&self, path: &str) -> Option<HistoryEntry> {
        self.ask(|reply| Command::HistoryEntryByPath {
            path: path.to_owned(),
            reply,
        })
        .flatten()
    }

    /// Updates a history item's title/channel metadata.
    pub fn update_history_item(
        &self,
        path: &str,
        title: Option<String>,
        channel: Option<String>,
        custom_title: bool,
    ) {
        self.send(Command::UpdateHistoryItem {
            path: path.to_owned(),
            title,
            channel,
            custom_title,
        });
    }

    /// Moves a history item into or out of Personal History.
    pub fn set_history_personal(&self, path: &str, personal: bool) {
        self.send(Command::SetHistoryPersonal {
            path: path.to_owned(),
            personal,
        });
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

    pub fn add_channel_points(&self, site_id: i32, channel: &str, delta: u32) {
        if delta == 0 || channel.trim().is_empty() {
            return;
        }
        self.send(Command::AddChannelPoints {
            site_id,
            channel: channel.trim().to_ascii_lowercase(),
            delta,
        });
    }

    pub fn add_channel_watch_secs(&self, site_id: i32, channel: &str, delta_secs: u64) {
        if delta_secs == 0 || channel.trim().is_empty() {
            return;
        }
        self.send(Command::AddChannelWatchSecs {
            site_id,
            channel: channel.trim().to_ascii_lowercase(),
            delta_secs,
        });
    }

    #[allow(dead_code)]
    pub fn channel_stats(&self, site_id: i32, channel: &str) -> (u32, u64) {
        self.ask(|reply| Command::ChannelStats {
            site_id,
            channel: channel.trim().to_ascii_lowercase(),
            reply,
        })
        .unwrap_or((0, 0))
    }

    pub fn all_channel_points(&self) -> Vec<ChannelPointsRecord> {
        self.ask(|reply| Command::AllChannelPoints { reply })
            .unwrap_or_default()
    }

    pub fn cached_image(&self, key: &str) -> Option<CachedImage> {
        self.ask(|reply| Command::CachedImage {
            key: key.to_owned(),
            reply,
        })
        .flatten()
    }

    pub fn save_cached_image(&self, key: &str, width: u32, height: u32, rgba: Vec<u8>) {
        if !valid_rgba_len(width, height, rgba.len()) {
            return;
        }
        self.send(Command::SaveCachedImage {
            key: key.to_owned(),
            width,
            height,
            rgba,
        });
    }

    pub fn add_download(&self, page: &str, quality: String, file: String) {
        self.send(Command::AddDownload {
            page: page.to_owned(),
            quality,
            file,
        });
    }

    /// The qualities and files that were downloaded of a page's video, newest first. The files may
    /// be gone by now.
    pub fn downloads(&self, page: &str) -> Vec<(String, String)> {
        self.ask(|reply| Command::Downloads {
            page: page.to_owned(),
            reply,
        })
        .unwrap_or_default()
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
    if let Some(path) = crate::config::environment("LATERNA_DB") {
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
        let tx = db.unchecked_transaction()?;
        let has_title = tx
            .prepare("PRAGMA table_info(history)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .any(|name| name.as_deref() == Ok("title"));
        if !has_title {
            tx.execute("ALTER TABLE history ADD COLUMN title TEXT", [])?;
        }
        tx.pragma_update(None, "user_version", 3)?;
        tx.commit()?;
        info!("added title column to history");
    }
    if version < 4 {
        let tx = db.unchecked_transaction()?;
        let existing: Vec<String> = tx
            .prepare("PRAGMA table_info(history)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(Result::ok)
            .collect();
        for (col, ddl) in [
            ("channel", "ALTER TABLE history ADD COLUMN channel TEXT"),
            (
                "channel_id",
                "ALTER TABLE history ADD COLUMN channel_id TEXT",
            ),
            (
                "custom_title",
                "ALTER TABLE history ADD COLUMN custom_title INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "is_personal",
                "ALTER TABLE history ADD COLUMN is_personal INTEGER NOT NULL DEFAULT 0",
            ),
        ] {
            if !existing.iter().any(|name| name == col) {
                tx.execute(ddl, [])?;
            }
        }
        tx.pragma_update(None, "user_version", 4)?;
        tx.commit()?;
        info!("upgraded history schema to version 4");
    }
    if version < 5 {
        db.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS channel_points (
                 site_id INTEGER NOT NULL,
                 channel TEXT NOT NULL COLLATE NOCASE,
                 total_points INTEGER NOT NULL DEFAULT 0,
                 last_updated INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (site_id, channel)
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS image_cache (
                 cache_key TEXT PRIMARY KEY COLLATE NOCASE,
                 width INTEGER NOT NULL,
                 height INTEGER NOT NULL,
                 rgba BLOB NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             PRAGMA user_version = 5;
             COMMIT;",
        )?;
        info!("upgraded storage schema to version 5");
    }
    if version < 6 {
        let tx = db.unchecked_transaction()?;
        let has_watch_secs = tx
            .prepare("PRAGMA table_info(channel_points)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .any(|name| name.as_deref() == Ok("watch_secs"));
        if !has_watch_secs {
            tx.execute(
                "ALTER TABLE channel_points ADD COLUMN watch_secs INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        tx.pragma_update(None, "user_version", 6)?;
        tx.commit()?;
        info!("upgraded storage schema to version 6");
    }
    if version < 7 {
        db.execute_batch(
            "BEGIN;
             CREATE TABLE IF NOT EXISTS downloads (
                 page TEXT NOT NULL,
                 quality TEXT NOT NULL,
                 file TEXT NOT NULL,
                 saved_at INTEGER NOT NULL,
                 PRIMARY KEY (page, quality)
             ) WITHOUT ROWID;
             PRAGMA user_version = 7;
             COMMIT;",
        )?;
        info!("upgraded storage schema to version 7");
    }
    Ok(())
}

fn map_history_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntry> {
    Ok(HistoryEntry {
        path: row.get(0)?,
        title: row.get(1)?,
        channel: row.get(2)?,
        channel_id: row.get(3)?,
        position: row.get(4)?,
        duration: row.get(5)?,
        last_played: row.get(6)?,
        is_personal: row.get::<_, i64>(7)? != 0,
    })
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
            let channel = progress
                .channel
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty());
            let channel_id = progress
                .channel_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty());
            let personal = i64::from(progress.is_personal);
            debug!(path = progress.path, ?resume, "saving progress");
            db.prepare_cached(
                "INSERT INTO history (path, title, channel, channel_id, position, duration, last_played, is_personal)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, unixepoch(), ?7)
                 ON CONFLICT (path) DO UPDATE SET
                     title = CASE WHEN custom_title = 1 THEN title ELSE coalesce(excluded.title, title) END,
                     channel = coalesce(excluded.channel, channel),
                     channel_id = coalesce(excluded.channel_id, channel_id),
                     position = excluded.position,
                     duration = coalesce(excluded.duration, duration),
                     last_played = excluded.last_played,
                     is_personal = CASE WHEN excluded.is_personal = 1 THEN 1 ELSE is_personal END",
            )?
            .execute(params![
                progress.path,
                title,
                channel,
                channel_id,
                resume,
                progress.duration,
                personal
            ])?;
        }
        Command::TouchHistory(progress) => {
            let resume = resume_point(&progress);
            let title = progress
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty());
            let channel = progress
                .channel
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty());
            let channel_id = progress
                .channel_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty());
            let personal = i64::from(progress.is_personal);
            debug!(path = progress.path, ?resume, "touching history");
            db.prepare_cached(
                "INSERT INTO history (path, title, channel, channel_id, position, duration, last_played, is_personal)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, unixepoch(), ?7)
                 ON CONFLICT (path) DO UPDATE SET
                     title = CASE WHEN custom_title = 1 THEN title ELSE coalesce(excluded.title, title) END,
                     channel = coalesce(excluded.channel, channel),
                     channel_id = coalesce(excluded.channel_id, channel_id),
                     position = coalesce(excluded.position, position),
                     duration = coalesce(excluded.duration, duration),
                     last_played = excluded.last_played,
                     is_personal = CASE WHEN excluded.is_personal = 1 THEN 1 ELSE is_personal END",
            )?
            .execute(params![
                progress.path,
                title,
                channel,
                channel_id,
                resume,
                progress.duration,
                personal
            ])?;
        }
        Command::ResumePoint { path, reply } => {
            let position = db
                .prepare_cached("SELECT position FROM history WHERE path = ?1")?
                .query_row([&path], |row| row.get::<_, Option<f64>>(0))
                .optional()?
                .flatten();
            let _ = reply.send(position);
        }
        Command::RecentHistory {
            limit,
            personal,
            reply,
        } => {
            let entries = db
                .prepare_cached(
                    "SELECT path, title, channel, channel_id, position, duration, last_played, is_personal
                     FROM history
                     WHERE is_personal = ?1
                     ORDER BY last_played DESC
                     LIMIT ?2",
                )?
                .query_map(
                    params![i64::from(personal), i64::try_from(limit).unwrap_or(i64::MAX)],
                    map_history_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let _ = reply.send(Some(entries));
        }
        Command::AllHistory {
            include_personal,
            reply,
        } => {
            let sql = if include_personal {
                "SELECT path, title, channel, channel_id, position, duration, last_played, is_personal
                 FROM history
                 ORDER BY last_played DESC"
            } else {
                "SELECT path, title, channel, channel_id, position, duration, last_played, is_personal
                 FROM history
                 WHERE is_personal = 0
                 ORDER BY last_played DESC"
            };
            let entries = db
                .prepare_cached(sql)?
                .query_map([], map_history_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let _ = reply.send(Some(entries));
        }
        Command::HistoryEntryByPath { path, reply } => {
            let entry = db
                .prepare_cached(
                    "SELECT path, title, channel, channel_id, position, duration, last_played, is_personal
                     FROM history
                     WHERE path = ?1",
                )?
                .query_row([&path], map_history_row)
                .optional()?;
            let _ = reply.send(Some(entry));
        }
        Command::UpdateHistoryItem {
            path,
            title,
            channel,
            custom_title,
        } => {
            let title = title.as_deref().map(str::trim).filter(|t| !t.is_empty());
            let channel = channel.as_deref().map(str::trim).filter(|c| !c.is_empty());
            db.prepare_cached(
                "UPDATE history
                 SET title = coalesce(?2, title),
                     channel = coalesce(?3, channel),
                     custom_title = CASE WHEN ?2 IS NOT NULL THEN ?4 ELSE custom_title END
                 WHERE path = ?1",
            )?
            .execute(params![path, title, channel, i64::from(custom_title)])?;
        }
        Command::SetHistoryPersonal { path, personal } => {
            db.prepare_cached("UPDATE history SET is_personal = ?2 WHERE path = ?1")?
                .execute(params![path, i64::from(personal)])?;
        }
        Command::AddDownload {
            page,
            quality,
            file,
        } => {
            db.prepare_cached(
                "INSERT OR REPLACE INTO downloads (page, quality, file, saved_at)
                 VALUES (?1, ?2, ?3, unixepoch())",
            )?
            .execute([&page, &quality, &file])?;
        }
        Command::Downloads { page, reply } => {
            let copies = db
                .prepare_cached(
                    "SELECT quality, file FROM downloads WHERE page = ?1 ORDER BY saved_at DESC",
                )?
                .query_map([&page], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let _ = reply.send(Some(copies));
        }
        Command::RemoveHistory { path } => {
            db.prepare_cached("DELETE FROM history WHERE path = ?1")?
                .execute([&path])?;
            // What is removed from the history leaves no trace here either.
            db.prepare_cached("DELETE FROM downloads WHERE page = ?1")?
                .execute([&path])?;
            if let Some(thumb) = history_thumb_path(&path) {
                let _ = std::fs::remove_file(thumb);
            }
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
        Command::AddChannelPoints {
            site_id,
            channel,
            delta,
        } => {
            db.prepare_cached(
                "INSERT INTO channel_points (site_id, channel, total_points, last_updated)
                 VALUES (?1, ?2, ?3, unixepoch())
                 ON CONFLICT (site_id, channel) DO UPDATE SET
                     total_points = channel_points.total_points + excluded.total_points,
                     last_updated = excluded.last_updated",
            )?
            .execute(params![site_id, channel, i64::from(delta)])?;
        }
        Command::AddChannelWatchSecs {
            site_id,
            channel,
            delta_secs,
        } => {
            db.prepare_cached(
                "INSERT INTO channel_points (site_id, channel, total_points, watch_secs, last_updated)
                 VALUES (?1, ?2, 0, ?3, unixepoch())
                 ON CONFLICT (site_id, channel) DO UPDATE SET
                     watch_secs = channel_points.watch_secs + excluded.watch_secs,
                     last_updated = excluded.last_updated",
            )?
            .execute(params![
                site_id,
                channel,
                i64::try_from(delta_secs).unwrap_or(i64::MAX)
            ])?;
        }
        Command::ChannelStats {
            site_id,
            channel,
            reply,
        } => {
            let stats: Option<(i64, i64)> = db
                .prepare_cached(
                    "SELECT total_points, watch_secs FROM channel_points WHERE site_id = ?1 AND channel = ?2",
                )?
                .query_row(params![site_id, channel], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            let out = stats
                .map(|(p, w)| {
                    (
                        u32::try_from(p.max(0)).unwrap_or(0),
                        u64::try_from(w.max(0)).unwrap_or(0),
                    )
                })
                .unwrap_or((0, 0));
            let _ = reply.send(Some(out));
        }
        Command::AllChannelPoints { reply } => {
            let mut stmt = db.prepare_cached(
                "SELECT site_id, channel, total_points, watch_secs, last_updated
                 FROM channel_points
                 WHERE total_points > 0 OR watch_secs > 0
                 ORDER BY total_points DESC, watch_secs DESC, last_updated DESC",
            )?;
            let rows: Vec<ChannelPointsRecord> = stmt
                .query_map([], |row| {
                    let pts: i64 = row.get(2)?;
                    let watch: i64 = row.get(3)?;
                    Ok(ChannelPointsRecord {
                        site_id: row.get(0)?,
                        channel: row.get(1)?,
                        total_points: u32::try_from(pts.max(0)).unwrap_or(0),
                        watch_secs: u64::try_from(watch.max(0)).unwrap_or(0),
                        last_updated: row.get(4)?,
                    })
                })?
                .collect::<Result<_, _>>()?;
            let _ = reply.send(Some(rows));
        }
        Command::CachedImage { key, reply } => {
            let img: Option<(i64, i64, Vec<u8>)> = db
                .prepare_cached("SELECT width, height, rgba FROM image_cache WHERE cache_key = ?1")?
                .query_row([&key], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .optional()?;
            let out = img.and_then(|(w, h, rgba)| {
                let width = u32::try_from(w).ok()?;
                let height = u32::try_from(h).ok()?;
                if !valid_rgba_len(width, height, rgba.len()) {
                    return None;
                }
                Some(CachedImage {
                    width,
                    height,
                    rgba,
                })
            });
            let _ = reply.send(Some(out));
        }
        Command::SaveCachedImage {
            key,
            width,
            height,
            rgba,
        } => {
            const MAX_CACHED_IMAGE_BYTES: usize = 4 * 1024 * 1024;
            if rgba.len() > MAX_CACHED_IMAGE_BYTES || !valid_rgba_len(width, height, rgba.len()) {
                return Ok(());
            }
            db.prepare_cached(
                "INSERT INTO image_cache (cache_key, width, height, rgba, updated_at)
                 VALUES (?1, ?2, ?3, ?4, unixepoch())
                 ON CONFLICT (cache_key) DO UPDATE SET
                     width = excluded.width,
                     height = excluded.height,
                     rgba = excluded.rgba,
                     updated_at = excluded.updated_at",
            )?
            .execute(params![key, i64::from(width), i64::from(height), rgba])?;
            db.prepare_cached(
                "DELETE FROM image_cache
                 WHERE cache_key IN (
                     SELECT cache_key FROM image_cache
                     ORDER BY updated_at DESC
                     LIMIT -1 OFFSET ?1
                 )",
            )?
            .execute([MAX_IMAGE_CACHE_ROWS])?;
        }
        Command::Close => {}
    }
    Ok(())
}

fn valid_rgba_len(width: u32, height: u32, len: usize) -> bool {
    width > 0
        && height > 0
        && usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .and_then(|px| px.checked_mul(4))
            == Some(len)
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
            channel: None,
            channel_id: None,
            position,
            duration,
            ended,
            is_personal: false,
        }
    }

    #[test]
    fn custom_title_and_personal_history_are_preserved_and_isolated() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        migrate(&db)?;

        let mut p = progress(10.0, Some(100.0), false);
        p.path = "https://www.youtube.com/watch?v=abc123def45".into();
        p.title = Some("Original Title".into());
        p.channel = Some("Nihil".into());
        p.channel_id = Some("UC123".into());
        execute(&db, Command::Progress(p.clone()))?;

        execute(
            &db,
            Command::UpdateHistoryItem {
                path: p.path.clone(),
                title: Some("Custom Title".into()),
                channel: None,
                custom_title: true,
            },
        )?;

        // Subsequent playback progress must not overwrite custom_title = 1.
        p.title = Some("Overwritten?".into());
        p.position = 25.0;
        execute(&db, Command::Progress(p.clone()))?;

        let (reply, answer) = bounded(1);
        execute(
            &db,
            Command::HistoryEntryByPath {
                path: p.path.clone(),
                reply,
            },
        )?;
        let entry = answer.try_recv().ok().flatten().flatten();
        assert_eq!(
            entry.as_ref().and_then(|e| e.title.as_deref()),
            Some("Custom Title")
        );
        assert_eq!(
            entry.as_ref().and_then(|e| e.channel.as_deref()),
            Some("Nihil")
        );

        // Move to personal history and verify isolation.
        execute(
            &db,
            Command::SetHistoryPersonal {
                path: p.path.clone(),
                personal: true,
            },
        )?;
        let (reply, ans_norm) = bounded(1);
        execute(
            &db,
            Command::RecentHistory {
                limit: 10,
                personal: false,
                reply,
            },
        )?;
        assert_eq!(
            ans_norm.try_recv().ok().flatten().unwrap_or_default().len(),
            0
        );

        let (reply, ans_priv) = bounded(1);
        execute(
            &db,
            Command::RecentHistory {
                limit: 10,
                personal: true,
                reply,
            },
        )?;
        assert_eq!(
            ans_priv.try_recv().ok().flatten().unwrap_or_default().len(),
            1
        );
        Ok(())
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
    fn remembers_downloads_until_removed_from_history() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        migrate(&db)?;
        // A database from before.
        db.execute_batch("DROP TABLE downloads; PRAGMA user_version = 6;")?;
        migrate(&db)?;
        let copies = |page: &str| {
            let (reply, answer) = bounded(1);
            let page = page.to_owned();
            execute(&db, Command::Downloads { page, reply })?;
            Ok::<_, rusqlite::Error>(answer.try_recv().ok().flatten().unwrap_or_default())
        };
        let add = |quality: &str, file: &str| {
            execute(
                &db,
                Command::AddDownload {
                    page: "a".into(),
                    quality: quality.into(),
                    file: file.into(),
                },
            )
        };
        add("best", "old.mkv")?;
        add("best", "new.mkv")?;
        add("audio", "a.m4a")?;
        assert_eq!(copies("a")?.len(), 2);
        assert!(copies("a")?.contains(&("best".into(), "new.mkv".into())));
        assert!(copies("b")?.is_empty());
        execute(&db, Command::RemoveHistory { path: "a".into() })?;
        assert!(copies("a")?.is_empty());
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

    #[test]
    fn channel_points_and_image_cache_round_trip() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        migrate(&db)?;

        execute(
            &db,
            Command::AddChannelPoints {
                site_id: 2,
                channel: "dkradd".into(),
                delta: 20,
            },
        )?;
        execute(
            &db,
            Command::AddChannelPoints {
                site_id: 2,
                channel: "Dkradd".into(),
                delta: 50,
            },
        )?;
        execute(
            &db,
            Command::AddChannelPoints {
                site_id: 3,
                channel: "hawkyshun".into(),
                delta: 90,
            },
        )?;

        execute(
            &db,
            Command::AddChannelWatchSecs {
                site_id: 2,
                channel: "dkradd".into(),
                delta_secs: 185,
            },
        )?;

        let (reply, answer) = bounded(1);
        execute(
            &db,
            Command::ChannelStats {
                site_id: 2,
                channel: "dkradd".into(),
                reply,
            },
        )?;
        assert_eq!(answer.try_recv().ok().flatten(), Some((70, 185)));

        let (reply, answer) = bounded(1);
        execute(&db, Command::AllChannelPoints { reply })?;
        let all = answer.try_recv().ok().flatten().unwrap_or_default();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].channel, "hawkyshun");
        assert_eq!(all[0].total_points, 90);
        assert_eq!(all[1].channel, "dkradd");
        assert_eq!(all[1].total_points, 70);
        assert_eq!(all[1].watch_secs, 185);

        execute(
            &db,
            Command::SaveCachedImage {
                key: "channel:twitch:dkradd".into(),
                width: 2,
                height: 2,
                rgba: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
            },
        )?;
        let (reply, answer) = bounded(1);
        execute(
            &db,
            Command::CachedImage {
                key: "channel:twitch:dkradd".into(),
                reply,
            },
        )?;
        let img = answer.try_recv().ok().flatten().flatten();
        assert_eq!(
            img,
            Some(CachedImage {
                width: 2,
                height: 2,
                rgba: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
            })
        );
        Ok(())
    }
}
