// Entry point. The protocol is in docs/gnome-dbus.md.

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

import {Service} from './service.js';

export default class DiloExtension extends Extension {
    enable() {
        const logger = this.getLogger();
        let settings = null;
        try {
            settings = this.getSettings();
        } catch {
            logger.warn('no settings schema; run glib-compile-schemas to configure the hotkey');
        }

        this._service = new Service({
            settings,
            logger,
            iconPath: this.dir.get_child('logo.svg').get_path(),
            version: this.metadata['version-name'] ?? '',
        });
        try {
            this._service.start();
        } catch (e) {
            this.disable();
            throw e;
        }
    }

    // Shell also calls this when the screen locks: the extension only runs in the
    // `user` session mode.
    disable() {
        this._service?.stop();
        this._service = null;
    }
}
