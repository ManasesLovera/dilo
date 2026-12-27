// Clicks, scrolling, keys and text through Clutter virtual input devices.
//
// Every press is released before returning to the main loop, so no key or button can
// stay down when a request is cancelled or the extension is disabled.

import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {getInputSourceManager} from 'resource:///org/gnome/shell/ui/status/keyboard.js';

import {canType} from './keymaps.js';
import {DiloError, requireArgument} from './protocol.js';
import {activeId, pointBelongsTo} from './windows.js';

const MAX_TEXT = 4096;
const BATCH = 4;
const MAX_SCROLL = 10;
const HELD_TIMEOUT_MS = 500;
const POINTER_TIMEOUT_MS = 250;
const TEXT_FOCUS_TIMEOUT_MS = 150;
const FRAME_TIMEOUT_MS = 1000;
const PASSTHROUGH_MS = 150;
const WATCH_INTERVAL_MS = 30;
// Time for Xwayland to learn of the new clipboard, and for the application to read it.
const PASTE_DELAY_MS = 50;
const PASTE_HOLD_MS = 500;

// Ctrl+V does not paste in terminals. The list of `is_terminal_class` in src/core.rs.
const TERMINALS = new Set([
    'ptyxis', 'org.gnome.ptyxis', 'gnome-terminal', 'org.gnome.terminal',
    'gnome-terminal-server', 'org.gnome.console', 'xfce4-terminal', 'xterm', 'uxterm',
    'alacritty', 'kitty', 'foot', 'footclient', 'org.wezfurlong.wezterm', 'tilix',
    'com.gexperts.tilix', 'konsole', 'org.kde.konsole',
]);

// What `_textFocus` returns when only the clipboard can carry the text.
const PASTE = Symbol('paste');

const FORBIDDEN_TEXT = /[\p{Cc}\u2028\u2029]/u;

const {ModifierType} = Clutter;
const BUTTONS = ModifierType.BUTTON1_MASK | ModifierType.BUTTON2_MASK |
    ModifierType.BUTTON3_MASK | ModifierType.BUTTON4_MASK | ModifierType.BUTTON5_MASK;
const HELD = BUTTONS | ModifierType.SHIFT_MASK | ModifierType.CONTROL_MASK |
    ModifierType.MOD1_MASK | ModifierType.MOD4_MASK | ModifierType.SUPER_MASK;

// The bits of `modifiers` in PressKeys, in the order they are pressed.
const MODIFIER_KEYS = [
    [1, Clutter.KEY_Shift_L],
    [2, Clutter.KEY_Control_L],
    [4, Clutter.KEY_Alt_L],
    [8, Clutter.KEY_Super_L],
];

// BackSpace, Tab, Return, Escape, Home to End, Delete and F1 to F12. Every layout in
// keymaps.js has them.
const RETURN = 0xff0d;
const NAMED_KEYS = new Set([
    0xff08, 0xff09, RETURN, 0xff1b,
    0xff50, 0xff51, 0xff52, 0xff53, 0xff54, 0xff55, 0xff56, 0xff57,
    0xffff,
    ...Array.from({length: 12}, (_, i) => 0xffbe + i),
]);

export function isLocked() {
    return Main.sessionMode.isLocked || (Main.screenShield?.locked ?? false);
}

/** Whether the lock screen or something in Shell would get the keyboard input. */
export function isBlocked() {
    return isLocked() || Main.actionMode !== Shell.ActionMode.NORMAL ||
        global.stage.get_key_focus() !== null;
}

function pressedState() {
    return global.get_pointer()[2];
}

/** What `isBlocked` saw, for the log. */
function blockedState() {
    return `locked ${isLocked()}, action mode ${Main.actionMode}, ` +
        `key focus ${global.stage.get_key_focus() !== null}`;
}

function pointerIsAt(x, y) {
    const [px, py] = global.get_pointer();
    return px === x && py === y;
}

function currentLayout() {
    return getInputSourceManager().currentSource?.xkbId ?? '';
}

function readClipboard() {
    return new Promise(resolve => St.Clipboard.get_default().get_text(
        St.ClipboardType.CLIPBOARD, (_clipboard, text) => resolve(text)));
}

function writeClipboard(text) {
    St.Clipboard.get_default().set_text(St.ClipboardType.CLIPBOARD, text);
}

