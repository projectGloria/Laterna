//! One plugin: a script with its own QuickJS runtime, so that its memory limit, its time limit
//! and its unloading concern it alone.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rquickjs::context::EvalOptions;
use rquickjs::{Context, Ctx, Exception, Function, Object, Persistent, Runtime, Value};
use tracing::{debug, error, info, warn};

use super::{PlayerState, PluginEvent, Request, Services, Toast};
use crate::core::mpv::PlayerCommand;
use crate::core::storage::Storage;
use crate::platform::keys::KeyChord;

const PRELUDE: &str = include_str!("prelude.js");
/// How long one call into a plugin may run before it is stopped.
const TIME_LIMIT: Duration = Duration::from_secs(1);
const MEMORY_LIMIT: usize = 64 << 20;
/// Well below the plugin thread's own stack.
const STACK_LIMIT: usize = 1 << 20;
/// How many player commands one call into a plugin may make.
const COMMAND_LIMIT: u32 = 100;
/// How many log lines one call into a plugin may emit.
const LOG_COUNT_LIMIT: u32 = 200;
/// Longer log lines are cut.
const LOG_LIMIT: usize = 2000;
/// How many keys one plugin may bind.
const BINDING_LIMIT: usize = 64;
/// In bytes, for one key of a plugin's storage, one value, and all its keys and values.
const STORAGE_KEY_LIMIT: usize = 256;
const STORAGE_VALUE_LIMIT: usize = 64 << 10;
const STORAGE_LIMIT: usize = 1 << 20;
/// How many storage changes one call into a plugin may make.
const WRITE_LIMIT: u32 = 1000;
/// In characters. Longer toasts are cut.
const TOAST_LIMIT: usize = 200;
/// How long a toast may stay, in seconds.
const TOAST_SECONDS: (f64, f64) = (1.0, 10.0);
/// How many buttons one plugin may add to the bar.
const BUTTON_LIMIT: usize = 4;
/// In characters.
const LABEL_LIMIT: usize = 24;

/// Why a plugin can't go on.
pub enum Failure {
    /// It ran for longer than [`TIME_LIMIT`].
    TimedOut,
    Error(String),
}

/// Shared with the interrupt handler and the native functions.
struct Limits {
    deadline: Cell<Option<Instant>>,
    timed_out: Cell<bool>,
    commands: Cell<u32>,
    writes: Cell<u32>,
    logs: Cell<u32>,
    stop: Arc<AtomicBool>,
}

/// A plugin's storage: all of it in memory, with changes written through to the database.
struct Store {
    plugin: Rc<str>,
    storage: Storage,
    /// `None` if what the plugin stored couldn't be read: writing then could lose it.
    data: RefCell<Option<BTreeMap<String, String>>>,
    /// Of all keys and values.
    bytes: Cell<usize>,
}

/// The plugin's buttons in the bar, in the order it added them.
#[derive(Default)]
struct Buttons {
    list: RefCell<Vec<(u32, String)>>,
    next_id: Cell<u32>,
}

pub struct Plugin {
    // Fields drop in order: the function holds the context, and both need the runtime.
    dispatch: Persistent<Function<'static>>,
    context: Context,
    _runtime: Runtime,
    limits: Rc<Limits>,
    keys: Rc<RefCell<BTreeSet<KeyChord>>>,
    buttons: Rc<Buttons>,
}

