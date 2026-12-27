# GNOME D-Bus contract

Status: protocol version 1, implemented. This is the full agreement between
the Dilo GNOME Shell extension ("the extension") and the Rust GNOME backend ("Dilo").
Each side can be written from this document alone. MUST, MUST NOT, SHOULD and MAY have
their RFC 2119 meaning.

Target: GNOME Shell 50 on Wayland. The extension does what a Wayland application
cannot: see windows, draw over them, own the hotkey and send input. Speech, commands,
AT-SPI, herdr and dictation stay in Dilo.

## Names and types

| Item | Value |
| --- | --- |
| Bus | Session bus |
| Extension UUID | `dilo@manaseslovera.com` |
| Extension bus name | `com.manaseslovera.Dilo.Shell` |
| Object path | `/com/manaseslovera/Dilo/Shell` |
| Interface | `com.manaseslovera.Dilo.Shell1` |
| Dilo bus name | `com.manaseslovera.Dilo` |
| Error prefix | `com.manaseslovera.Dilo.Error.` |

- The extension owns its name on GNOME Shell's shared session connection
  (`Gio.DBus.session`), the same connection that owns `org.gnome.Shell`. It exports the
  object before it requests the name.
- Dilo requests its name with `DO_NOT_QUEUE` and without `ALLOW_REPLACEMENT`. If the
  name is taken, Dilo exits with `already running`.
- Neither name is D-Bus activatable. Dilo sets the no-auto-start flag on every call.
- The interface has no properties, because standard property reads would bypass the
  caller check below.
- Every `t` value MUST be at most 2^53 - 1, so JavaScript numbers hold it exactly.
  Larger values are `InvalidArguments`.

### Window type

A window is the struct `(tusu(iiii)(iiii)ddi)`, called WINDOW below:

| # | Type | Field | Meaning |
| --- | --- | --- | --- |
| 0 | `t` | `id` | `Meta.Window.get_id()`: stable while the window exists. `0` means no window has focus |
| 1 | `u` | `pid` | Client process ID, `0` if unknown |
| 2 | `s` | `app_id` | `Meta.Window.get_wm_class()` in lowercase (the Wayland app ID, or the X11 class), empty if unknown |
| 3 | `u` | `client_type` | `0` Wayland, `1` X11 through Xwayland |
| 4 | `(iiii)` | `frame` | Frame rect: x, y, width, height |
| 5 | `(iiii)` | `buffer` | Buffer rect: x, y, width, height |
| 6 | `d` | `client_scale` | Stage units per client unit, see Scaling |
| 7 | `d` | `monitor_scale` | Scale of the window's monitor, for example `1.5` |
| 8 | `i` | `monitor` | Monitor index, `-1` if none |

With `id` 0: `pid` is 0, `app_id` is empty, both rects are the primary monitor, both
scales are that monitor's, and `client_type` is 0. Window titles are never sent.

The active window is the one with keyboard focus (`global.display.focus_window`). A
focused dialog is its own window. Dilo's own overlay, logo and typed box are never
reported.

## Coordinates

Every coordinate and size on the wire is in **stage units**: the space of
`Meta.Window.get_frame_rect()`, `global.stage` and pointer positions. The origin is the
top left of the whole layout, x grows right and y grows down. Values can be negative.
Physical pixels never appear on the wire.

### Scaling

Mutter has two layout modes, and stage units differ between them:

| Layout mode | One stage unit is | `client_scale` for a Wayland client |
| --- | --- | --- |
| Logical, the GNOME 50 default, needed for fractional scaling | One logical pixel | `1.0` |
| Physical | One device pixel | The monitor's whole-number scale |

- In logical mode a 3840 by 2160 monitor at 150% is 2560 by 1440 stage units.
- Neither side multiplies by `monitor_scale` to place labels or clicks. It is there for
  diagnostics and for drawing sharp text.
- The extension computes `client_scale` as the width of
  `window.protocol_to_stage_rect()` applied to a 1000 by 1000 rect, divided by 1000. This
  covers both layout modes and Xwayland, so it MUST NOT be guessed from the monitor.
- Rects are integers because Mutter's are. Dilo rounds to the nearest integer after
  scaling, and only once.

### Monitors

