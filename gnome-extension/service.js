// The D-Bus object of docs/gnome-dbus.md: caller checks, the session and dispatch.

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Shell from 'gi://Shell';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';

import {authorize} from './auth.js';
import {Call} from './call.js';
import {Hotkey, isAccelerator} from './hotkey.js';
import {Input, isBlocked, isLocked} from './input.js';
import {Canvas, Labels, Logo, TypedBox} from './overlay.js';
import {
    DILO_NAME, DiloError, INTERFACE, INTERFACE_XML, OBJECT_PATH, SHELL_NAME, VERSION,
    WINDOW_TYPE, requireArgument, requireInteger
} from './protocol.js';
import {WindowTracker, activeId} from './windows.js';

const MAX_LABELS = 1000;
const MAX_NOTICE = 200;
const MAX_WAITING_CALLS = 64;
const PAINT_TIMEOUT_MS = 100;

const METHODS = [
    'Hello', 'GetActiveWindow', 'ShowOverlay', 'HideOverlay', 'SetStatus', 'OpenBox',
    'Click', 'Scroll', 'PressKeys', 'TypeText', 'Cancel',
];

// Routine outcomes that are not worth a line in the log.
const QUIET_ERRORS = new Set(['Stale', 'Cancelled', 'WindowMismatch']);

const OPTIONS = {
    'client-version': {type: 's', fallback: '', isValid: () => true},
    'generation': {type: 't', fallback: 0, isValid: Number.isSafeInteger},
    'hotkey': {type: 's', fallback: '<Super><Alt>space', isValid: isAccelerator},
    'logo': {type: 'b', fallback: true, isValid: () => true},
    'logo-scale': {type: 'u', fallback: 2, isValid: scale => scale >= 1 && scale <= 8},
    'language': {type: 's', fallback: 'es', isValid: language => ['es', 'en'].includes(language)},
};

/** Reads the options of Hello. Unknown keys are ignored. */
function parseOptions(options) {
    const parsed = {};
    for (const [key, {type, fallback, isValid}] of Object.entries(OPTIONS)) {
        const variant = options[key];
        if (!variant) {
            parsed[key] = fallback;
            continue;
        }
        requireArgument(variant.get_type_string() === type, `${key} has the wrong type`);
        parsed[key] = variant.deepUnpack();
        requireArgument(isValid(parsed[key]), `${key} is not valid`);
    }
    return parsed;
}

/** What exists only while Dilo is connected. */
class Session {
    constructor(owner, options, service) {
        this.owner = owner;
        this.generation = options['generation'];
        this.box = null;
        this._lastBoxId = 0;
        this._emit = (...args) => service.emit(this, ...args);
        this._parts = [];

        try {
            this._build(options, service);
        } catch (e) {
            this.destroy(new DiloError('Failed', 'the session could not start'));
            throw e;
        }
    }

    _build(options, service) {
        const own = part => {
            this._parts.push(part);
            return part;
        };
        this.canvas = own(new Canvas());
        this.labels = own(new Labels(this.canvas.labelLayer));
        this.logo = options['logo'] ? own(new Logo(this.canvas.logoLayer, {
            iconPath: service.iconPath,
            scale: options['logo-scale'],
            language: options['language'],
            onClicked: () => this._emit('HotkeyPressed'),
            onStop: () => this._emit('StopRequested'),
        })) : null;
        this.tracker = own(new WindowTracker(active =>
            this._emit('ActiveWindowChanged', GLib.Variant.new_tuple([active]))));
        this.input = own(new Input({
            enter: generation => this.enter(generation),
            generation: () => this.generation,
            flushWindow: () => this.tracker.flush(),
            setPassthrough: passthrough => this.logo?.setPassthrough(passthrough),
        }));
        this.hotkey = own(new Hotkey(
            () => !isLocked() &&
                (this.box !== null || Main.actionMode === Shell.ActionMode.NORMAL),
            () => this._emit('HotkeyPressed')));
    }

    /** Moves to a newer generation, which stops running input. */
    advance(generation) {
        if (generation <= this.generation)
            return;
        this.generation = generation;
        this.input.stop(new DiloError('Cancelled', 'a newer generation stopped the call'));
    }