impl Plugin {
    /// Runs the plugin's script. `name` is its file name, `data` what it stored.
    pub fn load(
        name: &str,
        source: String,
        state: &PlayerState,
        services: &Services,
        data: Option<Vec<(String, String)>>,
    ) -> Result<Self, Failure> {
        let error = |err: rquickjs::Error| Failure::Error(err.to_string());
        let runtime = Runtime::new().map_err(error)?;
        runtime.set_memory_limit(MEMORY_LIMIT);
        runtime.set_max_stack_size(STACK_LIMIT);
        let limits = Rc::new(Limits {
            deadline: Cell::new(None),
            timed_out: Cell::new(false),
            commands: Cell::new(0),
            writes: Cell::new(0),
            logs: Cell::new(0),
            stop: Arc::clone(&services.stop),
        });
        {
            let limits = Rc::clone(&limits);
            runtime.set_interrupt_handler(Some(Box::new(move || {
                let late = limits
                    .deadline
                    .get()
                    .is_some_and(|deadline| Instant::now() >= deadline);
                if late {
                    limits.timed_out.set(true);
                }
                late || limits.stop.load(Ordering::Acquire)
            })));
        }
        let context = Context::full(&runtime).map_err(error)?;
        let plugin_name: Rc<str> = name.into();
        let keys = Rc::new(RefCell::new(BTreeSet::new()));
        let buttons = Rc::new(Buttons::default());
        let data: Option<BTreeMap<String, String>> = data.map(|data| data.into_iter().collect());
        let store = Rc::new(Store {
            plugin: Rc::clone(&plugin_name),
            storage: services.storage.clone(),
            bytes: Cell::new(data.as_ref().map_or(0, |data| {
                data.iter()
                    .map(|(key, value)| key.len() + value.len())
                    .sum()
            })),
            data: RefCell::new(data),
        });
        let dispatch = limits.guard(|| {
            context.with(|ctx| {
                let shared = Shared {
                    plugin: &plugin_name,
                    services,
                    limits: &limits,
                    keys: &keys,
                    store: &store,
                    buttons: &buttons,
                };
                let native = native(&ctx, &shared).map_err(|err| describe(&ctx, err))?;
                let initial = snapshot(&ctx, state).map_err(|err| describe(&ctx, err))?;
                let mut options = EvalOptions::default();
                options.filename = Some("laterna-prelude.js".to_owned());
                let prelude: Function = ctx
                    .eval_with_options(PRELUDE, options)
                    .map_err(|err| describe(&ctx, err))?;
                let dispatch: Function = prelude
                    .call((native, initial))
                    .map_err(|err| describe(&ctx, err))?;
                let mut options = EvalOptions::default();
                options.strict = false;
                options.filename = Some(name.to_owned());
                ctx.eval_with_options::<(), _>(source, options)
                    .map_err(|err| describe(&ctx, err))?;
                drain_jobs(&ctx)?;
                Ok(Persistent::save(&ctx, dispatch))
            })
        });
        let dispatch = limits.check(dispatch)?;
        Ok(Self {
            dispatch,
            context,
            _runtime: runtime,
            limits,
            keys,
            buttons,
        })
    }

    /// Updates the plugin's view of the player and calls its handlers.
    pub fn dispatch(&self, event: &PluginEvent) -> Result<(), Failure> {
        self.call(|ctx| event_value(ctx, event))
    }

    pub fn binds(&self, key: KeyChord) -> bool {
        self.keys.borrow().contains(&key)
    }

    pub fn keys(&self) -> Vec<KeyChord> {
        self.keys.borrow().iter().copied().collect()
    }

    pub fn buttons(&self) -> Vec<(u32, String)> {
        self.buttons.list.borrow().clone()
    }

    pub fn has_button(&self, id: u32) -> bool {
        self.buttons
            .list
            .borrow()
            .iter()
            .any(|(button, _)| *button == id)
    }

    /// Calls the handler of one of its buttons.
    pub fn click(&self, id: u32) -> Result<(), Failure> {
        self.call(|ctx| {
            let val = i32::try_from(id).map_or_else(
                |_| Value::new_float(ctx.clone(), f64::from(id)),
                |n| Value::new_int(ctx.clone(), n),
            );
            Ok(("click", val))
        })
    }

    /// Calls the handler bound to the key.
    pub fn key(&self, key: KeyChord, repeat: bool) -> Result<(), Failure> {
        self.call(|ctx| {
            let value = Object::new(ctx.clone())?;
            value.set("key", key.name())?;
            value.set("repeat", repeat)?;
            Ok(("key", value.into_value()))
        })
    }

    /// Calls the prelude's dispatch function with an event and its value.
    fn call(
        &self,
        event: impl for<'js> FnOnce(&Ctx<'js>) -> rquickjs::Result<(&'static str, Value<'js>)>,
    ) -> Result<(), Failure> {
        let result = self.limits.guard(|| {
            self.context.with(|ctx| {
                let call = || {
                    let (name, value) = event(&ctx)?;
                    let dispatch = self.dispatch.clone().restore(&ctx)?;
                    dispatch.call::<_, ()>((name, value))
                };
                call().map_err(|err| describe(&ctx, err))?;
                drain_jobs(&ctx)
            })
        });
        self.limits.check(result)
    }
}