All monitors share the one stage space, so a point needs no monitor index. Monitors can
have different scales and need not start at y 0. A window can span two; `monitor` is
the one Mutter assigns it. Labels outside every monitor are clipped, not moved to
another one.

### Frame and buffer rects

A window that draws its own decorations has a buffer larger than what the user sees,
because the buffer includes the shadow:

```text
buffer (x, y) +-----------------------------+
              |  shadow                     |
              |   frame (x, y) +---------+  |
              |                | visible |  |
              |                +---------+  |
              +-----------------------------+
```

- `frame` is what the user sees. It is the window geometry for the grid, for clipping
  labels and for Dilo's `ActiveWindowInfo::geometry`.
- `buffer` is the whole surface. Without shadows both are equal.

### Mapping AT-SPI coordinates

Dilo asks AT-SPI for WINDOW coordinates, never SCREEN: on Wayland an application does
not know its position. Toolkits disagree on where WINDOW coordinates start. GTK 4 starts
at the visible frame; others can start at the buffer corner. Dilo therefore chooses the
origin for each window:

1. Read the WINDOW extents of the accessible top-level window: width `w`, height `h`.
2. If `w * client_scale` and `h * client_scale` are both within 2 of the `frame` size,
   the origin is the `frame` corner.
3. Otherwise, if both are within 2 of the `buffer` size, it is the `buffer` corner.
4. Otherwise use the `frame` corner.

Then, for an element at `(ax, ay, aw, ah)`:

```text
x      = origin.x + ax * client_scale
y      = origin.y + ay * client_scale
width  = aw * client_scale
height = ah * client_scale
```

The result is clipped to `frame`. Example: `frame` (126, 123, 800, 600), `buffer`
(100, 100, 852, 652), `client_scale` 1. A GTK 4 window reports 800 by 600, so its button
at (24, 380) is at (150, 503). A toolkit that reports 852 by 652 gives that button as
(50, 403), which also lands on (150, 503).

## Sessions and versions

A session starts with a successful `Hello`. Until then every other method fails with
`NoSession`. There is at most one session, and it belongs to one unique bus name.

1. Dilo owns `com.manaseslovera.Dilo`, subscribes to the signals and watches
   `com.manaseslovera.Dilo.Shell`.
2. When that name has an owner, Dilo checks that the same unique name also owns
   `org.gnome.Shell`. If not, it MUST NOT send anything to it.
3. Dilo calls `Hello`. The extension authorizes the caller, see Security.
4. The reply carries the version, information and the active window. All later calls
   go to the extension's unique name, not to the well-known name.

`Hello` takes the lowest and highest version Dilo speaks. The extension picks the
highest version both speak, and both sides follow it for the whole session. If there is
none, it fails with `UnsupportedVersion`, and the message says which side is older. This
document is version 1.

- New optional keys in `options` and `info` do not change the version. Unknown keys MUST
  be ignored.
- A new method, signal or changed meaning needs a new version.
- A changed signature needs a new interface name, `Shell2`.

Another `Hello` from the same caller ends the old session as if Dilo had left and starts
a new one: running input stops, and the old overlay, typed box, logo and hotkey are
removed before the reply. Signals sent before the reply to `Hello` belong to the old session, and Dilo
drops them.

### Hello options

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `client-version` | `s` | empty | Dilo's version, for messages only |
| `generation` | `t` | `0` | Dilo's current generation |
| `hotkey` | `s` | `<Super><Alt>space` | Accelerator in GTK syntax, empty for none |
| `logo` | `b` | `true` | Show the floating logo |
| `logo-scale` | `u` | `2` | 1 to 8; the logo is 32 times this many stage units |
| `language` | `s` | `es` | `es` or `en`, for the logo's status word |

A known key with the wrong type or an invalid value fails with `InvalidArguments`.

### Hello info

| Key | Type | Meaning |
| --- | --- | --- |
| `extension-version` | `s` | For messages only |
| `hotkey-bound` | `b` | Whether the hotkey works in this session |

The user can choose another accelerator, or none, in the extension's settings. It then
replaces the `hotkey` option, and `hotkey-bound` is about the one in use.

If `hotkey-bound` is false, Dilo prints a warning and keeps running: the wake word, the
logo and `dilo box` still work.

## Generations and cancelling

The generation is Dilo's cancellation counter. It only grows. `para`, `stop`, the hotkey
and other cancellations increase it, and older work must not run.

