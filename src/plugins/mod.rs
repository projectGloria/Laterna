//! The plugin thread. Each `*.js` file in the plugins folder is a plugin, reloaded when the file
//! changes. Plugins only get the API the prelude defines: no files, network or processes.
//!
//! QuickJS runtimes aren't `Send`, so they all live on this thread. The main thread forwards
//! player events, bound keys and button clicks here; plugins send back player commands, which the
//! main thread passes on to mpv as it does the HUD's, toasts, and the keys and buttons they add.
//! What they store goes straight to the storage thread.

mod script;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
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
use crate::core::storage::Storage;
use crate::platform::keys::KeyChord;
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
    Key { key: KeyChord, repeat: bool },
    Click { plugin: String, id: u32 },
    Quit,
}

/// A message for the user.
pub struct Toast {
    /// Which plugin it is from.
    pub plugin: String,
    pub text: String,
    pub duration: Duration,
}

/// A plugin's button in the bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginButton {
    pub plugin: String,
    /// Unique within the plugin.
    pub id: u32,
    pub label: String,
}

/// What plugins ask of the main thread.
pub enum Request {
    Player(PlayerCommand),
    /// All the keys bound now.
    Keys(BTreeSet<KeyChord>),
    Toast(Toast),
    /// All the buttons now, in order.
    Buttons(Vec<PluginButton>),
}

/// Sends requests to the main thread, with at most one window message pending at a time.
#[derive(Clone)]
struct Requests {
    requests: Sender<Request>,
    pending: Arc<AtomicBool>,
    notifier: HostNotifier,
}