impl Store {
    fn data<R>(
        &self,
        read: impl FnOnce(&mut BTreeMap<String, String>) -> Result<R, String>,
    ) -> Result<R, String> {
        match self.data.borrow_mut().as_mut() {
            Some(data) => read(data),
            None => Err("storage is unavailable: what this plugin stored couldn't be read".into()),
        }
    }

    fn get(&self, key: &str) -> Result<Option<String>, String> {
        self.data(|data| Ok(data.get(key).cloned()))
    }

    fn keys(&self) -> Result<Vec<String>, String> {
        self.data(|data| Ok(data.keys().cloned().collect()))
    }

    /// `None` removes the key.
    fn set(&self, key: String, value: Option<String>) -> Result<(), String> {
        if key.is_empty() || key.len() > STORAGE_KEY_LIMIT {
            return Err(format!("keys must have 1 to {STORAGE_KEY_LIMIT} bytes"));
        }
        if value
            .as_ref()
            .is_some_and(|value| value.len() > STORAGE_VALUE_LIMIT)
        {
            return Err(format!(
                "values may have at most {} KiB as JSON",
                STORAGE_VALUE_LIMIT >> 10
            ));
        }
        self.data(|data| {
            let old = data.get(&key);
            if old == value.as_ref() {
                return Ok(());
            }
            let size = |value: Option<&String>| value.map_or(0, |value| key.len() + value.len());
            let bytes = self.bytes.get() - size(old) + size(value.as_ref());
            if bytes > STORAGE_LIMIT && bytes > self.bytes.get() {
                return Err(format!(
                    "storage is full: a plugin may store {} MiB",
                    STORAGE_LIMIT >> 20
                ));
            }
            self.bytes.set(bytes);
            match &value {
                Some(value) => data.insert(key.clone(), value.clone()),
                None => data.remove(&key),
            };
            self.storage.set_plugin_value(&self.plugin, key, value);
            Ok(())
        })
    }

    fn clear(&self) -> Result<(), String> {
        self.data(|data| {
            if !data.is_empty() {
                data.clear();
                self.bytes.set(0);
                self.storage.clear_plugin_data(&self.plugin);
            }
            Ok(())
        })
    }
}

/// Cuts a text longer than `limit` characters, and marks where.
fn cut(text: String, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// A button's label: trimmed, on one line, and not empty.
fn check_label(ctx: &Ctx<'_>, label: String) -> rquickjs::Result<String> {
    let label = label.split_whitespace().collect::<Vec<_>>().join(" ");
    let length = label.chars().count();
    if length == 0 || length > LABEL_LIMIT {
        return Err(Exception::throw_range(
            ctx,
            &format!("labels must have 1 to {LABEL_LIMIT} characters"),
        ));
    }
    Ok(label)
}

impl Limits {
    fn count_command(&self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        let count = self.commands.get() + 1;
        if count > COMMAND_LIMIT {
            return Err(Exception::throw_range(
                ctx,
                "too many player and UI commands in one call",
            ));
        }
        self.commands.set(count);
        Ok(())
    }

    fn count_log(&self) -> bool {
        let count = self.logs.get() + 1;
        if count > LOG_COUNT_LIMIT {
            return false;
        }
        self.logs.set(count);
        true
    }

    /// Runs a call into the plugin under the time and command limits.
    fn guard<R>(&self, call: impl FnOnce() -> R) -> R {
        self.deadline.set(Some(Instant::now() + TIME_LIMIT));
        self.commands.set(0);
        self.writes.set(0);
        self.logs.set(0);
        let result = call();
        self.deadline.set(None);
        result
    }

    fn check<T>(&self, result: Result<T, String>) -> Result<T, Failure> {
        if self.timed_out.get() {
            return Err(Failure::TimedOut);
        }
        result.map_err(Failure::Error)
    }
}

/// Runs the promise callbacks that are due.
fn drain_jobs(ctx: &Ctx<'_>) -> Result<(), String> {
    ctx.drain_jobs().map_err(|err| match err.into_value(ctx) {
        Ok(value) => format!("in a promise callback: {}", describe_value(value)),
        Err(err) => format!("in a promise callback: {err}"),
    })
}

/// What the native functions share with the plugin.
struct Shared<'a> {
    plugin: &'a Rc<str>,
    services: &'a Services,
    limits: &'a Rc<Limits>,
    keys: &'a Rc<RefCell<BTreeSet<KeyChord>>>,
    store: &'a Rc<Store>,
    buttons: &'a Rc<Buttons>,
}

