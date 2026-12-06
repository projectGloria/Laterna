//! The plugin thread. Each `*.js` file in the plugins folder is a plugin, reloaded when the file
//! changes. Plugins only get the API the prelude defines: no files, network or processes.
//!
//! QuickJS runtimes aren't `Send`, so they all live on this thread. The main thread forwards
//! player events here; plugins send player commands back, which the main thread passes on to mpv
//! as it does the HUD's.

mod script;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender, at, never, select, unbounded};
use notify::{RecursiveMode, Watcher};
use tracing::{debug, error, info, warn};

use self::script::{Failure, Plugin};
use crate::core::mpv::PlayerCommand;
use crate::platform::win32::HostNotifier;

/// Files are reloaded once they haven't changed for this long, since saving can take several
/// writes.
const RELOAD_DELAY: Duration = Duration::from_millis(200);
/// Larger files aren't loaded.
const SIZE_LIMIT: u64 = 4 << 20;
/// QuickJS gets a quarter of it (see `script`).
const STACK_SIZE: usize = 4 << 20;

/// What plugins hear about the player.
#[derive(Clone, Debug)]
pub enum PluginEvent {
    /// A file was loaded, with its path.
    Load(String),
    End,
    Pause(bool),
    Time(Option<f64>),
    Duration(Option<f64>),
    Volume(f64),
    Mute(bool),
    Title(String),
}

/// The player as plugins see it, for those loaded during playback.
#[derive(Clone, Debug)]
pub struct PlayerState {
    path: Option<String>,
    position: Option<f64>,
    duration: Option<f64>,
    paused: bool,
    volume: f64,
    muted: bool,
    title: String,
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            path: None,
            position: None,
            duration: None,
            paused: true,
            volume: 100.0,
            muted: false,
            title: String::new(),
        }
    }
}

impl PlayerState {
    fn apply(&mut self, event: &PluginEvent) {
        match event {
            PluginEvent::Load(path) => self.path = Some(path.clone()),
            PluginEvent::End => self.path = None,
            PluginEvent::Pause(paused) => self.paused = *paused,
            PluginEvent::Time(position) => self.position = *position,
            PluginEvent::Duration(duration) => self.duration = *duration,
            PluginEvent::Volume(volume) => self.volume = *volume,
            PluginEvent::Mute(muted) => self.muted = *muted,
            PluginEvent::Title(title) => self.title.clone_from(title),
        }
    }
}

enum Message {
    Event(PluginEvent),
    Quit,
}

/// Sends commands to the main thread, with at most one window message pending at a time.
#[derive(Clone)]
struct Requests {
    commands: Sender<PlayerCommand>,
    pending: Arc<AtomicBool>,
    notifier: HostNotifier,
}

impl Requests {
    fn send(&self, command: PlayerCommand) {
        if self.commands.send(command).is_err() {
            return;
        }
        if !self.pending.swap(true, Ordering::AcqRel)
            && let Err(err) = self.notifier.post_plugin_request()
        {
            self.pending.store(false, Ordering::Release);
            error!(%err, "could not post WM_APP_PLUGIN_REQUEST");
        }
    }
}

/// The main thread's side of the plugins.
pub struct PluginHost {
    messages: Sender<Message>,
    commands: Receiver<PlayerCommand>,
    pending: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: RefCell<Option<JoinHandle<()>>>,
}

impl PluginHost {
    pub fn spawn(notifier: HostNotifier) -> std::io::Result<Self> {
        let (message_tx, message_rx) = unbounded();
        let (command_tx, command_rx) = unbounded();
        let pending = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Requests {
            commands: command_tx,
            pending: Arc::clone(&pending),
            notifier,
        };
        let thread = {
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("plugins".into())
                .stack_size(STACK_SIZE)
                .spawn(move || plugin_thread(message_rx, requests, stop))?
        };
        Ok(Self {
            messages: message_tx,
            commands: command_rx,
            pending,
            stop,
            thread: RefCell::new(Some(thread)),
        })
    }

    pub fn notify(&self, event: PluginEvent) {
        // Only fails once the thread has ended, which it has logged.
        let _ = self.messages.send(Message::Event(event));
    }

    /// Call before reading the commands, so that a command sent meanwhile posts a new message.
    pub fn clear_wakeup_flag(&self) {
        self.pending.store(false, Ordering::Release);
    }

    pub fn next_command(&self) -> Option<PlayerCommand> {
        self.commands.try_recv().ok()
    }

    /// Stops a plugin that is running, unloads them all and waits for the thread.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.messages.send(Message::Quit);
        if let Some(thread) = self.thread.borrow_mut().take()
            && thread.join().is_err()
        {
            error!("the plugin thread panicked");
        }
    }
}

/// `LATERNA_PLUGINS` if set, otherwise a Laterna folder in roaming app data.
fn plugins_folder() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("LATERNA_PLUGINS") {
        return Some(path.into());
    }
    let Some(roaming) = std::env::var_os("APPDATA") else {
        error!("APPDATA isn't set, no plugins will be loaded");
        return None;
    };
    Some(PathBuf::from(roaming).join("Laterna").join("plugins"))
}