function requirePoint(x, y, window) {
    if (!pointBelongsTo(x, y, window))
        throw new DiloError('PointBlocked', 'something else is at that point');
}

export class Input {
    /**
     * @param {object} host - what the session provides
     * @param {Function} host.enter - checks a request's generation
     * @param {Function} host.generation - the current generation
     * @param {Function} host.flushWindow - announces a pending window change
     * @param {Function} host.setPassthrough - lets pointer events through the logo
     */
    constructor(host) {
        this._host = host;
        this._call = null;
        this._passthrough = false;
        this._passthroughId = 0;
        this._watchId = 0;
        this._restored = Promise.resolve();

        const seat = global.stage.context.get_backend().get_default_seat();
        this._seat = seat;
        this._pointer = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        this._keyboard = seat.create_virtual_device(Clutter.InputDeviceType.KEYBOARD_DEVICE);
    }

    /** Fails the running input call at once. Nothing is held at that point. */
    stop(error) {
        const call = this._call;
        this._call = null;
        call?.fail(error);
    }

    destroy() {
        this.stop(new DiloError('NoSession', 'the session has ended'));
        this.unwatch();
        this._endPassthrough();
        // No run_dispose(): Mutter's input thread reads the device state while it
        // handles events that are still queued, and disposing clears that state. The
        // queued events hold a reference, so the devices go away after them.
        this._pointer = null;
        this._keyboard = null;
        this._seat = null;
    }

    async click(call, generation, window, x, y) {
        requireArgument(Main.layoutManager.monitors.some(m =>
            x >= m.x && x < m.x + m.width && y >= m.y && y < m.y + m.height),
        'the point is outside every monitor');

        await this._run(call, generation, window, async check => {
            this._beginPassthrough();
            requirePoint(x, y, window);
            await this._movePointer(call, x, y);
            check();
            requirePoint(x, y, window);

            const button = Clutter.BUTTON_PRIMARY;
            try {
                this._pointer.notify_button(GLib.get_monotonic_time(), button,
                    Clutter.ButtonState.PRESSED);
            } finally {
                this._pointer.notify_button(GLib.get_monotonic_time(), button,
                    Clutter.ButtonState.RELEASED);
            }
        });
    }

    async scroll(call, generation, window, steps) {
        requireArgument(steps !== 0 && Math.abs(steps) <= MAX_SCROLL,
            'steps must be -10 to 10 without 0');

        await this._run(call, generation, window, async check => {
            this._beginPassthrough();
            let [x, y] = global.get_pointer();
            if (window !== 0 && !pointBelongsTo(x, y, window)) {
                const frame = global.display.focus_window.get_frame_rect();
                x = frame.x + Math.floor(frame.width / 2);
                y = frame.y + Math.floor(frame.height / 2);
                requirePoint(x, y, window);
                await this._movePointer(call, x, y);
                check();
            }
            requirePoint(x, y, window);

            const direction = steps > 0
                ? Clutter.ScrollDirection.DOWN : Clutter.ScrollDirection.UP;
            for (let i = 0; i < Math.abs(steps); i++) {
                this._pointer.notify_discrete_scroll(GLib.get_monotonic_time(),
                    direction, Clutter.ScrollSource.WHEEL);
            }
        });
    }

    async pressKeys(call, generation, window, modifiers, keysym) {
        requireArgument(window !== 0, 'keys need a window');
        requireArgument(modifiers <= 15, 'unknown modifiers');
        requireArgument(keysym !== RETURN || modifiers === 0,
            'Return takes no modifiers');

        const isCharacter = (keysym >= 0x61 && keysym <= 0x7a) ||
            (keysym >= 0x30 && keysym <= 0x39) || keysym === 0x20;
        const isSupported = isCharacter
            ? canType(currentLayout(), String.fromCharCode(keysym))
            : NAMED_KEYS.has(keysym);
        if (!isSupported)
            throw new DiloError('UnsupportedKey', 'the key is not allowed or not on the layout');

        await this._run(call, generation, window, () => {
            const held = MODIFIER_KEYS.filter(([bit]) => modifiers & bit).map(([, key]) => key);
            this._tap([...held, keysym]);
        });
    }