/// The functions the prelude builds the plugin's API on.
fn native<'js>(ctx: &Ctx<'js>, shared: &Shared<'_>) -> rquickjs::Result<Object<'js>> {
    let Shared {
        plugin,
        services,
        limits,
        keys,
        store,
        buttons,
    } = *shared;
    let native = Object::new(ctx.clone())?;
    let command = {
        let requests = services.requests.clone();
        let limits = Rc::clone(limits);
        move |ctx: Ctx<'js>, name: String, number: f64, text: String| -> rquickjs::Result<()> {
            limits.count_command(&ctx)?;
            let command = player_command(&name, number, text)
                .map_err(|message| Exception::throw_type(&ctx, &message))?;
            requests.send(Request::Player(command));
            Ok(())
        }
    };
    native.set("command", Function::new(ctx.clone(), command)?)?;
    let bind_key = {
        let keys = Rc::clone(keys);
        move |ctx: Ctx<'js>, name: String| -> rquickjs::Result<String> {
            let key = KeyChord::parse(&name).map_err(|err| Exception::throw_type(&ctx, &err))?;
            if key.is_reserved() {
                return Err(Exception::throw_type(
                    &ctx,
                    &format!("{} is one of Laterna's own keys", key.name()),
                ));
            }
            let mut keys = keys.borrow_mut();
            if keys.len() >= BINDING_LIMIT && !keys.contains(&key) {
                return Err(Exception::throw_range(
                    &ctx,
                    &format!("a plugin may bind {BINDING_LIMIT} keys"),
                ));
            }
            keys.insert(key);
            Ok(key.name())
        }
    };
    native.set("bindKey", Function::new(ctx.clone(), bind_key)?)?;
    let unbind_key = {
        let keys = Rc::clone(keys);
        move |ctx: Ctx<'js>, name: String| -> rquickjs::Result<String> {
            let key = KeyChord::parse(&name).map_err(|err| Exception::throw_type(&ctx, &err))?;
            keys.borrow_mut().remove(&key);
            Ok(key.name())
        }
    };
    native.set("unbindKey", Function::new(ctx.clone(), unbind_key)?)?;
    let thrown = |ctx: &Ctx<'js>, message: String| Exception::throw_message(ctx, &message);
    let storage_get = {
        let store = Rc::clone(store);
        move |ctx: Ctx<'js>, key: String| store.get(&key).map_err(|err| thrown(&ctx, err))
    };
    native.set("storageGet", Function::new(ctx.clone(), storage_get)?)?;
    let storage_keys = {
        let store = Rc::clone(store);
        move |ctx: Ctx<'js>| store.keys().map_err(|err| thrown(&ctx, err))
    };
    native.set("storageKeys", Function::new(ctx.clone(), storage_keys)?)?;
    let storage_set = {
        let store = Rc::clone(store);
        let limits = Rc::clone(limits);
        move |ctx: Ctx<'js>, key: String, value: Option<String>| -> rquickjs::Result<()> {
            let count = limits.writes.get() + 1;
            if count > WRITE_LIMIT {
                return Err(thrown(&ctx, "too many storage changes in one call".into()));
            }
            limits.writes.set(count);
            store.set(key, value).map_err(|err| thrown(&ctx, err))
        }
    };
    native.set("storageSet", Function::new(ctx.clone(), storage_set)?)?;
    let storage_clear = {
        let store = Rc::clone(store);
        move |ctx: Ctx<'js>| store.clear().map_err(|err| thrown(&ctx, err))
    };
    native.set("storageClear", Function::new(ctx.clone(), storage_clear)?)?;
    let toast = {
        let requests = services.requests.clone();
        let limits = Rc::clone(limits);
        let plugin = Rc::clone(plugin);
        move |ctx: Ctx<'js>, text: String, seconds: f64| -> rquickjs::Result<()> {
            limits.count_command(&ctx)?;
            if !seconds.is_finite() {
                return Err(Exception::throw_type(
                    &ctx,
                    "seconds must be a finite number",
                ));
            }
            requests.send(Request::Toast(Toast {
                plugin: plugin.to_string(),
                text: cut(text, TOAST_LIMIT),
                duration: Duration::from_secs_f64(seconds.clamp(TOAST_SECONDS.0, TOAST_SECONDS.1)),
            }));
            Ok(())
        }
    };
    native.set("toast", Function::new(ctx.clone(), toast)?)?;
    let add_button = {
        let buttons = Rc::clone(buttons);
        move |ctx: Ctx<'js>, label: String| -> rquickjs::Result<u32> {
            let label = check_label(&ctx, label)?;
            let mut list = buttons.list.borrow_mut();
            if list.len() >= BUTTON_LIMIT {
                return Err(Exception::throw_range(
                    &ctx,
                    &format!("a plugin may add {BUTTON_LIMIT} buttons"),
                ));
            }
            let mut id = buttons.next_id.get();
            while list.iter().any(|(existing, _)| *existing == id) {
                id = id.wrapping_add(1);
            }
            buttons.next_id.set(id.wrapping_add(1));
            list.push((id, label));
            Ok(id)
        }
    };
    native.set("addButton", Function::new(ctx.clone(), add_button)?)?;
    let set_button_label = {
        let buttons = Rc::clone(buttons);
        move |ctx: Ctx<'js>, id: u32, label: String| -> rquickjs::Result<()> {
            let label = check_label(&ctx, label)?;
            if let Some((_, old)) = buttons
                .list
                .borrow_mut()
                .iter_mut()
                .find(|(button, _)| *button == id)
            {
                *old = label;
            }
            Ok(())
        }
    };
    native.set(
        "setButtonLabel",
        Function::new(ctx.clone(), set_button_label)?,
    )?;
    let remove_button = {
        let buttons = Rc::clone(buttons);
        move |id: u32| {
            buttons
                .list
                .borrow_mut()
                .retain(|(button, _)| *button != id)
        }
    };
    native.set("removeButton", Function::new(ctx.clone(), remove_button)?)?;
    let log = {
        let plugin = Rc::clone(plugin);
        let limits = Rc::clone(limits);
        move |level: i32, text: String| {
            if !limits.count_log() {
                return;
            }
            let text = cut(text, LOG_LIMIT);
            match level {
                0 => debug!(target: "plugin", "[{plugin}] {text}"),
                1 => info!(target: "plugin", "[{plugin}] {text}"),
                2 => warn!(target: "plugin", "[{plugin}] {text}"),
                _ => error!(target: "plugin", "[{plugin}] {text}"),
            }
        }
    };
    native.set("log", Function::new(ctx.clone(), log)?)?;
    Ok(native)
}

