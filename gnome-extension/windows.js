// The active window: its description for D-Bus and its change notifications.

import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Mtk from 'gi://Mtk';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';

import {WINDOW_TYPE} from './protocol.js';

const PROBE_SIZE = 1000;

const rectOf = ({x, y, width, height}) => [x, y, width, height];

function describeNone() {
    const monitor = Main.layoutManager.primaryMonitor;
    if (!monitor)
        return [0, 0, '', 0, [0, 0, 0, 0], [0, 0, 0, 0], 1, 1, -1];
    const rect = rectOf(monitor);
    const scale = global.display.get_monitor_scale(monitor.index);
    return [0, 0, '', 0, rect, rect, scale, scale, monitor.index];
}

/** The active window as the values of the contract's WINDOW struct. */
function describeActive() {
    const window = global.display.focus_window;
    if (!window)
        return describeNone();

    const probe = new Mtk.Rectangle({x: 0, y: 0, width: PROBE_SIZE, height: PROBE_SIZE});
    const monitor = window.get_monitor();
    return [
        window.get_id(),
        Math.max(window.get_pid(), 0),
        (window.get_wm_class() ?? '').toLowerCase(),
        window.get_client_type() === Meta.WindowClientType.X11 ? 1 : 0,
        rectOf(window.get_frame_rect()),
        rectOf(window.get_buffer_rect()),
        window.protocol_to_stage_rect(probe).width / PROBE_SIZE,
        monitor >= 0 ? global.display.get_monitor_scale(monitor) : 1,
        monitor,
    ];
}

export function activeId() {
    return global.display.focus_window?.get_id() ?? 0;
}

/** Whether `window` is, or is a popup or dialog of, the window with this ID. */
function belongsTo(window, id) {
    // The limit only guards against a loop in the transient parents.
    for (let depth = 0; window && depth < 32; depth++) {
        if (window.get_id() === id)
            return true;
        window = window.get_transient_for();
    }
    return false;
}

/**
 * Whether the topmost thing at a point belongs to window `id`, or for 0 whether there
 * is only the desktop background. Actors that are not reactive are not seen.
 */
export function pointBelongsTo(x, y, id) {
    const picked = global.stage.get_actor_at_pos(Clutter.PickMode.REACTIVE, x, y);
    let actor = picked;
    while (actor && !(actor instanceof Meta.WindowActor))
        actor = actor.get_parent();
    if (actor)
        return id !== 0 && belongsTo(actor.meta_window, id);
    return id === 0 &&
        (!picked || picked === global.stage || global.window_group.contains(picked));
}

/** Calls `onChanged` with a WINDOW variant when the active window changes. */
export class WindowTracker {
    constructor(onChanged) {
        this._onChanged = onChanged;
        this._window = null;
        this._laterId = 0;
        this._last = null;

        global.display.connectObject(
            'notify::focus-window', () => this._onFocusChanged(),
            'window-entered-monitor', (_display, _monitor, window) => {
                if (window === this._window)
                    this._queue();
            }, this);
        Main.layoutManager.connectObject('monitors-changed', () => this._queue(), this);
        this._watch();
    }

    /** The current state, which is then not announced again. */
    snapshot() {
        this._last = new GLib.Variant(WINDOW_TYPE, describeActive());
        return this._last;
    }

    /** Announces a pending change now. */
    flush() {
        this._unqueue();
        const previous = this._last;
        const current = this.snapshot();
        if (!previous?.equal(current))
            this._onChanged(current);
    }

    destroy() {
        this._unqueue();
        this._window?.disconnectObject(this);
        this._window = null;
        global.display.disconnectObject(this);
        Main.layoutManager.disconnectObject(this);
    }

    _onFocusChanged() {
        this._watch();
        this.flush();
    }

    _watch() {
        this._window?.disconnectObject(this);
        this._window = global.display.focus_window;
        this._window?.connectObject(
            'position-changed', () => this._queue(),
            'size-changed', () => this._queue(),
            'highest-scale-monitor-changed', () => this._queue(),
            'notify::main-monitor', () => this._queue(),
            'notify::wm-class', () => this._queue(),
            this);
    }

    _queue() {
        if (this._laterId)
            return;
        this._laterId = global.compositor.get_laters().add(
            Meta.LaterType.BEFORE_REDRAW, () => {
                this._laterId = 0;
                this.flush();
                return GLib.SOURCE_REMOVE;
            });
    }

    _unqueue() {
        if (this._laterId)
            global.compositor.get_laters().remove(this._laterId);
        this._laterId = 0;
    }
}