fn plugin_thread(messages: Receiver<Message>, requests: Requests, stop: Arc<AtomicBool>) {
    let Some(folder) = plugins_folder() else {
        return;
    };
    if let Err(err) = fs::create_dir_all(&folder) {
        error!("could not create {}: {err}", folder.display());
    }
    let (change_tx, change_rx) = unbounded();
    let watcher = notify::recommended_watcher(move |result| {
        let _ = change_tx.send(result);
    })
    .and_then(|mut watcher| {
        watcher.watch(&folder, RecursiveMode::NonRecursive)?;
        Ok(watcher)
    });
    // Kept alive for the whole loop. Without it, nothing is ever received from `changes`.
    let (_watcher, changes) = match watcher {
        Ok(watcher) => (Some(watcher), change_rx),
        Err(err) => {
            error!(
                "could not watch {}, plugins won't reload: {err}",
                folder.display()
            );
            (None, never())
        }
    };
    info!("plugins folder: {}", folder.display());

    let mut plugins = Plugins {
        folder,
        loaded: BTreeMap::new(),
        state: PlayerState::default(),
        requests,
        stop,
    };
    plugins.rescan();
    let mut reload_at = None;
    loop {
        let reload = reload_at.map_or_else(never, at);
        select! {
            recv(messages) -> message => match message {
                Ok(Message::Event(event)) => plugins.dispatch(&event),
                Ok(Message::Quit) | Err(_) => break,
            },
            recv(changes) -> change => match change {
                Ok(Ok(event)) => {
                    if event.paths.iter().any(|path| is_script(path)) {
                        reload_at = Some(Instant::now() + RELOAD_DELAY);
                    }
                }
                // Events may have been lost, so look at every file.
                Ok(Err(err)) => {
                    warn!(%err, "watching the plugins folder");
                    reload_at = Some(Instant::now() + RELOAD_DELAY);
                }
                Err(_) => break,
            },
            recv(reload) -> _ => {
                reload_at = None;
                plugins.rescan();
            }
        }
    }
    plugins.unload_all();
}

fn is_script(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("js"))
}

/// Tells whether a file changed since it was loaded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

struct Entry {
    stamp: Stamp,
    /// `None` if it failed, until its file changes.
    plugin: Option<Plugin>,
}

struct Plugins {
    folder: PathBuf,
    /// By file name, so they load and run in that order.
    loaded: BTreeMap<String, Entry>,
    state: PlayerState,
    requests: Requests,
    stop: Arc<AtomicBool>,
}

impl Plugins {
    /// Loads new and changed files, and unloads those that are gone.
    fn rescan(&mut self) {
        let found = self.scripts();
        let gone: Vec<String> = self
            .loaded
            .keys()
            .filter(|name| !found.contains_key(*name))
            .cloned()
            .collect();
        for name in gone {
            if self
                .loaded
                .remove(&name)
                .is_some_and(|entry| entry.plugin.is_some())
            {
                info!("unloaded plugin {name}");
            }
        }
        for (name, (path, stamp)) in found {
            if self
                .loaded
                .get(&name)
                .is_some_and(|entry| entry.stamp == stamp)
            {
                continue;
            }
            // Gone before the new one starts, as plugins share nothing.
            let reloading = self
                .loaded
                .remove(&name)
                .is_some_and(|entry| entry.plugin.is_some());
            let plugin = self.load(&name, &path, stamp);
            if plugin.is_some() {
                info!(
                    "{} plugin {name}",
                    if reloading { "reloaded" } else { "loaded" }
                );
            } else if reloading {
                info!("unloaded plugin {name}");
            }
            self.loaded.insert(name, Entry { stamp, plugin });
        }
    }

    /// The `*.js` files in the folder.
    fn scripts(&self) -> BTreeMap<String, (PathBuf, Stamp)> {
        let mut found = BTreeMap::new();
        let entries = match fs::read_dir(&self.folder) {
            Ok(entries) => entries,
            Err(err) => {
                warn!("could not read {}: {err}", self.folder.display());
                return found;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_script(&path) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(OsStr::to_str) else {
                warn!(
                    "skipping a plugin whose name isn't valid Unicode: {}",
                    path.display()
                );
                continue;
            };
            let stamp = Stamp {
                modified: metadata.modified().ok(),
                len: metadata.len(),
            };
            found.insert(name.to_owned(), (path.clone(), stamp));
        }
        found
    }

    fn load(&self, name: &str, path: &Path, stamp: Stamp) -> Option<Plugin> {
        if stamp.len > SIZE_LIMIT {
            warn!(
                "plugin {name} is larger than {} MiB, not loading it",
                SIZE_LIMIT >> 20
            );
            return None;
        }
        let source = match fs::read_to_string(path) {
            Ok(source) => source,
            Err(err) => {
                warn!("could not read plugin {name}: {err}");
                return None;
            }
        };
        let started = Instant::now();
        match Plugin::load(name, source, &self.state, &self.requests, &self.stop) {
            Ok(plugin) => {
                debug!("plugin {name} started in {:?}", started.elapsed());
                Some(plugin)
            }
            Err(failure) => {
                report(name, &failure, "starting");
                None
            }
        }
    }

    fn dispatch(&mut self, event: &PluginEvent) {
        self.state.apply(event);
        for (name, entry) in &mut self.loaded {
            let Some(plugin) = &entry.plugin else {
                continue;
            };
            if let Err(failure) = plugin.dispatch(event) {
                report(name, &failure, "handling an event");
                if matches!(failure, Failure::TimedOut) {
                    entry.plugin = None;
                }
            }
        }
    }

    fn unload_all(&mut self) {
        let count = self
            .loaded
            .values()
            .filter(|entry| entry.plugin.is_some())
            .count();
        self.loaded.clear();
        if count > 0 {
            info!("unloaded {count} plugin(s)");
        }
    }
}

fn report(name: &str, failure: &Failure, doing: &str) {
    match failure {
        Failure::TimedOut => warn!(
            "plugin {name} ran for too long {doing} and was stopped; it stays off until its \
             file changes"
        ),
        Failure::Error(message) => warn!("plugin {name} failed {doing}: {message}"),
    }
}