impl Requests {
    fn send(&self, request: Request) {
        if self.requests.send(request).is_err() {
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

/// What every plugin is given.
struct Services {
    requests: Requests,
    storage: Storage,
    stop: Arc<AtomicBool>,
}

/// The main thread's side of the plugins.
pub struct PluginHost {
    messages: Sender<Message>,
    requests: Receiver<Request>,
    pending: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: RefCell<Option<JoinHandle<()>>>,
}

impl PluginHost {
    pub fn spawn(notifier: HostNotifier, storage: Storage) -> std::io::Result<Self> {
        let (message_tx, message_rx) = unbounded();
        let (request_tx, request_rx) = unbounded();
        let pending = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let services = Services {
            requests: Requests {
                requests: request_tx,
                pending: Arc::clone(&pending),
                notifier,
            },
            storage,
            stop: Arc::clone(&stop),
        };
        let thread = thread::Builder::new()
            .name("plugins".into())
            .stack_size(STACK_SIZE)
            .spawn(move || plugin_thread(message_rx, services))?;
        Ok(Self {
            messages: message_tx,
            requests: request_rx,
            pending,
            stop,
            thread: RefCell::new(Some(thread)),
        })
    }

    pub fn notify(&self, event: PluginEvent) {
        // Only fails once the thread has ended, which it has logged.
        let _ = self.messages.send(Message::Event(event));
    }

    /// A key that a plugin has bound was pressed.
    pub fn key(&self, key: KeyChord, repeat: bool) {
        let _ = self.messages.send(Message::Key { key, repeat });
    }

    /// One of the plugins' buttons was clicked.
    pub fn click(&self, button: &PluginButton) {
        let _ = self.messages.send(Message::Click {
            plugin: button.plugin.clone(),
            id: button.id,
        });
    }

    /// Call before reading the requests, so that a request sent meanwhile posts a new message.
    pub fn clear_wakeup_flag(&self) {
        self.pending.store(false, Ordering::Release);
    }

    pub fn next_request(&self) -> Option<Request> {
        self.requests.try_recv().ok()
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
    if let Some(path) = crate::config::environment("LATERNA_PLUGINS") {
        return Some(path.into());
    }
    let Some(roaming) = std::env::var_os("APPDATA") else {
        error!("APPDATA isn't set, no plugins will be loaded");
        return None;
    };
    Some(PathBuf::from(roaming).join("Laterna").join("plugins"))
}

fn plugin_thread(messages: Receiver<Message>, services: Services) {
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
    let (_watcher, mut changes) = match watcher {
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
        services,
        keys: BTreeSet::new(),
        buttons: Vec::new(),
    };
    let mut reload_at = if plugins.rescan() {
        Some(Instant::now() + RELOAD_DELAY)
    } else {
        None
    };
    loop {
        let reload = reload_at.map_or_else(never, at);
        select! {
            recv(messages) -> message => match message {
                Ok(Message::Event(event)) => plugins.dispatch(&event),
                Ok(Message::Key { key, repeat }) => plugins.key(key, repeat),
                Ok(Message::Click { plugin, id }) => plugins.click(&plugin, id),
                Ok(Message::Quit) | Err(_) => break,
            },
            recv(changes) -> change => match change {
                Ok(Ok(event)) => {
                    if event.paths.iter().any(|path| is_script(path)) && reload_at.is_none() {
                        reload_at = Some(Instant::now() + RELOAD_DELAY);
                    }
                }
                // Events may have been lost, so look at every file.
                Ok(Err(err)) => {
                    warn!(%err, "watching the plugins folder");
                    if reload_at.is_none() {
                        reload_at = Some(Instant::now() + RELOAD_DELAY);
                    }
                }
                Err(_) => {
                    warn!("plugins folder watcher stopped; hot-reload disabled");
                    changes = never();
                }
            },
            recv(reload) -> _ => {
                reload_at = if plugins.rescan() {
                    Some(Instant::now() + RELOAD_DELAY)
                } else {
                    None
                };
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
    services: Services,
    /// The keys and buttons the main thread was last told about.
    keys: BTreeSet<KeyChord>,
    buttons: Vec<PluginButton>,
}

impl Plugins {
    /// Loads new and changed files, and unloads those that are gone.
    /// Returns `true` if a transient file read error occurred and another scan should be retried.
    fn rescan(&mut self) -> bool {
        let mut retry_needed = false;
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
            // Read the file before unloading the previous instance so a transient Windows sharing
            // violation doesn't permanently disable the plugin with the new `stamp`.
            if stamp.len > SIZE_LIMIT {
                warn!(
                    "plugin {name} is larger than {} MiB, not loading it",
                    SIZE_LIMIT >> 20
                );
                let reloading = self
                    .loaded
                    .remove(&name)
                    .is_some_and(|entry| entry.plugin.is_some());
                if reloading {
                    info!("unloaded plugin {name}");
                }
                self.loaded.insert(
                    name,
                    Entry {
                        stamp,
                        plugin: None,
                    },
                );
                continue;
            }
            let mut source = String::new();
            let read_res = fs::File::open(&path).and_then(|file| {
                use std::io::Read;
                file.take(SIZE_LIMIT + 1).read_to_string(&mut source)
            });
            if let Err(err) = read_res {
                warn!("could not read plugin {name} (will retry): {err}");
                retry_needed = true;
                continue;
            }
            if source.len() as u64 > SIZE_LIMIT {
                warn!(
                    "plugin {name} is larger than {} MiB, not loading it",
                    SIZE_LIMIT >> 20
                );
                let reloading = self
                    .loaded
                    .remove(&name)
                    .is_some_and(|entry| entry.plugin.is_some());
                if reloading {
                    info!("unloaded plugin {name}");
                }
                self.loaded.insert(
                    name,
                    Entry {
                        stamp,
                        plugin: None,
                    },
                );
                continue;
            }
            // Gone before the new one starts, as plugins share nothing.
            let reloading = self
                .loaded
                .remove(&name)
                .is_some_and(|entry| entry.plugin.is_some());
            let plugin = self.load_source(&name, source);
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
        self.sync();
        retry_needed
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

    fn load_source(&self, name: &str, source: String) -> Option<Plugin> {
        // Read before every start, as the plugin may have been storing until it was unloaded.
        let data = self.services.storage.plugin_data(name);
        if data.is_none() {
            warn!("could not read what plugin {name} stored; its storage is off");
        }
        let started = Instant::now();
        match Plugin::load(name, source, &self.state, &self.services, data) {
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
        self.sync();
    }

    /// Calls the handlers bound to the key, in every plugin that bound it.
    fn key(&mut self, key: KeyChord, repeat: bool) {
        for (name, entry) in &mut self.loaded {
            let Some(plugin) = &entry.plugin else {
                continue;
            };
            if !plugin.binds(key) {
                continue;
            }
            if let Err(failure) = plugin.key(key, repeat) {
                report(name, &failure, "handling a key");
                if matches!(failure, Failure::TimedOut) {
                    entry.plugin = None;
                }
            }
        }
        self.sync();
    }

    fn click(&mut self, name: &str, id: u32) {
        let Some(entry) = self.loaded.get_mut(name) else {
            return;
        };
        // The button may be gone by now.
        let Some(plugin) = entry.plugin.as_ref().filter(|plugin| plugin.has_button(id)) else {
            return;
        };
        if let Err(failure) = plugin.click(id) {
            report(name, &failure, "handling a click");
            if matches!(failure, Failure::TimedOut) {
                entry.plugin = None;
            }
        }
        self.sync();
    }

    /// Tells the main thread about keys and buttons, if they changed.
    fn sync(&mut self) {
        let buttons: Vec<PluginButton> = self
            .loaded
            .iter()
            .filter_map(|(name, entry)| Some((name, entry.plugin.as_ref()?)))
            .flat_map(|(name, plugin)| {
                plugin
                    .buttons()
                    .into_iter()
                    .map(|(id, label)| PluginButton {
                        plugin: name.clone(),
                        id,
                        label,
                    })
            })
            .collect();
        if buttons != self.buttons {
            self.buttons.clone_from(&buttons);
            self.services.requests.send(Request::Buttons(buttons));
        }
        let keys: BTreeSet<KeyChord> = self
            .loaded
            .values()
            .filter_map(|entry| entry.plugin.as_ref())
            .flat_map(Plugin::keys)
            .collect();
        if keys != self.keys {
            self.keys.clone_from(&keys);
            self.services.requests.send(Request::Keys(keys));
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