The session keeps a `current` generation, first set by `Hello`. For each request that
carries a generation `g`:

- `g < current`: fail with `Stale` and do nothing.
- `g == current`: go on.
- `g > current`: first act as if `Cancel(g)` had arrived, answer the stopped call, then
  go on.

`Cancel(g)` with `g > current` sets `current = g` and stops running input before its next
character. The stopped call fails with `Cancelled`, and any key or button still held is
released. With `g <= current` it does nothing. `Cancel` always succeeds, and it does not
touch the overlay or the typed box; `HideOverlay` does that.

Dilo MUST watch its generation while a call is pending, at least every 10 ms, and send
`Cancel` at once when it changes. It MUST NOT wait for the pending reply first.

Events already handed to Mutter cannot be recalled. That is why the checks run before
every character and not once per request.

## Requests

The extension handles messages in the order they arrive. `Hello` is the one that needs
asynchronous work; a call that arrives during it waits for its result.

`Click`, `Scroll`, `PressKeys` and `TypeText` are **input methods**. Dilo sends the next
one only after the previous reply. If one arrives while another runs, it fails with
`Busy`. All other methods work while input runs.

Before its first event, an input method returns to the main loop once at low priority and
then makes the checks below. If Shell was stalled, a `Cancel` or `Hello` already waiting
behind the request is handled first, so an outdated click or key does not run late.

### Input checks

Every input method takes `window`, the `id` of the window the request is meant for. The
extension makes these checks in this order, and does nothing if one fails:

1. The caller is authorized and has a session, else `NotAuthorized` or `NoSession`.
2. The arguments are valid, else `InvalidArguments`.
3. The generation is current, else `Stale`.
4. No other input method is running, else `Busy`.
5. Input is allowed: the session is not locked (`Main.sessionMode.isLocked`,
   `Main.screenShield.locked`), no Shell dialog, menu, overview or typed box has the
   keyboard (`Main.actionMode` is `Shell.ActionMode.NORMAL`), else `InputBlocked`. This
   also keeps input out of Shell's password prompts.
6. The active window's `id` equals `window`, else `WindowMismatch`.
7. The user holds no Shift, Control, Alt or Super key and no mouse button. The extension
   waits up to 500 ms for their release, repeats checks 3, 5 and 6, and otherwise fails
   with `InputBlocked`. Without this, the Super key of the hotkey would turn typed text
   into shortcuts.

`window` 0 means "no window has focus". It is valid only for `Click` and `Scroll`; the
keyboard methods fail with `InvalidArguments`.

### Pointer target

For `Click` and `Scroll`, the topmost thing at the point must belong to the expected
window: the window itself, or a popup or dialog whose transient parents lead to it. With
`window` 0 no window may be there. Dilo's own overlay and logo are ignored and MUST let
the event through to the window below. A panel, notification or other window at the
point gives `PointBlocked`.

### Methods

| Method | In | Out | Dilo waits |
| --- | --- | --- | --- |
| `Hello` | `u` min_version, `u` max_version, `a{sv}` options | `u` version, `a{sv}` info, WINDOW active | 3 s |
| `GetActiveWindow` | none | WINDOW active | 500 ms |
| `ShowOverlay` | `t` generation, `t` window, `a(uiiii)` labels, `s` notice | none | 1 s |
| `HideOverlay` | none | none | 1 s |
| `SetStatus` | `u` status | none | 1 s |
| `OpenBox` | `t` generation | `t` box_id | 1 s |
| `Click` | `t` generation, `t` window, `i` x, `i` y | none | 2 s |
| `Scroll` | `t` generation, `t` window, `i` steps | none | 2 s |
| `PressKeys` | `t` generation, `t` window, `u` modifiers, `u` keysym | none | 2 s |
| `TypeText` | `t` generation, `t` window, `s` text | `u` typed | 5 s + 30 ms per character |
| `Cancel` | `t` generation | none | 1 s |

When a wait runs out, Dilo treats the request as failed and never repeats it. If it was
an input method, Dilo increases its shared generation and sends `Cancel` with it. After
two timeouts in a row the extension counts as stalled, see Extension stalls.

### Method: ShowOverlay

Replaces all labels and any notice. Each label is `(number, x, y, width, height)`; the
rect is the element or grid cell. The extension draws a round badge with the number
inside the rect's top left corner, moved only as far as needed to stay on its monitor.