    /** Checks the generation of a request. */
    enter(generation) {
        requireInteger(generation, 'generation');
        if (generation < this.generation)
            throw new DiloError('Stale', 'the generation is old');
        this.advance(generation);
    }

    show(labels, notice) {
        this.labels.show(labels, notice);
        if (this.labels.hasLabels) {
            this.input.watch(window =>
                this._emit('WindowInteracted', new GLib.Variant('(t)', [window])));
        } else {
            this.input.unwatch();
        }
    }

    openBox() {
        const id = this._lastBoxId + 1;
        this.box = new TypedBox(this.canvas.boxLayer, text => {
            this.box = null;
            if (text === null) {
                this.show([], '');
                this._emit('BoxCancelled', new GLib.Variant('(t)', [id]));
            } else {
                this.labels.setVisible(true);
                this._emit('BoxSubmitted', new GLib.Variant('(ts)', [id, text]));
            }
        });
        this._lastBoxId = id;
        this.labels.setVisible(false);
    }

    get boxId() {
        return this._lastBoxId;
    }

    /** Closes the box without a signal. */
    closeBox() {
        const box = this.box;
        this.box = null;
        box?.close();
    }

    /**
     * Undoes everything, input first. An error in one part must not keep the others,
     * so the first one is thrown at the end.
     */
    destroy(error) {
        const steps = [
            () => this.input?.stop(error),
            () => this.closeBox(),
            ...this._parts.reverse().map(part => () => part.destroy()),
        ];
        this._parts = [];
        const failures = [];
        for (const step of steps) {
            try {
                step();
            } catch (e) {
                failures.push(e);
            }
        }
        if (failures.length > 0)
            throw failures[0];
    }
}

export class Service {
    /**
     * @param {object} params - from the extension
     * @param {Gio.Settings|null} params.settings - the extension's settings
     * @param {Console} params.logger - the extension's logger
     * @param {string} params.iconPath - path of the logo
     * @param {string} params.version - the extension's version
     */
    constructor({settings, logger, iconPath, version}) {
        this.iconPath = iconPath;
        this._settings = settings;
        this._logger = logger;
        this._version = version;
        this._session = null;
        this._requestedHotkey = '';
        this._calls = new Set();
        this._hellos = new Map();
        this._cancellable = new Gio.Cancellable();
        this._object = null;
        this._nameId = 0;
        this._ownerChangedId = 0;
    }

    start() {
        const bus = Gio.DBus.session;
        this._ownerChangedId = bus.signal_subscribe(
            'org.freedesktop.DBus', 'org.freedesktop.DBus', 'NameOwnerChanged',
            '/org/freedesktop/DBus', DILO_NAME, Gio.DBusSignalFlags.NONE,
            (_bus, _sender, _path, _interface, _signal, params) =>
                this._onDiloOwnerChanged(params.deepUnpack()[2]));
        this._settings?.connectObject('changed::hotkey', () => {
            if (this._session)
                this._bindHotkey(this._session);
        }, this);

        const handlers = {};
        for (const method of METHODS) {
            handlers[`${method}Async`] = (params, invocation) =>
                this._receive(method, params, invocation);
        }
        this._object = Gio.DBusExportedObject.wrapJSObject(INTERFACE_XML, handlers);
        this._object.export(bus, OBJECT_PATH);
        this._nameId = Gio.bus_own_name_on_connection(bus, SHELL_NAME,
            Gio.BusNameOwnerFlags.DO_NOT_QUEUE, null,
            () => this._logger.warn('the D-Bus name is not available'));
    }

    /** Stops in the order that the contract gives for disable(). */
    stop() {
        const blocked = new DiloError('InputBlocked', 'the extension is stopping');
        const steps = [
            () => this._cancellable.cancel(),
            () => this._session?.input.stop(blocked),
            () => this._failCalls(() => true, blocked),
            () => this._endSession(blocked),
            () => this._settings?.disconnectObject(this),
            () => {
                if (this._ownerChangedId)
                    Gio.DBus.session.signal_unsubscribe(this._ownerChangedId);
            },
            () => {
                if (this._nameId)
                    Gio.bus_unown_name(this._nameId);
            },
            () => this._object?.unexport(),
        ];
        for (const step of steps) {
            try {
                step();
            } catch (e) {
                this._logUnexpected('stop', e);
            }
        }
        this._ownerChangedId = 0;
        this._nameId = 0;
        this._object = null;
    }

