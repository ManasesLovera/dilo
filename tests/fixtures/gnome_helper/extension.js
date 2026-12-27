// Only for tests/gnome_app.rs, in a private headless Shell.

import Gio from 'gi://Gio';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const NAME = 'com.manaseslovera.DiloTest.Helper';
const INTERFACE = `<node><interface name="${NAME}">
  <method name="Warp"><arg type="i" direction="in"/><arg type="i" direction="in"/></method>
  <method name="Pointer"><arg type="i" direction="out"/><arg type="i" direction="out"/></method>
  <method name="Minimize"/>
  <method name="Settle"><arg type="b" direction="out"/></method>
  <method name="Drawn"><arg type="u" direction="out"/></method>
</interface></node>`;

/** How many of Dilo's actors are on screen. */
function drawn(actor) {
    const own = actor.mapped && actor.style_class?.startsWith('dilo-') ? 1 : 0;
    return actor.get_children().reduce((sum, child) => sum + drawn(child), own);
}

export default class Helper {
    enable() {
        this._object = Gio.DBusExportedObject.wrapJSObject(INTERFACE, this);
        this._object.export(Gio.DBus.session, '/com/manaseslovera/DiloTest/Helper');
        this._name = Gio.DBus.session.own_name(NAME, Gio.BusNameOwnerFlags.NONE, null, null);
        // Says in the Shell's log what opened the overview, which takes the input.
        this._showingId = Main.overview.connect('showing', () => console.warn(
            `overview showing, pointer ${global.get_pointer()}: ${new Error().stack}`));
    }

    disable() {
        Main.overview.disconnect(this._showingId);
        Gio.DBus.session.unown_name(this._name);
        this._object.unexport();
    }

    /** Puts the pointer somewhere without moving it there, past any barrier. */
    Warp(x, y) {
        global.stage.context.get_backend().get_default_seat().warp_pointer(x, y);
    }

    Pointer() {
        return global.get_pointer().slice(0, 2);
    }

    Minimize() {
        global.display.focus_window?.minimize();
    }

    /** Closes the overview, which the Shell starts in. True once windows can get focus. */
    Settle() {
        const {overview, layoutManager} = Main;
        if (layoutManager._startingUp || overview.animationInProgress)
            return false;
        if (!overview.visible)
            return true;
        overview.hide();
        return false;
    }

    Drawn() {
        return drawn(Main.layoutManager.uiGroup);
    }
}