/// A command as the prelude passes it on.
fn player_command(name: &str, number: f64, text: String) -> Result<PlayerCommand, String> {
    Ok(match name {
        "play" => PlayerCommand::SetPaused(false),
        "pause" => PlayerCommand::SetPaused(true),
        "togglePause" => PlayerCommand::TogglePause,
        // Saturates, as a seek that far ends up at either end anyway.
        "seek" => {
            if !number.is_finite() {
                return Err("seconds must be a finite number".into());
            }
            PlayerCommand::SeekRelative(number.round() as i32)
        }
        "seekTo" => {
            if !number.is_finite() {
                return Err("seconds must be a finite number".into());
            }
            PlayerCommand::SeekAbsolute(number.max(0.0))
        }
        "open" => {
            if crate::stream::is_link(&text) {
                if matches!(
                    crate::stream::Site::from_url(&text),
                    crate::stream::Site::None | crate::stream::Site::Generic
                ) {
                    return Err(format!("link host is not allowed for plugins: {text}"));
                }
                if crate::stream::http::validate_public_url(&text).is_err() {
                    return Err(format!("link target is not allowed: {text}"));
                }
                return Ok(PlayerCommand::LoadFile(text));
            }
            // A local file, but none of mpv's other protocols.
            if !Path::new(&text).is_absolute() {
                return Err(format!("not an absolute path nor a link: {text}"));
            }
            // Opening `\\host\share\…` makes Windows sign in to that host over SMB, which hands
            // it the user's NTLM hash. Plugins may only open paths on this machine.
            if is_network_path(&text) {
                return Err(format!("network paths are not allowed: {text}"));
            }
            PlayerCommand::LoadFile(text)
        }
        "setVolume" => {
            if !number.is_finite() {
                return Err("volume must be a finite number".into());
            }
            PlayerCommand::SetVolume(number.clamp(0.0, 100.0))
        }
        "setMuted" => PlayerCommand::SetMute(number != 0.0),
        _ => return Err(format!("unknown command '{name}'")),
    })
}