    /** Sends a signal only to the session's owner. */
    emit(session, signal, params = null) {
        if (session !== this._session || isLocked())
            return;
        try {
            Gio.DBus.session.emit_signal(session.owner, OBJECT_PATH, INTERFACE, signal, params);
        } catch (e) {
            this._logUnexpected(signal, e);
        }
    }

    _receive(method, params, invocation) {
        const call = new Call(method, invocation, (ended, error) => {
            this._calls.delete(ended);
            if (error && !QUIET_ERRORS.has(error.code))
                // The reason for InputBlocked is Dilo's own text and numbers, never content.
                this._logger.warn(error.code === 'InputBlocked'
                    ? `${method}: ${error.code}: ${error.message}` : `${method}: ${error.code}`);
        });
        this._calls.add(call);

        // Calls that arrive during a Hello of the same caller wait for its result.
        const hello = this._hellos.get(call.sender);
        if (!hello)
            this._dispatch(call, params);
        else if (hello.waiting.length < MAX_WAITING_CALLS)
            hello.waiting.push([call, params]);
        else
            call.fail(new DiloError('Busy', 'too many calls are waiting for Hello'));
    }

    async _dispatch(call, params) {
        try {
            if (call.method === 'Hello') {
                await this._hello(call, ...params);
                return;
            }
            const session = this._session;
            if (!session)
                throw new DiloError('NoSession', 'call Hello first');
            if (session.owner !== call.sender)
                throw new DiloError('NotAuthorized', 'the session belongs to another caller');
            call.reply(await this[`_do${call.method}`](session, call, ...params) ?? null);
        } catch (e) {
            this._fail(call, e);
        }
    }

    _fail(call, error) {
        // A call that has already ended rejects its own wait. That is not a new error.
        if (call.done)
            return;
        if (!(error instanceof DiloError)) {
            this._logUnexpected(call.method, error);
            error = new DiloError('Failed', 'internal error in the extension');
        }
        call.fail(error);
    }

    /** Logs where an error came from. Its message could quote private data. */
    _logUnexpected(what, error) {
        this._logger.error(`${what}: unexpected ${error?.name}\n${error?.stack ?? ''}`);
    }

    _failCalls(matches, error) {
        for (const call of [...this._calls]) {
            if (matches(call))
                call.fail(error);
        }
    }

    _endSession(error) {
        const session = this._session;
        if (!session)
            return;
        // Cleared first, so that nothing below sends a signal.
        this._session = null;
        try {
            session.destroy(error);
        } catch (e) {
            this._logUnexpected('session', e);
        }
        this._failCalls(call => call.sender === session.owner && call.method !== 'Hello', error);
    }

    _onDiloOwnerChanged(owner) {
        for (const [sender, hello] of this._hellos) {
            if (sender !== owner)
                hello.revoked = true;
        }
        if (this._session && this._session.owner !== owner)
            this._endSession(new DiloError('NoSession', 'Dilo has left the bus'));
    }

    _bindHotkey(session) {
        const own = this._settings?.get_string('hotkey') ?? '';
        try {
            return session.hotkey.bind(own || this._requestedHotkey);
        } catch (e) {
            this._logUnexpected('hotkey', e);
            return false;
        }
    }

    async _hello(call, minVersion, maxVersion, options) {
        const {sender} = call;
        const hello = {revoked: false, waiting: []};
        this._hellos.set(sender, hello);
        try {
            if (this._session?.owner === sender)
                this._endSession(new DiloError('Cancelled', 'a new session is starting'));

            await authorize(sender, this._cancellable);
            if (call.done)
                return;
            if (hello.revoked)
                throw new DiloError('NotAuthorized', 'the caller no longer owns the Dilo bus name');
            call.reply(this._startSession(sender, minVersion, maxVersion, options));
        } catch (e) {
            this._fail(call, e);
        } finally {
            this._hellos.delete(sender);
            for (const [waiting, params] of hello.waiting) {
                if (!waiting.done)
                    this._receiveAgain(waiting, params);
            }
        }
    }