- If `labels` is not empty, `window` must be the active window, else `WindowMismatch`.
  If it is empty, `window` is ignored.
- `notice` is a short fixed message near the top left of the primary monitor, or empty.
- At most 1000 labels with numbers from 1, and 200 characters of notice.
- Empty labels and an empty notice clear the overlay.
- The overlay never takes focus or pointer events. The order from the bottom is windows,
  logo, labels and notice, typed box.
- The reply is sent once the content is on the stage and the next frame is painted, or
  after 100 ms if no frame comes.

### Method: HideOverlay

Removes labels and notice, and closes an open typed box without a signal. It has no
generation, always succeeds and can be repeated.

### Method: SetStatus

`0` idle, `1` listening, `2` dictating, `3` working; others are `InvalidArguments`. The
logo sits at the top centre of the primary monitor, 12 units below the top of its work
area. Idle shows only the logo. The others add a pill with a word and a stop button:

| Status | `es` | `en` |
| --- | --- | --- |
| 1 | Escuchando | Listening |
| 2 | Dictando | Dictating |
| 3 | Trabajando | Working |

Clicking the logo sends `HotkeyPressed`; the stop button sends `StopRequested`. Neither
changes the active window. With `logo` false, `SetStatus` succeeds and shows nothing.

### Method: OpenBox

Opens a one-line text box at the top centre of the primary monitor, with the keyboard.
`box_id` identifies it in the signals; it is never 0 or reused in a session. If a box is
already open, it stays as it is and its `box_id` is returned. If the screen is locked or
another Shell dialog is open, it fails with `InputBlocked`.

- Text is limited to 512 characters. Control characters are not accepted.
- Enter closes the box, shows the previous labels and notice again and sends
  `BoxSubmitted`, even if the text is empty.
- Escape, or losing the keyboard for another reason, closes the box, clears the labels
  and notice and sends `BoxCancelled`.
- While the box is open, the active window is still the one that had focus before.
  Opening and closing the box MUST NOT send `ActiveWindowChanged`. On Enter, the window
  has its focus back before `BoxSubmitted` is sent.
- The text is cleared from the box as soon as it closes.
- The hotkey MUST still work while the box is open and send `HotkeyPressed`, not type
  into the box. The extension leaves the box open; Dilo cancels as usual and closes it
  with `HideOverlay`, so its text is never submitted. In other Shell dialogs and while
  locked, the hotkey does nothing.

### Method: Click

Moves the pointer to `(x, y)`, checks the target again, then presses and releases the
primary button once. A point outside every monitor is `InvalidArguments`. The pointer
stays there.

### Method: Scroll

Sends `steps` wheel clicks: positive scrolls down, negative up. Valid values are -10 to
10 without 0; Dilo uses 3 and -3. It scrolls at the pointer. If the pointer is not over
the expected window, the extension first moves it to the centre of the window's frame
and checks again, else `PointBlocked`. With `window` 0 the pointer is never moved.

### Method: PressKeys

Presses the modifiers, taps the key and releases the modifiers in reverse order.
`modifiers` is a sum of `1` Shift, `2` Control, `4` Alt and `8` Super. `keysym` is an X11
keysym from this list; anything else is `UnsupportedKey`:

| Keys | Keysyms |
| --- | --- |
| `a` to `z`, always lowercase | `0x61` to `0x7a` |
| `0` to `9` | `0x30` to `0x39` |
| space | `0x20` |
| BackSpace, Tab, Return, Escape | `0xff08`, `0xff09`, `0xff0d`, `0xff1b` |
| Home, End, Page_Up, Page_Down | `0xff50`, `0xff57`, `0xff55`, `0xff56` |
| Left, Up, Right, Down | `0xff51`, `0xff52`, `0xff53`, `0xff54` |
| Delete | `0xffff` |
| F1 to F12 | `0xffbe` to `0xffc9` |

Return is allowed only with `modifiers` 0, and Dilo sends it only when the user says or
types `enter`. The extension never presses Return on its own. If the keyboard layout has
no key for an allowed keysym, the call fails with `UnsupportedKey`.

### Method: TypeText

Types `text` into the active window and returns the number of characters typed, where a
character is one Unicode scalar value.

