// Verifies that a D-Bus caller is the installed Dilo of this user. See "Authorizing
// the caller" in docs/gnome-dbus.md, including what this cannot protect against.

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

import {DILO_NAME, DiloError} from './protocol.js';

const BUS_TIMEOUT_MS = 2000;

function callBus(method, name, replyType, cancellable) {
    return new Promise((resolve, reject) => {
        Gio.DBus.session.call(
            'org.freedesktop.DBus', '/org/freedesktop/DBus', 'org.freedesktop.DBus',
            method, new GLib.Variant('(s)', [name]), new GLib.VariantType(replyType),
            Gio.DBusCallFlags.NONE, BUS_TIMEOUT_MS, cancellable,
            (connection, result) => {
                try {
                    resolve(connection.call_finish(result).deepUnpack()[0]);
                } catch (e) {
                    reject(e);
                }
            });
    });
}

function queryInfo(path, attributes, flags, cancellable) {
    const file = Gio.File.new_for_path(path);
    return new Promise((resolve, reject) => {
        file.query_info_async(attributes, flags, GLib.PRIORITY_DEFAULT, cancellable,
            (_file, result) => {
                try {
                    resolve(file.query_info_finish(result));
                } catch (e) {
                    reject(e);
                }
            });
    });
}

function check(condition, message) {
    if (!condition)
        throw new DiloError('NotAuthorized', message);
}

async function verify(sender, cancellable) {
    check(await callBus('GetNameOwner', DILO_NAME, '(s)', cancellable) === sender,
        'the caller does not own the Dilo bus name');

    const credentials =
        await callBus('GetConnectionCredentials', sender, '(a{sv})', cancellable);
    const uid = credentials['UnixUserID']?.deepUnpack();
    const pid = credentials['ProcessID']?.deepUnpack();
    check(uid === new Gio.Credentials().get_unix_user(), 'the caller is another user');
    check(Number.isInteger(pid) && pid > 0, 'the caller has no known process');

    const installed = await queryInfo(
        GLib.build_filenamev([GLib.get_home_dir(), '.local', 'bin', 'dilo']),
        'standard::type,unix::uid,unix::mode,id::file',
        Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS, cancellable);
    check(installed.get_file_type() === Gio.FileType.REGULAR,
        'the installed dilo is not a regular file');
    check(installed.has_attribute('unix::uid') &&
        installed.get_attribute_uint32('unix::uid') === uid,
    'the installed dilo belongs to another user');
    check(installed.has_attribute('unix::mode') &&
        (installed.get_attribute_uint32('unix::mode') & 0o022) === 0,
    'the installed dilo is writable by others');

    // Following the link reaches the running file even if its path was replaced.
    const running = await queryInfo(`/proc/${pid}/exe`, 'id::file',
        Gio.FileQueryInfoFlags.NONE, cancellable);
    const id = installed.get_attribute_string('id::file');
    check(id && running.get_attribute_string('id::file') === id,
        'the caller is not the installed dilo; run dilo install and restart it');

    check(await callBus('GetNameOwner', DILO_NAME, '(s)', cancellable) === sender,
        'the caller no longer owns the Dilo bus name');
}

/** Resolves if `sender` is the installed Dilo, else rejects with `NotAuthorized`. */
export async function authorize(sender, cancellable) {
    try {
        await verify(sender, cancellable);
    } catch (e) {
        if (e instanceof DiloError)
            throw e;
        throw new DiloError('NotAuthorized', 'the caller could not be verified');
    }
}
