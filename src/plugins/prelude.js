// Runs first in every plugin's context, before the plugin itself. It gets the native functions,
// which stay private to this closure, and the player's current state. It defines the globals
// `player` and `console`, and returns the function that events are dispatched to.
(function (native, initial) {
    "use strict";

    const state = Object.assign(Object.create(null), initial);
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
        if (typeof value !== "number" || !Number.isFinite(value)) {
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
            const json = JSON.stringify(value);
            return json === undefined ? String(value) : json;
        } catch {
            return String(value);
        }
    };
    const handlersOf = (event) => {
        const list = handlers.get(event);
        if (list === undefined) {
            throw new TypeError(`unknown event '${event}'`);
        }
        return list;
    };

    const player = Object.freeze({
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
    Object.defineProperty(globalThis, "console", { value: console, enumerable: true });

    return function dispatch(event, value) {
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