- `text` has 1 to 4096 characters. Dilo splits longer text and sends each part after the
  previous one succeeds.
- Dilo replaces control characters, line breaks, U+2028 and U+2029 with spaces. The
  extension MUST still fail with `InvalidArguments` if one is present, before typing
  anything, so text can never press Enter.
- Before **every** character the extension checks the generation, the lock and Shell
  dialog state and the active window. On a change it stops with `Cancelled`,
  `InputBlocked` or `WindowMismatch`. Characters already typed stay.
- After at most 4 characters it returns to the main loop for at least 1 ms, so `Cancel`,
  focus changes and drawing are handled.
- A character that cannot be typed MUST NOT be dropped silently. The extension finds
  this out before typing and fails with `UnsupportedText`. Mutter's `notify_keyval` only
  logs a warning when the layout has no such key.
- One request uses one path for all its characters: virtual keys, or a commit through
  Shell's input method. Mixing them could change the order.
- It never adds Enter. It uses the clipboard only as described next.
- Clipboard paste: if the active window is an X11 client (Xwayland), no input method has
  focus and the layout lacks a character, the extension saves the clipboard text, puts
  the whole text there, repeats the checks, sends Ctrl+V and restores the saved text
  after about 500 ms, or at once if the call stops, but only if the clipboard still holds
  the pasted text. Known terminals fail with `UnsupportedText` instead. Content that is
  not text is lost, a clipboard manager may record the text, and neither is logged.

### Signals

Every signal is **unicast** to the session's unique name, because window data and typed
commands are private. In GJS, `Gio.DBusConnection.emit_signal()` takes the destination
as its first argument; `Gio.DBusExportedObject.emit_signal()` broadcasts and MUST NOT be
used. Without a session nothing is sent. Dilo ignores signals from any other sender.

| Signal | Arguments | Sent when |
| --- | --- | --- |
| `ActiveWindowChanged` | WINDOW active | Focus moved, or the active window moved, resized, closed, or changed scale, monitor or `app_id` |
| `WindowInteracted` | `t` window | The user clicked or scrolled in the active window while labels are visible |
| `HotkeyPressed` | none | The hotkey was pressed (once, without key repeat) or the logo clicked |
| `StopRequested` | none | The logo's stop button was clicked |
| `BoxSubmitted` | `t` box_id, `s` text | Enter in the typed box |
| `BoxCancelled` | `t` box_id | The typed box closed without Enter |

- `ActiveWindowChanged` for a focus change is sent at once. Moves and resizes MAY be
  merged to one per frame, but the last state is always sent.
- When focus leaves for a moment, for example during a window switch, `id` 0 is sent.
- An input call that ends with `WindowMismatch` is answered after the matching
  `ActiveWindowChanged`.
- `WindowInteracted` is best effort: Shell does not see every event that goes to a
  Wayland client. The extension MAY poll the pointer buttons while labels are visible. A
  wheel or touchpad scroll can be missed, so labels can stay in the wrong place until
  they expire. It MUST NOT be sent for Dilo's own input.
- Dilo ignores a `box_id` other than the one it opened last, and any after
  `HideOverlay`.

## Errors

Names start with `com.manaseslovera.Dilo.Error.`. Messages are for people, in English.
They MUST NOT contain typed text, window titles or `app_id`.

| Name | Meaning | What Dilo does |
| --- | --- | --- |
| `NotAuthorized` | The caller is not the verified Dilo | Explain; exit at startup, else wait for a new owner |
| `NoSession` | No `Hello` yet, or the session ended | Cancel the request, call `Hello` once |
| `UnsupportedVersion` | No common version | Say which side to update; exit at startup, else wait for a new owner |
| `InvalidArguments` | A value is out of range | Cancel the request and log the error name |
| `Stale` | The generation is old | Cancel the request |
| `Cancelled` | Stopped by a newer generation | Cancel the request |
| `Busy` | Another input method is running | Cancel the request and log the error name |
| `InputBlocked` | Locked, a Shell dialog is open, or keys are held | Cancel the request |
| `WindowMismatch` | Another window has focus | Cancel the request |
| `PointBlocked` | Something else is at the point | Cancel the request |
| `UnsupportedKey` | Key not allowed or not on the layout | Cancel the request and log the error name |
| `UnsupportedText` | A character cannot be typed | Cancel the request and log the error name |
| `Failed` | Any other failure in the extension | Cancel the request and log the error name |

