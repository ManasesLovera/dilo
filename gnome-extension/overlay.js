// What Dilo draws: labels, notice, floating logo and typed-command box.

import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Pango from 'gi://Pango';
import Shell from 'gi://Shell';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const LOGO_SIZE = 32;
const LOGO_TOP = 12;
const NOTICE_MARGIN = 20;
const BOX_WIDTH = 560;
const BOX_MARGIN = 16;
const BOX_TOP = 28;
const BOX_MAX_TEXT = 512;

// Badge size as in the X11 overlay: half the 14 px bold number plus 7, at least 13.
const DIGIT_WIDTH = 9.75;
const MIN_RADIUS = 13;

const CONTROL_CHARACTERS = /[\p{Cc}\u2028\u2029]/gu;

const WORDS = {
    es: ['', 'Escuchando', 'Dictando', 'Trabajando'],
    en: ['', 'Listening', 'Dictating', 'Working'],
};

/** The factor St applies to CSS lengths: 1 in the logical layout mode. */
function styleScale() {
    return St.ThemeContext.get_for_stage(global.stage).scale_factor;
}

/** The primary monitor and its work area, or null without monitors. */
function primaryArea() {
    const monitor = Main.layoutManager.primaryMonitor;
    if (!monitor)
        return null;
    return {monitor, work: Main.layoutManager.getWorkAreaForMonitor(monitor.index)};
}

/** Keeps full-screen windows composited while something must stay visible on top. */
class CompositingHold {
    constructor() {
        this._held = false;
    }

    set(held) {
        if (held === this._held)
            return;
        this._held = held;
        if (held)
            global.compositor.disable_unredirect();
        else
            global.compositor.enable_unredirect();
    }
}

/** Holds Dilo's layers above the windows, in the order logo, labels, box. */
export class Canvas {
    constructor() {
        this.logoLayer = new St.Widget();
        this.labelLayer = new St.Widget();
        this.boxLayer = new St.Widget();
        this._layers = [this.logoLayer, this.labelLayer, this.boxLayer];
        for (const layer of this._layers) {
            // Layers are not reactive, so pointer events fall through to the windows.
            layer.add_constraint(new Clutter.BindConstraint({
                source: global.stage,
                coordinate: Clutter.BindCoordinate.ALL,
            }));
            Main.layoutManager.uiGroup.add_child(layer);
        }
    }

    destroy() {
        for (const layer of this._layers)
            layer.destroy();
        this._layers = [];
    }
}

export class Labels {
    constructor(layer) {
        this._layer = layer;
        this._hold = new CompositingHold();
        this.hasLabels = false;
    }

    /** Replaces everything with `labels` (number, x, y, width, height) and `notice`. */
    show(labels, notice) {
        this._layer.destroy_all_children();
        this.hasLabels = labels.length > 0;
        for (const label of labels)
            this._addBadge(...label);
        if (notice)
            this._addNotice(notice);
        this.setVisible(true);
    }

    setVisible(visible) {
        this._layer.visible = visible;
        this._hold.set(visible && this._layer.get_n_children() > 0);
    }

    destroy() {
        this._hold.set(false);
    }

    _addBadge(number, x, y, width, height) {
        const text = `${number}`;
        const radius = Math.max(Math.round(text.length * DIGIT_WIDTH / 2 + 7), MIN_RADIUS);
        const size = 2 * radius * styleScale();

        // Off-screen labels stay where they are and are clipped.
        const {monitors} = Main.layoutManager;
        const monitor =
            monitors.find(m => x >= m.x && x < m.x + m.width &&
                y >= m.y && y < m.y + m.height) ??
            monitors.find(m => x < m.x + m.width && x + width > m.x &&
                y < m.y + m.height && y + height > m.y);
        if (monitor) {
            x = Math.max(Math.min(x, monitor.x + monitor.width - size), monitor.x);
            y = Math.max(Math.min(y, monitor.y + monitor.height - size), monitor.y);
        }

        const badge = new St.Bin({
            style_class: 'dilo-badge',
            child: new St.Label({
                text,
                x_align: Clutter.ActorAlign.CENTER,
                y_align: Clutter.ActorAlign.CENTER,
            }),
        });
        badge.set_position(x, y);
        badge.set_size(size, size);
        this._layer.add_child(badge);
    }

    _addNotice(text) {
        const area = primaryArea();
        if (!area)
            return;
        const scale = styleScale();
        const margin = NOTICE_MARGIN * scale;
        const label = new St.Label({
            text: text.replace(CONTROL_CHARACTERS, ' '),
            y_align: Clutter.ActorAlign.CENTER,
        });
        label.clutter_text.ellipsize = Pango.EllipsizeMode.END;
        const maxWidth = Math.floor((area.work.width - 2 * margin) / scale);
        const notice = new St.Bin({
            style_class: 'dilo-notice',
            style: `max-width: ${maxWidth}px;`,
            child: label,
        });
        notice.set_position(area.work.x + margin, area.work.y + margin);
        this._layer.add_child(notice);
    }
}

