// Only for tests/gnome_app.rs, in a private headless Shell.

import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const NAME = 'com.manaseslovera.DiloTest.Helper';
const INTERFACE = `<node><interface name="${NAME}">
  <method name="Warp"><arg type="i" direction="in"/><arg type="i" direction="in"/></method>
  <method name="Minimize"/>
  <method name="Drawn"><arg type="u" direction="out"/></method>
</interface></node>`;

/** How many of Dilo's actors are on screen. */
function drawn(actor) {
    const own = actor.mapped && actor.style_class?.startsWith('dilo-') ? 1 : 0;
    return actor.get_children().reduce((sum, child) => sum + drawn(child), own);
}

export default class Helper {
    enable() {
        const seat = global.stage.context.get_backend().get_default_seat();
        this._pointer = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        this._object = Gio.DBusExportedObject.wrapJSObject(INTERFACE, this);
        this._object.export(Gio.DBus.session, '/com/manaseslovera/DiloTest/Helper');
        this._name = Gio.DBus.session.own_name(NAME, Gio.BusNameOwnerFlags.NONE, null, null);
        // The Shell starts in the overview, which has the keyboard.
        this._startupId = Main.layoutManager.connect('startup-complete',
            () => Main.overview.hide());
    }

    disable() {
        Main.layoutManager.disconnect(this._startupId);
        Gio.DBus.session.unown_name(this._name);
        this._object.unexport();
        this._pointer = null;
    }

    Warp(x, y) {
        this._pointer.notify_absolute_motion(GLib.get_monotonic_time(), x, y);
    }

    Minimize() {
        global.display.focus_window?.minimize();
    }

    Drawn() {
        return drawn(Main.layoutManager.uiGroup);
    }
}