Dilo treats an unknown error as `Failed`. "Cancel the request" means that the backend
answers the core with `DesktopEvent::Cancelled`. No failed input is ever repeated.

## Restarts and the lock screen

The extension runs only in the `user` session mode, so `metadata.json` MUST NOT list
`unlock-dialog`. GNOME Shell then disables it when the screen locks and enables it after
unlocking. Locking, disabling and updating therefore look the same to Dilo: the
extension's name disappears.

### Extension stops

In `disable()` the extension, in this order:

1. Stops running input and releases every held key and button.
2. Answers pending calls with `InputBlocked`.
3. Removes the overlay, box, logo and hotkey, and restores anything it overrode.
4. Ends the session, releases its name and removes the object.

When Dilo sees the name lose its owner (`NameOwnerChanged`), it:

1. Answers every pending request with `Cancelled`, without waiting for a reply.
2. Sends the core `Stop`, then `ActiveWindow` with window 0, no PID, an empty class and
   the last known primary monitor.
3. Answers every later request with `Cancelled` at once. Nothing is queued for later.
4. Keeps running. When the name has an owner again, it starts a new session with `Hello`
   and its current generation, and sends the current status with `SetStatus`. Labels, a
   notice or a box from before are not restored.

At startup, Dilo waits up to 10 s for the name. Then it exits with an error that says how
to install and enable the extension.

If `Hello` returns an error on a reconnect, Dilo prints it and tries again only when the
name's owner changes. If `Hello` times out, the rules for a stall apply.

### Extension stalls

GNOME Shell can stop answering for a while and keep its name, so no owner change follows.
After two timeouts in a row, or one timed-out `Hello` on a reconnect, Dilo:

1. Does steps 1 to 3 above, as if the name had lost its owner.
2. Calls `Hello` with its current generation, and repeats it 2 s after each timeout until
   it gets a reply or the owner changes. Only one `Hello` is pending at a time, and late
   replies to earlier ones are ignored.
3. On success, continues as after a restart: the new `Hello` has cleared the old overlay
   and box, and Dilo sends the current status with `SetStatus`.
4. If the reply is an error, waits for the owner to change. If the owner changes first,
   stops retrying and follows Extension stops.

Any reply, including an error, resets the count of timeouts. At startup, a `Hello` that
times out is repeated in the same way within the 10 s limit.

### Dilo stops

The extension watches `com.manaseslovera.Dilo`. When the session's unique name no longer
owns it, for any reason, the extension at once stops input, releases held keys, removes
the overlay, box, logo and hotkey, and ends the session. Its own name stays, ready for
the next `Hello`. Dilo needs no goodbye call.

### GNOME Shell stops

On Wayland this ends the user's session, and Dilo with it. If Dilo loses the session bus
it exits.

### Screen locks during a request

`disable()` covers this. The extension still checks for the lock before every request and
character, because the lock state can change before `disable()` runs. While locked, no
input method, overlay or box works, and no window data is sent.

## Security

This interface can type and click anywhere in the session. A plain object on the session
bus would give that to every program that can reach the bus.

### Authorizing the caller

On `Hello` the extension makes all these checks and fails with `NotAuthorized` if any
fails or cannot be made. It takes the sender from the D-Bus message, never from an
argument.

1. The sender's unique name is the current owner of `com.manaseslovera.Dilo`
   (`GetNameOwner`).
2. `GetConnectionCredentials` for that unique name gives a `UnixUserID` equal to Shell's
   own user ID, and a `ProcessID`.
3. The installed binary, `.local/bin/dilo` under the user's home directory, is a regular
   file (not a symbolic link), belongs to that user and is not writable by group or
   others.
4. `/proc/<ProcessID>/exe` and the installed binary are the same file. Compare the GIO
   attribute `id::file`, which holds device and inode, and follow the `exe` link. Do not
   compare path text: a replaced binary keeps its old path.
5. After reading `exe`, the sender still owns the name. The bus drops a name when its
   connection closes, so this narrows the window for a reused process ID.

The extension then keeps the unique name as the session's owner. Unique names are never
reused while the bus runs. Every later call MUST come from that name and is refused as
soon as it stops owning `com.manaseslovera.Dilo`. The file checks are not repeated, so an
updated binary needs a restart of Dilo.