    /** Dispatches a call that waited, or lets it wait for a second Hello before it. */
    _receiveAgain(call, params) {
        const hello = this._hellos.get(call.sender);
        if (hello)
            hello.waiting.push([call, params]);
        else
            this._dispatch(call, params);
    }

    _startSession(sender, minVersion, maxVersion, options) {
        requireArgument(minVersion <= maxVersion, 'min_version is above max_version');
        if (maxVersion < VERSION)
            throw new DiloError('UnsupportedVersion', 'Dilo is older than the extension');
        if (minVersion > VERSION)
            throw new DiloError('UnsupportedVersion', 'the extension is older than Dilo');
        const parsed = parseOptions(options);
        if (isLocked())
            throw new DiloError('InputBlocked', 'the screen is locked');

        this._endSession(new DiloError('NoSession', 'the session has ended'));
        this._requestedHotkey = parsed['hotkey'];
        this._session = new Session(sender, parsed, this);
        try {
            const hotkeyBound = this._bindHotkey(this._session);
            return new GLib.Variant(`(ua{sv}${WINDOW_TYPE})`, [
                VERSION,
                {
                    'extension-version': new GLib.Variant('s', this._version),
                    'hotkey-bound': new GLib.Variant('b', hotkeyBound),
                },
                this._session.tracker.snapshot().deepUnpack(),
            ]);
        } catch (e) {
            this._endSession(new DiloError('Failed', 'the session could not start'));
            throw e;
        }
    }

    _doGetActiveWindow(session) {
        if (isLocked())
            throw new DiloError('InputBlocked', 'the screen is locked');
        session.tracker.flush();
        return GLib.Variant.new_tuple([session.tracker.snapshot()]);
    }

    async _doShowOverlay(session, call, generation, window, labels, notice) {
        requireInteger(window, 'window');
        requireArgument(labels.length <= MAX_LABELS, 'too many labels');
        requireArgument(labels.every(([number, , , width, height]) =>
            number >= 1 && width >= 0 && height >= 0), 'a label is not valid');
        requireArgument([...notice].length <= MAX_NOTICE, 'the notice is too long');
        session.enter(generation);
        if ((labels.length > 0 || notice) && isLocked())
            throw new DiloError('InputBlocked', 'the screen is locked');
        if (labels.length > 0 && activeId() !== window) {
            session.tracker.flush();
            throw new DiloError('WindowMismatch', 'another window has focus');
        }
        session.show(labels, notice);
        await call.frame(PAINT_TIMEOUT_MS);
    }

    _doHideOverlay(session) {
        session.closeBox();
        session.show([], '');
    }

    _doSetStatus(session, _call, status) {
        requireArgument(status <= 3, 'unknown status');
        session.logo?.setStatus(status);
    }

    _doOpenBox(session, _call, generation) {
        session.enter(generation);
        if (!session.box) {
            if (isBlocked())
                throw new DiloError('InputBlocked', 'the screen is locked or Shell has the keyboard');
            session.openBox();
        }
        return new GLib.Variant('(t)', [session.boxId]);
    }

    async _doClick(session, call, generation, window, x, y) {
        requireInteger(window, 'window');
        await session.input.click(call, generation, window, x, y);
    }

    async _doScroll(session, call, generation, window, steps) {
        requireInteger(window, 'window');
        await session.input.scroll(call, generation, window, steps);
    }

    async _doPressKeys(session, call, generation, window, modifiers, keysym) {
        requireInteger(window, 'window');
        await session.input.pressKeys(call, generation, window, modifiers, keysym);
    }

    async _doTypeText(session, call, generation, window, text) {
        requireInteger(window, 'window');
        const typed = await session.input.typeText(call, generation, window, text);
        return new GLib.Variant('(u)', [typed]);
    }

    _doCancel(session, _call, generation) {
        requireInteger(generation, 'generation');
        session.advance(generation);
    }
}