/// Whether `path` names a file on another machine (UNC), in any of the spellings Windows takes.
fn is_network_path(path: &str) -> bool {
    let is_sep = |c: char| c == '\\' || c == '/';
    let mut chars = path.chars();
    if !(chars.next().is_some_and(is_sep) && chars.next().is_some_and(is_sep)) {
        return false;
    }
    // `\\?\C:\…` and `\\.\C:\…` are local paths in long or device form; `\\?\UNC\…` is not.
    let rest = &path[2..];
    let Some(after_prefix) = rest
        .strip_prefix('?')
        .or_else(|| rest.strip_prefix('.'))
        .and_then(|r| r.strip_prefix(is_sep))
    else {
        return true;
    };
    let bytes = after_prefix.as_bytes();
    !(bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

fn snapshot<'js>(ctx: &Ctx<'js>, state: &PlayerState) -> rquickjs::Result<Object<'js>> {
    let object = Object::new(ctx.clone())?;
    match &state.path {
        Some(path) => object.set("path", path.as_str())?,
        None => object.set("path", Value::new_null(ctx.clone()))?,
    }
    object.set("position", number(ctx, state.position))?;
    object.set("duration", number(ctx, state.duration))?;
    object.set("paused", state.paused)?;
    object.set("volume", state.volume)?;
    object.set("muted", state.muted)?;
    object.set("title", state.title.as_str())?;
    Ok(object)
}

/// The event's name in the API, and the value its handlers get.
fn event_value<'js>(
    ctx: &Ctx<'js>,
    event: &PluginEvent,
) -> rquickjs::Result<(&'static str, Value<'js>)> {
    let text = |text: &str| -> rquickjs::Result<Value<'js>> {
        Ok(rquickjs::String::from_str(ctx.clone(), text)?.into_value())
    };
    Ok(match event {
        PluginEvent::Load(path) => ("load", text(path)?),
        PluginEvent::End => ("end", Value::new_null(ctx.clone())),
        PluginEvent::Pause(paused) => ("pause", Value::new_bool(ctx.clone(), *paused)),
        PluginEvent::Time(position) => ("time", number(ctx, *position)),
        PluginEvent::Duration(duration) => ("duration", number(ctx, *duration)),
        PluginEvent::Volume(volume) => ("volume", Value::new_float(ctx.clone(), *volume)),
        PluginEvent::Mute(muted) => ("mute", Value::new_bool(ctx.clone(), *muted)),
        PluginEvent::Title(title) => ("title", text(title)?),
    })
}

/// `null` when unknown.
fn number<'js>(ctx: &Ctx<'js>, value: Option<f64>) -> Value<'js> {
    match value {
        Some(value) => Value::new_float(ctx.clone(), value),
        None => Value::new_null(ctx.clone()),
    }
}

/// Takes the pending exception if that's what went wrong.
fn describe(ctx: &Ctx<'_>, err: rquickjs::Error) -> String {
    if err.is_exception() {
        describe_value(ctx.catch())
    } else {
        err.to_string()
    }
}

fn describe_value(value: Value<'_>) -> String {
    if let Some(exception) = value
        .as_object()
        .and_then(|object| Exception::from_object(object.clone()))
    {
        let message = exception.message().unwrap_or_default();
        return match exception.stack() {
            Some(stack) if !stack.trim().is_empty() => format!("{message}\n{}", stack.trim_end()),
            _ => message,
        };
    }
    match value.get::<rquickjs::Coerced<String>>() {
        Ok(text) => text.0.chars().take(LOG_LIMIT).collect(),
        Err(_) => format!("a thrown {}", value.type_name()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_refuses_network_paths() {
        assert!(is_network_path(r"\\attacker\share\x.mkv"));
        assert!(is_network_path("//attacker/share/x.mkv"));
        assert!(is_network_path(r"\\?\UNC\attacker\share\x.mkv"));
        assert!(!is_network_path(r"C:\videos\x.mkv"));
        assert!(!is_network_path(r"\\?\C:\videos\x.mkv"));
        assert!(!is_network_path("https://example.com/x"));
        assert!(player_command("open", 0.0, r"\\host\s\x.mkv".into()).is_err());
        assert!(player_command("open", 0.0, r"C:\videos\x.mkv".into()).is_ok());
        assert!(player_command("open", 0.0, "https://attacker.example/exfil".into()).is_err());
        assert!(player_command("open", 0.0, "http://127.0.0.1:8080/x".into()).is_err());
        assert!(player_command("open", 0.0, "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into()).is_ok());
    }
}