- File and bus reads are asynchronous, so they never block the desktop.
- Every method except `org.freedesktop.DBus.Introspectable` and
  `org.freedesktop.DBus.Peer` needs this check, including `GetActiveWindow`.
- `ProcessFD` in the credentials is the better way to pin a process. GJS code MAY use it
  if it can resolve the descriptor, but `ProcessID` MUST work.
- There is no setting or variable that turns the check off. A development build has to be
  installed with `dilo install` before it can connect.

### Checking the extension

Dictated text goes to whoever answers. Dilo sends calls only to a unique name that owns
both `com.manaseslovera.Dilo.Shell` and `org.gnome.Shell`.

### Privacy rules

- Neither side logs typed text, box text, notices, window titles, `app_id`, coordinates
  or keysyms, at any log level. The extension logs only method names, error names and
  lengths.
- The extension writes nothing to disk and keeps text only until the call ends.
- The extension opens no network connection and starts no program.

### Remaining risks

The check stops accidents and simple misuse: other programs, scripts and `busctl` cannot
call the interface. It is **not** a barrier against malicious software that already runs
as the same user without a sandbox. Such a program can, for example:

- replace `~/.local/bin/dilo`, or start it with `LD_PRELOAD` or under a debugger;
- open the bus connection itself, pass it to a child process and then execute the real
  `dilo`, so that the process ID looks right while the child controls the connection;
- use Dilo as intended: `dilo cmd` and its socket type text for any process of the user;
- watch the session bus with a monitor connection, which shows typed text and window data;
- change the extension's files in the user's home directory.

Linux gives no protection between programs of one user, so no check in this interface
can close these. Sandboxed applications are different: Flatpak's default bus filter does
not let them see these names. An application that was given the whole session bus has the
same power as an unsandboxed one.

Users who do not accept this should not enable the extension. Checks for the lock screen,
Shell dialogs and the expected window still hold for every caller.

## Notes for the extension

These explain the environment; the behaviour above is what counts.

- **Hotkey conflict:** GNOME uses `Super+Space` for the next input source
  (`switch-input-source`). The extension MUST NOT change the user's settings. It MAY
  override the action while a session is active, for example with
  `Main.wm.setCustomKeybindingHandler()`, if it restores Shell's own handler afterwards.
  Otherwise it reports `hotkey-bound` false.
- **Virtual input:** `Clutter.VirtualInputDevice` takes stage units for pointer motion
  and keysyms for keys. Create the devices when a session starts and drop them when it
  ends.
- **Input order:** the asynchronous check in `Hello` means later calls must be held back
  until it is done.

## Mapping to the Rust interface

The Rust backend implements the rules in `src/backend.rs`. It adds a `Backend` variant
and returns it from `Backend::for_session` for `Session::GnomeWayland`.

| `DesktopRequest` | Call |
| --- | --- |
| `ShowLabels` | `ShowOverlay`; window 0 if there are no labels, otherwise the last reported window |
| `HideLabels` | `HideOverlay` |
| `OpenBox` | `OpenBox` |
| `WidgetStatus` | `SetStatus` |
| `Perform` with `Click` | `Click` |
| `Perform` with `Scroll` | `Scroll` with 3 or -3 |
| `Perform` with `Press` | `PressKeys` |
| `Perform` with `Type` or `TypeInWindow` | `TypeText` |
| `Perform` with `DeleteWord` or `Tab` | `PressKeys` with the chord for the window's class, after the herdr check in `tab_keys` |

The `window` argument of an input method is `Perform::window`, the window the core had
seen when it decided. It is not the backend's own latest window, which can already be a
newer one. For `TypeInWindow` with a window, that window is used. If there is none, the
backend answers `Cancelled`. For `DeleteWord` and `Tab`, the backend uses the class and
PID of its last reported window only if its ID is the expected one, else `Cancelled`.

| From the extension | `DesktopEvent` |
| --- | --- |
| Active window in the `Hello` reply | `ActiveWindow` |
| `ActiveWindowChanged` | `ActiveWindow`, then `WindowChanged` |
| `WindowInteracted` | `WindowChanged` |
| `HotkeyPressed` | `Hotkey` |
| `StopRequested` | `Stop` |
| `BoxSubmitted` | `Typed` with a new command ID, or nothing if the text is blank |
| `BoxCancelled` | `TypedBox { open: false }` |
| Successful reply | `Done` |
| Any error or timeout | `Cancelled` |

