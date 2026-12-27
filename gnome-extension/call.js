// One pending D-Bus method call: a single reply, and waits that stop with it.

import GLib from 'gi://GLib';

import {DiloError} from './protocol.js';

export class Call {
    /**
     * @param {string} method - method name, for logs
     * @param {Gio.DBusMethodInvocation} invocation - the call to answer
     * @param {Function} onDone - called once with this call and its error or null
     */
    constructor(method, invocation, onDone) {
        this.method = method;
        this.sender = invocation.get_sender();
        this._invocation = invocation;
        this._onDone = onDone;
        this._error = null;
        this._abortWait = null;
    }

    get done() {
        return this._invocation === null;
    }

    /** Answers the call. Does nothing if it was already answered. */
    reply(value = null) {
        this._finish(null, invocation => invocation.return_value(value));
    }

    /** Fails the call at once and stops its wait. Does nothing if already answered. */
    fail(error) {
        this._finish(error, invocation =>
            invocation.return_dbus_error(error.dbusName, error.message));
    }

    _finish(error, answer) {
        const invocation = this._invocation;
        if (!invocation)
            return;
        this._invocation = null;
        this._error = error ?? new DiloError('Failed', 'the call has ended');
        try {
            answer(invocation);
        } finally {
            this._onDone(this, error);
            this._abortWait?.(this._error);
        }
    }

    /**
     * Waits for `arm(done)`, which returns a function that undoes it. Rejects as soon
     * as the call ends, so no source or handler outlives it.
     */
    _wait(arm) {
        if (this.done)
            return Promise.reject(this._error);

        return new Promise((resolve, reject) => {
            let disarm = null;
            const settle = (callback, value) => {
                if (!this._abortWait)
                    return;
                this._abortWait = null;
                disarm?.();
                callback(value);
            };
            this._abortWait = error => settle(reject, error);
            disarm = arm(value => settle(resolve, value));
        });
    }

    /** Waits for `promise`. */
    until(promise) {
        return this._wait(done => {
            promise.then(done);
            return () => {};
        });
    }

    /** Returns to the main loop for at least `ms` milliseconds. */
    sleep(ms) {
        return this._wait(done => {
            let id = GLib.timeout_add(GLib.PRIORITY_DEFAULT, ms, () => {
                id = 0;
                done();
                return GLib.SOURCE_REMOVE;
            });
            return () => {
                if (id)
                    GLib.source_remove(id);
            };
        });
    }

    /** Returns to the main loop until everything more urgent has been handled. */
    idle() {
        return this._wait(done => {
            let id = GLib.idle_add(GLib.PRIORITY_DEFAULT_IDLE, () => {
                id = 0;
                done();
                return GLib.SOURCE_REMOVE;
            });
            return () => {
                if (id)
                    GLib.source_remove(id);
            };
        });
    }

    /**
     * Waits until the stage has handled one more frame, which includes the input
     * events queued before it. Resolves to false if there is none within `timeout`
     * milliseconds.
     */
    frame(timeout) {
        return this._wait(done => {
            let timeoutId = 0;
            const frameId = global.stage.connect('after-update', () => done(true));
            timeoutId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, timeout, () => {
                timeoutId = 0;
                done(false);
                return GLib.SOURCE_REMOVE;
            });
            global.stage.schedule_update();
            return () => {
                global.stage.disconnect(frameId);
                if (timeoutId)
                    GLib.source_remove(timeoutId);
            };
        });
    }
}