    /** Returns the number of characters typed. */
    async typeText(call, generation, window, text) {
        requireArgument(window !== 0, 'text needs a window');
        const chars = [...text];
        requireArgument(chars.length >= 1 && chars.length <= MAX_TEXT,
            'text must have 1 to 4096 characters');
        requireArgument(!FORBIDDEN_TEXT.test(text), 'text has control characters');

        await this._run(call, generation, window, async check => {
            const focus = await this._textFocus(call, chars);
            if (focus === PASTE) {
                await this._paste(call, text, check);
                return;
            }
            for (let start = 0; start < chars.length; start += BATCH) {
                const batch = chars.slice(start, start + BATCH);
                if (focus)
                    this._commit(batch, focus, check);
                else
                    this._typeKeys(batch, check);
                await this._settle(call);
            }
        });
        return chars.length;
    }

    /**
     * Polls for clicks in the active window, because Shell does not see the events
     * that go to a Wayland client.
     */
    watch(onInteracted) {
        this.unwatch();
        let before = pressedState() & BUTTONS;
        this._watchId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, WATCH_INTERVAL_MS, () => {
            const [x, y, state] = global.get_pointer();
            const buttons = state & BUTTONS;
            const pressed = buttons & ~before;
            before = buttons;
            const window = activeId();
            if (pressed && window && !this._call && !this._passthroughId &&
                !isBlocked() && pointBelongsTo(x, y, window))
                onInteracted(window);
            return GLib.SOURCE_CONTINUE;
        });
    }

    unwatch() {
        if (this._watchId)
            GLib.source_remove(this._watchId);
        this._watchId = 0;
    }

    /** Runs `body(check)` as the only input call, after the contract's input checks. */
    async _run(call, generation, window, body) {
        this._host.enter(generation);
        if (this._call)
            throw new DiloError('Busy', 'another input method is running');
        this._call = call;

        const check = () => this._check(generation, window);
        try {
            await call.idle();
            check();
            await this._waitUntil(call, HELD_TIMEOUT_MS,
                () => !(pressedState() & HELD), 'InputBlocked',
                'keys or buttons stayed held');
            check();
            await body(check);
        } finally {
            if (this._call === call)
                this._call = null;
            this._endPassthroughSoon();
        }
    }

    _check(generation, window) {
        if (generation !== this._host.generation())
            throw new DiloError('Cancelled', 'a newer generation stopped the call');
        if (isBlocked())
            throw new DiloError('InputBlocked', `Shell has the input: ${blockedState()}`);
        if (activeId() !== window) {
            this._host.flushWindow();
            throw new DiloError('WindowMismatch', 'another window has focus');
        }
    }

    async _waitUntil(call, timeout, condition, code, message) {
        const deadline = GLib.get_monotonic_time() + timeout * 1000;
        while (!condition()) {
            if (GLib.get_monotonic_time() >= deadline)
                throw new DiloError(code, message);
            await call.sleep(5);
        }
    }

    async _movePointer(call, x, y) {
        // A motion that starts on a top or left edge can be clipped by the hot corner's
        // barrier, and a long one is then enough pressure to open the overview. Step
        // off the edge first.
        const [px, py] = global.get_pointer();
        const m = Main.layoutManager.monitors.find(m =>
            px >= m.x && px < m.x + m.width && py >= m.y && py < m.y + m.height);
        if (m && (px === m.x || py === m.y)) {
            // Toward the inside: a point off the monitor cannot be reached.
            await this._motion(call, px + (px < m.x + m.width - 1 ? 1 : -1),
                py + (py < m.y + m.height - 1 ? 1 : -1));
        }
        await this._motion(call, x, y);
        if (pressedState() & HELD)
            throw new DiloError('InputBlocked', `held after the motion: ${pressedState() & HELD}`);
    }

    /** Sent again until it lands, because a barrier can clip one axis of a motion. */
    async _motion(call, x, y) {
        await this._waitUntil(call, POINTER_TIMEOUT_MS, () => {
            if (pointerIsAt(x, y))
                return true;
            this._pointer.notify_absolute_motion(GLib.get_monotonic_time(), x, y);
            return false;
        }, 'PointBlocked', 'the pointer did not reach the point');
    }

    /**
     * Chooses the one path for a text: the input method's focus to commit to, null for
     * virtual keys, or PASTE for an X11 application and a layout that lacks a
     * character. Fails if the text cannot be typed completely.
     */
    async _textFocus(call, chars) {
        if (Main.inputMethod.currentFocus)
            return Main.inputMethod.currentFocus;

        const layout = currentLayout();
        const capsLock = this._seat.get_keymap().get_caps_lock_state();
        if (chars.every(char => canType(layout, char) &&
            !(capsLock && char.toLowerCase() !== char.toUpperCase())))
            return null;

        // A Wayland client needs a moment to enable text input after it gets focus.
        const window = global.display.focus_window;
        if (window?.get_client_type() === Meta.WindowClientType.WAYLAND) {
            await this._waitUntil(call, TEXT_FOCUS_TIMEOUT_MS,
                () => Main.inputMethod.currentFocus,
                'UnsupportedText', 'the application or layout cannot take this text');
            return Main.inputMethod.currentFocus;
        }
        if (window?.get_client_type() === Meta.WindowClientType.X11 &&
            !chars.every(char => canType(layout, char)) && canType(layout, 'v') &&
            !TERMINALS.has(window.get_wm_class()?.toLowerCase()))
            return PASTE;
        throw new DiloError('UnsupportedText', 'the keyboard layout cannot type this text');
    }

    /**
     * Pastes `text` with Ctrl+V and puts the previous clipboard text back, also when
     * the call is stopped. Other clipboard content is lost. Never log either text.
     */
    async _paste(call, text, check) {
        // A stopped paste may still be restoring; read only after that.
        await call.until(this._restored);
        const saved = await call.until(readClipboard());
        check();
        writeClipboard(text);
        try {
            await call.sleep(PASTE_DELAY_MS);
            check();
            this._tap([Clutter.KEY_Control_L, Clutter.KEY_v]);
            await call.sleep(PASTE_HOLD_MS);
        } finally {
            // Not if someone else has copied something in the meantime.
            this._restored = readClipboard().then(current => {
                if (current === text)
                    writeClipboard(saved ?? '');
            });
        }
    }

    _commit(batch, focus, check) {
        // One check covers the whole batch: nothing else runs before the commit.
        check();
        if (Main.inputMethod.currentFocus !== focus)
            throw new DiloError('Failed', 'the application stopped taking text');
        Main.inputMethod.commit(batch.join(''));
    }

    _typeKeys(batch, check) {
        for (const char of batch) {
            check();
            // Keysyms of ASCII and Latin-1 are their code points.
            this._tap([char.codePointAt(0)]);
        }
    }

    /** Presses keys in order and releases them in reverse, whatever happens. */
    _tap(keysyms) {
        const pressed = [];
        try {
            for (const keysym of keysyms) {
                pressed.push(keysym);
                this._keyboard.notify_keyval(GLib.get_monotonic_time(), keysym,
                    Clutter.KeyState.PRESSED);
            }
        } finally {
            for (const keysym of pressed.reverse()) {
                this._keyboard.notify_keyval(GLib.get_monotonic_time(), keysym,
                    Clutter.KeyState.RELEASED);
            }
        }
    }

    /**
     * Waits until the application has been sent the last batch.
     *
     * Mutter handles queued input once per frame and then sends text-input's `done`
     * from an idle source. A second commit before `done` would replace the first one,
     * so the order here matters: queue the events, one frame, then that idle source.
     */
    async _settle(call) {
        await call.sleep(1);
        await call.idle();
        if (!await call.frame(FRAME_TIMEOUT_MS))
            throw new DiloError('Failed', 'the screen is not being drawn');
        await call.idle();
    }

    _beginPassthrough() {
        this._endPassthrough();
        this._host.setPassthrough(true);
        this._passthrough = true;
    }

    /** Restores the logo once the queued pointer events have been handled. */
    _endPassthroughSoon() {
        if (!this._passthrough)
            return;
        if (this._passthroughId)
            GLib.source_remove(this._passthroughId);
        this._passthroughId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, PASSTHROUGH_MS, () => {
            this._passthroughId = 0;
            this._endPassthrough();
            return GLib.SOURCE_REMOVE;
        });
    }

    _endPassthrough() {
        if (this._passthroughId)
            GLib.source_remove(this._passthroughId);
        this._passthroughId = 0;
        if (this._passthrough)
            this._host.setPassthrough(false);
        this._passthrough = false;
    }
}