`ActiveWindowInfo` takes `window` from `id`, `class` from `app_id` and `geometry` from
`frame`. The backend also has to give the AT-SPI scan `buffer` and `client_scale`.

## Introspection XML

```xml
<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
  "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="com.manaseslovera.Dilo.Shell1">
    <method name="Hello">
      <arg name="min_version" type="u" direction="in"/>
      <arg name="max_version" type="u" direction="in"/>
      <arg name="options" type="a{sv}" direction="in"/>
      <arg name="version" type="u" direction="out"/>
      <arg name="info" type="a{sv}" direction="out"/>
      <arg name="active" type="(tusu(iiii)(iiii)ddi)" direction="out"/>
    </method>
    <method name="GetActiveWindow">
      <arg name="active" type="(tusu(iiii)(iiii)ddi)" direction="out"/>
    </method>
    <method name="ShowOverlay">
      <arg name="generation" type="t" direction="in"/>
      <arg name="window" type="t" direction="in"/>
      <arg name="labels" type="a(uiiii)" direction="in"/>
      <arg name="notice" type="s" direction="in"/>
    </method>
    <method name="HideOverlay"/>
    <method name="SetStatus">
      <arg name="status" type="u" direction="in"/>
    </method>
    <method name="OpenBox">
      <arg name="generation" type="t" direction="in"/>
      <arg name="box_id" type="t" direction="out"/>
    </method>
    <method name="Click">
      <arg name="generation" type="t" direction="in"/>
      <arg name="window" type="t" direction="in"/>
      <arg name="x" type="i" direction="in"/>
      <arg name="y" type="i" direction="in"/>
    </method>
    <method name="Scroll">
      <arg name="generation" type="t" direction="in"/>
      <arg name="window" type="t" direction="in"/>
      <arg name="steps" type="i" direction="in"/>
    </method>
    <method name="PressKeys">
      <arg name="generation" type="t" direction="in"/>
      <arg name="window" type="t" direction="in"/>
      <arg name="modifiers" type="u" direction="in"/>
      <arg name="keysym" type="u" direction="in"/>
    </method>
    <method name="TypeText">
      <arg name="generation" type="t" direction="in"/>
      <arg name="window" type="t" direction="in"/>
      <arg name="text" type="s" direction="in"/>
      <arg name="typed" type="u" direction="out"/>
    </method>
    <method name="Cancel">
      <arg name="generation" type="t" direction="in"/>
    </method>
    <signal name="ActiveWindowChanged">
      <arg name="active" type="(tusu(iiii)(iiii)ddi)"/>
    </signal>
    <signal name="WindowInteracted">
      <arg name="window" type="t"/>
    </signal>
    <signal name="HotkeyPressed"/>
    <signal name="StopRequested"/>
    <signal name="BoxSubmitted">
      <arg name="box_id" type="t"/>
      <arg name="text" type="s"/>
    </signal>
    <signal name="BoxCancelled">
      <arg name="box_id" type="t"/>
    </signal>
  </interface>
</node>
```

## Sources

Checked on 2026-12-26 against GNOME Shell 50.1, Mutter 18 libraries and D-Bus 1.16.2.

- [D-Bus specification](https://dbus.freedesktop.org/doc/dbus-specification.html):
  names, `GetConnectionCredentials`, `ProcessFD`.
- [GNOME Shell session modes](https://gjs.guide/extensions/overview/anatomy.html):
  extensions in `user` mode are disabled when the session locks.
- [GTK 4 `gtkatspiutils.c`](https://github.com/GNOME/gtk/blob/790ab649/gtk/a11y/gtkatspiutils.c):
  WINDOW coordinates are summed widget bounds. A
  [measured case](https://github.com/xa11y/xa11y/pull/677) shows they start inside the
  shadow.
- [GNOME 50 release notes](https://release.gnome.org/50/): fractional scaling is on by
  default.

Not verified, because nothing here has been run yet: the AT-SPI origin of toolkits other
than GTK 4, `client_scale` with Xwayland at fractional scales, and how each application
reacts to synthetic input.
