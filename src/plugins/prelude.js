// Runs first in every plugin's context, before the plugin itself. It gets the native functions,
// which stay private to this closure, and the player's current state. It defines the globals
// `player`, `keys`, `storage`, `ui` and `console`, and returns the function that events are
// dispatched to.
(function (native, initial) {
    "use strict";

    // Cache primordials before any user plugin code runs so scripts cannot bypass checks.
    const isFiniteNumber = Number.isFinite;
    const jsonStringify = JSON.stringify;
    const objectFreeze = Object.freeze;
    const objectAssign = Object.assign;
    const objectCreate = Object.create;

    const state = objectAssign(objectCreate(null), initial);
    const handlers = new Map(
        ["load", "end", "pause", "time", "duration", "volume", "mute", "title"].map((event) => [
            event,
            [],
        ]),
    );
    const apply = {
        load(path) {
            state.path = path;
        },
        end() {
            state.path = null;
        },
        pause(paused) {
            state.paused = paused;
        },
        time(position) {
            state.position = position;
        },
        duration(duration) {
            state.duration = duration;
        },
        volume(volume) {
            state.volume = volume;
        },
        mute(muted) {
            state.muted = muted;
        },
        title(title) {
            state.title = title;
        },
    };

    const finite = (value, what) => {
        if (typeof value !== "number" || !isFiniteNumber(value)) {
            throw new TypeError(`${what} must be a finite number`);
        }
        return value;
    };
    const text = (value) => {
        if (typeof value === "string") {
            return value;
        }
        if (value instanceof Error) {
            const stack = String(value.stack ?? "").trimEnd();
            return stack ? `${value}\n${stack}` : String(value);
        }
        try {
            const json = jsonStringify(value);
            return json === undefined ? String(value) : json;
        } catch {
            return String(value);
        }
    };
    const string = (value, what) => {
        if (typeof value !== "string") {
            throw new TypeError(`${what} must be a string`);
        }
        return value;
    };
    const handlersOf = (event) => {
        const list = handlers.get(event);
        if (list === undefined) {
            throw new TypeError(`unknown event '${event}'`);
        }
        return list;
    };

    const player = objectFreeze({
        play() {
            native.command("play", 0, "");
        },
        pause() {
            native.command("pause", 0, "");
        },
        togglePause() {
            native.command("togglePause", 0, "");
        },
        /** Seconds forward, or back if negative. */
        seek(seconds) {
            native.command("seek", finite(seconds, "seconds"), "");
        },
        /** Seconds from the start. */
        seekTo(seconds) {
            native.command("seekTo", finite(seconds, "seconds"), "");
        },
        /** An absolute path to a local file. */
        open(path) {
            if (typeof path !== "string") {
                throw new TypeError("path must be a string");
            }
            native.command("open", 0, path);
        },
        /** From 0 to 100. */
        setVolume(volume) {
            native.command("setVolume", finite(volume, "volume"), "");
        },
        setMuted(muted) {
            native.command("setMuted", muted ? 1 : 0, "");
        },
        get path() {
            return state.path;
        },
        get position() {
            return state.position;
        },
        get duration() {
            return state.duration;
        },
        get paused() {
            return state.paused;
        },
        get volume() {
            return state.volume;
        },
        get muted() {
            return state.muted;
        },
        get title() {
            return state.title;
        },
        on(event, handler) {
            if (typeof handler !== "function") {
                throw new TypeError("handler must be a function");
            }
            handlersOf(event).push(handler);
        },
        off(event, handler) {
            const list = handlersOf(event);
            const index = list.indexOf(handler);
            if (index >= 0) {
                list.splice(index, 1);
            }
        },
    });

    // By the key's canonical name, as `native.bindKey` gives it.
    const bindings = new Map();
    const keys = Object.freeze({
        /** Calls `handler({ key, repeat })` when the key is pressed, e.g. "Ctrl+Shift+K". */
        bind(key, handler) {
            if (typeof handler !== "function") {
                throw new TypeError("handler must be a function");
            }
            const name = native.bindKey(string(key, "key"));
            bindings.set(name, handler);
            return name;
        },
        unbind(key) {
            bindings.delete(native.unbindKey(string(key, "key")));
        },
    });

    // Values are kept as JSON, so that what a plugin gets back is always a copy.
    const storage = Object.freeze({
        get(key, fallback) {
            const json = native.storageGet(string(key, "key"));
            return json === undefined ? fallback : JSON.parse(json);
        },
        has(key) {
            return native.storageGet(string(key, "key")) !== undefined;
        },
        set(key, value) {
            const json = JSON.stringify(value);
            if (json === undefined) {
                throw new TypeError("value can't be stored as JSON");
            }
            native.storageSet(string(key, "key"), json);
        },
        remove(key) {
            native.storageSet(string(key, "key"), undefined);
        },
        keys() {
            return native.storageKeys();
        },
        clear() {
            native.storageClear();
        },
    });

    // By the id `native.addButton` gives.
    const buttons = new Map();
    const ui = Object.freeze({
        /** Shows a short message over the video, for 1 to 10 seconds. */
        toast(message, seconds = 3) {
            native.toast(text(message), finite(seconds, "seconds"));
        },
        /** Adds a button to the bar, which calls `handler()` when clicked. */
        addButton(label, handler) {
            if (typeof handler !== "function") {
                throw new TypeError("handler must be a function");
            }
            const id = native.addButton(string(label, "label"));
            buttons.set(id, handler);
            return Object.freeze({
                setLabel(label) {
                    if (buttons.has(id)) {
                        native.setButtonLabel(id, string(label, "label"));
                    }
                },
                remove() {
                    if (buttons.delete(id)) {
                        native.removeButton(id);
                    }
                },
            });
        },
    });

    const print =
        (level) =>
        (...values) =>
            native.log(level, values.map(text).join(" "));
    const console = Object.freeze({
        debug: print(0),
        log: print(1),
        info: print(1),
        warn: print(2),
        error: print(3),
    });

    Object.defineProperty(globalThis, "player", { value: player, enumerable: true });
    Object.defineProperty(globalThis, "keys", { value: keys, enumerable: true });
    Object.defineProperty(globalThis, "storage", { value: storage, enumerable: true });
    Object.defineProperty(globalThis, "ui", { value: ui, enumerable: true });
    Object.defineProperty(globalThis, "console", { value: console, enumerable: true });

    return function dispatch(event, value) {
        if (event === "key") {
            const handler = bindings.get(value.key);
            if (handler !== undefined) {
                try {
                    handler(Object.freeze(value));
                } catch (error) {
                    native.log(3, `the handler for ${value.key} failed: ${text(error)}`);
                }
            }
            return;
        }
        if (event === "click") {
            const handler = buttons.get(value);
            if (handler !== undefined) {
                try {
                    handler();
                } catch (error) {
                    native.log(3, `a button's handler failed: ${text(error)}`);
                }
            }
            return;
        }
        apply[event](value);
        // A copy, so that handlers may add or remove handlers.
        for (const handler of handlersOf(event).slice()) {
            try {
                handler(value);
            } catch (error) {
                native.log(3, `the '${event}' handler failed: ${text(error)}`);
            }
        }
    };
});