/** The floating logo, with a status word and a stop button unless idle. */
export class Logo {
    constructor(layer, {iconPath, scale, language, onClicked, onStop}) {
        this._words = WORDS[language];
        this._scale = scale;
        this._hold = new CompositingHold();

        this._icon = new St.Icon({gicon: Gio.icon_new_for_string(iconPath)});
        this._logo = new St.Button({
            child: this._icon,
            can_focus: false,
            x_align: Clutter.ActorAlign.CENTER,
            accessible_name: 'Dilo',
        });
        this._logo.connect('clicked', () => onClicked());

        this._word = new St.Label({y_align: Clutter.ActorAlign.CENTER});
        this._stop = new St.Button({
            style_class: 'dilo-stop',
            child: new St.Widget({
                style_class: 'dilo-stop-square',
                x_align: Clutter.ActorAlign.CENTER,
                y_align: Clutter.ActorAlign.CENTER,
            }),
            can_focus: false,
            y_align: Clutter.ActorAlign.CENTER,
            accessible_name: 'Stop',
        });
        this._stop.connect('clicked', () => onStop());
        this._pill = new St.BoxLayout({
            style_class: 'dilo-pill',
            x_align: Clutter.ActorAlign.CENTER,
            visible: false,
        });
        this._pill.add_child(this._word);
        this._pill.add_child(this._stop);

        this._column = new St.BoxLayout({
            style_class: 'dilo-logo',
            orientation: Clutter.Orientation.VERTICAL,
        });
        this._column.add_child(this._logo);
        this._column.add_child(this._pill);
        layer.add_child(this._column);

        Main.layoutManager.connectObject('monitors-changed', () => this._place(), this);
        global.display.connectObject('workareas-changed', () => this._place(), this);
        this._place();
    }

    setStatus(status) {
        this._word.text = this._words[status];
        this._pill.visible = status !== 0;
        this._hold.set(status !== 0);
    }

    /** Lets pointer events through to the window below. */
    setPassthrough(passthrough) {
        this._logo.reactive = !passthrough;
        this._stop.reactive = !passthrough;
    }

    /** Disconnects everything. The layer destroys the actors. */
    destroy() {
        this._hold.set(false);
        Main.layoutManager.disconnectObject(this);
        global.display.disconnectObject(this);
    }

    _place() {
        const area = primaryArea();
        this._column.visible = area !== null;
        if (!area)
            return;
        this._icon.icon_size = Math.round(LOGO_SIZE * this._scale / styleScale());
        this._column.set_position(area.monitor.x, area.work.y + LOGO_TOP);
        this._column.set_width(area.monitor.width);
    }
}

/** The typed-command box. It has the keyboard from construction until it closes. */
export class TypedBox {
    /**
     * @param {St.Widget} layer - parent
     * @param {Function} onClosed - called with the text after Enter, or null
     */
    constructor(layer, onClosed) {
        this._onClosed = onClosed;
        this._grab = null;
        this._cancelId = 0;

        this._entry = new St.Entry({style_class: 'dilo-box', reactive: true});
        this._entry.set_primary_icon(new St.Label({
            text: '>',
            y_align: Clutter.ActorAlign.CENTER,
        }));
        this._text = this._entry.clutter_text;
        this._text.single_line_mode = true;
        this._text.activatable = true;
        this._text.set_max_length(BOX_MAX_TEXT);
        layer.add_child(this._entry);
        this._place();

        this._text.connectObject(
            'activate', () => this._finish(this._cleanText()),
            'text-changed', () => {
                const clean = this._cleanText();
                if (clean !== this._text.text)
                    this._text.text = clean;
            },
            'key-press-event', (_actor, event) => {
                if (event.get_key_symbol() !== Clutter.KEY_Escape)
                    return Clutter.EVENT_PROPAGATE;
                this._finish(null);
                return Clutter.EVENT_STOP;
            },
            this);
        this._entry.connectObject('button-press-event', (_actor, event) => {
            // During the grab, clicks anywhere else also arrive here.
            const target = global.stage.get_event_actor(event);
            if (target && this._entry.contains(target))
                return Clutter.EVENT_PROPAGATE;
            this._cancelSoon();
            return Clutter.EVENT_STOP;
        }, this);
        Main.layoutManager.connectObject('monitors-changed', () => this._place(), this);

        try {
            this._grab = Main.pushModal(this._entry, {
                actionMode: Shell.ActionMode.SYSTEM_MODAL,
            });
            global.stage.set_key_focus(this._text);
            this._text.connectObject('key-focus-out', () => this._cancelSoon(), this);
        } catch (e) {
            this.close();
            throw e;
        }
    }

    /** Closes the box without calling `onClosed`, and gives the keyboard back. */
    close() {
        const entry = this._entry;
        if (!entry)
            return;
        this._entry = null;
        if (this._cancelId)
            GLib.source_remove(this._cancelId);
        this._cancelId = 0;
        this._text.disconnectObject(this);
        entry.disconnectObject(this);
        Main.layoutManager.disconnectObject(this);
        this._text.text = '';
        this._text = null;

        const grab = this._grab;
        this._grab = null;
        try {
            if (grab)
                Main.popModal(grab);
        } finally {
            entry.destroy();
        }
    }

    _finish(text) {
        if (!this._entry)
            return;
        this.close();
        this._onClosed(text);
    }

    /** Cancels from the main loop, not in the middle of Shell's own focus change. */
    _cancelSoon() {
        if (this._cancelId)
            return;
        this._cancelId = GLib.idle_add(GLib.PRIORITY_DEFAULT, () => {
            this._cancelId = 0;
            this._finish(null);
            return GLib.SOURCE_REMOVE;
        });
    }

    _cleanText() {
        return this._text.text.replace(CONTROL_CHARACTERS, '');
    }

    _place() {
        const area = primaryArea();
        if (!area)
            return;
        const scale = styleScale();
        const {monitor, work} = area;
        const width = Math.min(BOX_WIDTH * scale, monitor.width - 2 * BOX_MARGIN * scale);
        this._entry.set_width(width);
        this._entry.set_position(
            monitor.x + Math.floor((monitor.width - width) / 2), work.y + BOX_TOP * scale);
    }
}
