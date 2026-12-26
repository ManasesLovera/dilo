// The global hotkey, including the conflict with GNOME's own Super+Space.

import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {getInputSourceManager} from 'resource:///org/gnome/shell/ui/status/keyboard.js';

const WM_KEYBINDINGS = 'org.gnome.desktop.wm.keybindings';
const INPUT_SOURCE_ACTIONS = ['switch-input-source', 'switch-input-source-backward'];

const MODIFIERS = new Map([
    ['shift', Clutter.ModifierType.SHIFT_MASK],
    ['control', Clutter.ModifierType.CONTROL_MASK],
    ['ctrl', Clutter.ModifierType.CONTROL_MASK],
    ['primary', Clutter.ModifierType.CONTROL_MASK],
    ['alt', Clutter.ModifierType.MOD1_MASK],
    ['mod1', Clutter.ModifierType.MOD1_MASK],
    ['super', Clutter.ModifierType.SUPER_MASK],
    ['mod4', Clutter.ModifierType.SUPER_MASK],
]);

/** Modifier mask and lowercase key name of an accelerator, or null if malformed. */
function parse(accelerator) {
    const match = /^((?:<\w+>)*)(\w+)$/.exec(accelerator);
    if (!match)
        return null;
    let mask = 0;
    for (const [, name] of match[1].matchAll(/<(\w+)>/g)) {
        const modifier = MODIFIERS.get(name.toLowerCase());
        if (!modifier)
            return null;
        mask |= modifier;
    }
    return {mask, key: match[2].toLowerCase()};
}

const isNone = accelerator => accelerator === '' || accelerator === 'disabled';

/** Whether `accelerator` is well formed. Empty and `disabled` mean no hotkey. */
export function isAccelerator(accelerator) {
    return isNone(accelerator) || parse(accelerator) !== null;
}

/** The modifiers of a key event, in the form that `parse()` uses. */
function eventMask(event) {
    const state = event.get_state();
    let mask = state & (Clutter.ModifierType.SHIFT_MASK |
        Clutter.ModifierType.CONTROL_MASK | Clutter.ModifierType.MOD1_MASK);
    if (state & (Clutter.ModifierType.SUPER_MASK | Clutter.ModifierType.MOD4_MASK))
        mask |= Clutter.ModifierType.SUPER_MASK;
    return mask;
}

export class Hotkey {
    /**
     * @param {Function} isAvailable - whether the hotkey may act right now
     * @param {Function} onPressed - called once for each press
     */
    constructor(isAvailable, onPressed) {
        this._isAvailable = isAvailable;
        this._onPressed = onPressed;
        this._action = Meta.KeyBindingAction.NONE;
        this._restore = null;

        global.display.connectObject('accelerator-activated', (_display, action) => {
            if (action === this._action && this._isAvailable())
                this._onPressed();
        }, this);
    }

    /** Replaces the hotkey. Returns whether it works. */
    bind(accelerator) {
        this.unbind();
        if (isNone(accelerator))
            return false;
        const wanted = parse(accelerator);
        if (!wanted)
            return false;
        return this._grab(accelerator) || this._override(wanted);
    }

    unbind() {
        if (this._action !== Meta.KeyBindingAction.NONE) {
            const name = Meta.external_binding_name_for_action(this._action);
            global.display.ungrab_accelerator(this._action);
            Main.wm.allowKeybinding(name, Shell.ActionMode.NONE);
            this._action = Meta.KeyBindingAction.NONE;
        }
        this._restore?.();
        this._restore = null;
    }

    destroy() {
        this.unbind();
        global.display.disconnectObject(this);
    }

    /** Takes a free accelerator. Mutter refuses one that is already in use. */
    _grab(accelerator) {
        const action = global.display.grab_accelerator(accelerator,
            Meta.KeyBindingFlags.IGNORE_AUTOREPEAT);
        if (action === Meta.KeyBindingAction.NONE)
            return false;
        this._action = action;
        // SYSTEM_MODAL is the mode of the typed box; isAvailable() refuses other dialogs.
        Main.wm.allowKeybinding(Meta.external_binding_name_for_action(action),
            Shell.ActionMode.NORMAL | Shell.ActionMode.SYSTEM_MODAL);
        return true;
    }

    /**
     * If GNOME switches input sources with this accelerator, takes the action over
     * until unbind(). The user's settings stay as they are, and the action's other
     * accelerators keep working.
     */
    _override(wanted) {
        const settings = new Gio.Settings({schema_id: WM_KEYBINDINGS});
        const name = INPUT_SOURCE_ACTIONS.find(action =>
            settings.get_strv(action).some(accelerator => {
                const used = parse(accelerator);
                return used && used.mask === wanted.mask && used.key === wanted.key;
            }));
        if (!name)
            return false;

        // Private in Shell: without it the handler could not be restored.
        const manager = getInputSourceManager();
        if (typeof manager._switchInputSource !== 'function')
            return false;
        const original = manager._switchInputSource.bind(manager);

        Main.wm.setCustomKeybindingHandler(name, Shell.ActionMode.ALL,
            (display, window, event, binding) => {
                if (eventMask(event) !== wanted.mask || !this._isAvailable())
                    original(display, window, event, binding);
                else if (!(event.get_flags() & Clutter.EventFlags.FLAG_REPEATED))
                    this._onPressed();
            });
        this._restore = () =>
            Main.wm.setCustomKeybindingHandler(name, Shell.ActionMode.ALL, original);
        return true;
    }
}
