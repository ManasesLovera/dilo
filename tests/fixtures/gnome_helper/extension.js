// Only for tests/gnome_app.rs, in a private headless Shell.

import Gio from 'gi://Gio';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';

const NAME = 'com.manaseslovera.DiloTest.Helper';
const INTERFACE = `<node><interface name="${NAME}">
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
    }

    Minimize() {
        global.display.focus_window?.minimize();
    }

    Drawn() {
        return drawn(Main.layoutManager.uiGroup);
    }
}
