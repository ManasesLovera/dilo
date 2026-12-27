# Dilo

A voice remote control for the Linux desktop, written in Rust.

Say a short command in Spanish or English and Dilo runs it: show numbered labels,
click one by number, type text, press keys, scroll, switch or close tabs, open apps,
or dictate through the cloud. Local commands use Vosk and work offline. Dilo is not
an AI agent: commands are matched against a fixed list.

## Status and what works

Version 0.1 implements M1 to M6 of [PLAN.md](PLAN.md), plus the pixel art tray icon
and the floating logo widget. Synthetic end-to-end tests on a private Xvfb display
verify both languages for every command, cancellation, offline local commands, the
Chrome extension, cloud dictation against a local fake server, settings errors,
autostart entry creation, the user install command and the floating logo widget.

The real Xfce session, live voice accuracy, real microphones (including unplugging the
headset), real everyday apps, real OpenRouter calls and an 8-hour run are still
**UNVERIFIED**. Real Xfce rendering and the floating logo on two physical monitors are
**UNVERIFIED**; it was tested on a private Xvfb with xfwm4 without a compositor. The
measured results and the exact UNVERIFIED list are in section 10 of
[PLAN.md](PLAN.md). Known limits are below.

## Requirements and setup

These steps target Ubuntu 26.04 with Xfce on X11 or GNOME 50 on Wayland. On GNOME, skip
the Xfce packages and login and follow "Setup: GNOME on Wayland" below. On other Wayland
desktops `dilo run` stops with a clear message. To use a nested X server from a Wayland
session, set `XDG_SESSION_TYPE=x11`.

### Setup: packages

On a fresh machine, install Xfce with Xorg, the build tools and the runtime libraries
you approved in PLAN.md section 7:

```bash
sudo apt install --no-install-recommends xserver-xorg xfce4
sudo apt install --no-install-recommends build-essential pkg-config clang \
  libasound2-dev libcairo2-dev at-spi2-core gir1.2-atspi-2.0 pipewire-alsa
sudo apt install --no-install-recommends espeak-ng   # optional, only for synthetic tests
```

Rust 1.97.1 and Cargo 1.97.1 are what this release was built with.

### Setup: Vosk library and models

Dilo links `libvosk.so` and reads the two small Vosk models from `~/.local/share/dilo/`.
The archives unpack with a nested directory, and these paths are expected:

```text
~/.local/share/dilo/vosk-linux-x86_64-0.3.45/vosk-linux-x86_64-0.3.45/libvosk.so
~/.local/share/dilo/vosk-model-small-es-0.42/vosk-model-small-es-0.42/
~/.local/share/dilo/vosk-model-small-en-us-0.15/vosk-model-small-en-us-0.15/
```

If they are not there yet, download and unpack them there:

```bash
mkdir -p ~/.local/share/dilo && cd ~/.local/share/dilo
curl -LO https://github.com/alphacep/vosk-api/releases/download/v0.3.45/vosk-linux-x86_64-0.3.45.zip
unzip vosk-linux-x86_64-0.3.45.zip
curl -LO https://alphacephei.com/vosk/models/vosk-model-small-es-0.42.zip
unzip vosk-model-small-es-0.42.zip
curl -LO https://alphacephei.com/vosk/models/vosk-model-small-en-us-0.15.zip
unzip vosk-model-small-en-us-0.15.zip
```

`build.rs` finds libvosk automatically there; `VOSK_LIB_DIR=/path/to/dir` overrides it
at build time.

### Setup: choose Xfce at login

Log out, choose the **Xfce** session on the login screen, and log in. GNOME stays
installed. Dilo's X11 overlay, global hotkey and XTEST input need an X11 session.

The real Xfce login, both monitors, sound and the status icon area are UNVERIFIED on
this laptop; see the first live test checklist below.

### Setup: GNOME on Wayland

On GNOME 50, Dilo works through a GNOME Shell extension; the two talk over the session
D-Bus as described in [docs/gnome-dbus.md](docs/gnome-dbus.md). `dilo run` chooses this
mode from `XDG_SESSION_TYPE` and `XDG_CURRENT_DESKTOP` and then needs no X server. It is
tested on a headless GNOME Shell 50; use in a real session with a screen is UNVERIFIED.

The hotkey is `Super+Alt+Space` on GNOME, because GNOME uses `Super+Space` itself. Where
this file says `Super+Space`, press that instead. In an Xwayland application, text with a
character that the keyboard layout lacks is pasted with Ctrl+V: a clipboard manager may
record it, and clipboard content that is not text is lost. Terminals refuse such text.

The extension accepts only the program that `dilo install` puts in `~/.local/bin/dilo`,
so run that first. Then copy the extension:

```bash
~/.local/bin/dilo install-gnome-extension
```

It writes to `~/.local/share/gnome-shell/extensions/dilo@manaseslovera.com/` and compiles
the settings schema with `glib-compile-schemas` (package `libglib2.0-bin`). The files are
embedded in the binary; `--from <directory>` installs another copy instead and
`--dir <directory>` names another extensions directory. It does not enable the extension
or change a setting.

User extensions must be allowed. If `gsettings get org.gnome.shell
disable-user-extensions` prints `true`, allow them:

```bash
gsettings set org.gnome.shell disable-user-extensions false
```

Save your work, log out and back in, and then run:

```bash
gnome-extensions enable dilo@manaseslovera.com
~/.local/bin/dilo run
```

If the extension stops, for example while the screen is locked, Dilo cancels what it was
doing, says so in the terminal and connects again when the extension is back.

### Setup: accessibility

Turn on desktop accessibility for this user (and restart your apps afterwards):

```bash
gsettings set org.gnome.desktop.interface toolkit-accessibility true
```

Without it, AT-SPI exposes no clickable elements and Dilo falls back to the numbered
grid. Chrome also needs `--force-renderer-accessibility`: Dilo's `chrome` and
`navegador` aliases add it automatically. Some apps check `org.a11y.Status` as well;
if an app exposes nothing in Xfce, the grid still works.

### Setup: build and install

From the repository root:

```bash
cargo build --release
target/release/dilo install
```

`dilo install` copies the running binary to `~/.local/bin/dilo` and copies
`libvosk.so` to `~/.local/lib/dilo/libvosk.so`. The binary's runtime path includes
`$ORIGIN/../lib/dilo`, so the installed copy keeps libvosk findable even if the
build directory moves. Add `~/.local/bin` to `PATH` if it is not already there:

```bash
export PATH="$HOME/.local/bin:$PATH"   # add to your shell profile
```

The install command only installs files under your home directory; it does not
enable autostart.

### Setup: Chrome extension

Install the native messaging host manifest, then load the extension in Chrome:

```bash
dilo install-native-host
```

It writes `com.manaseslovera.dilo.json` and the `dilo-native-host` launcher into
`$XDG_CONFIG_HOME/google-chrome/NativeMessagingHosts` (normally
`~/.config/google-chrome/NativeMessagingHosts`) and prints the manifest path.
`--dir <directory>` writes elsewhere. Then open `chrome://extensions`, enable
Developer mode, choose **Load unpacked**, and select the `extension/` folder.

The extension has the fixed ID `kdchdaofgggjglobnkgpfcdfjdpcnnno` and asks only for
`nativeMessaging`. Chrome must be started with `--force-renderer-accessibility`;
`abre chrome`, `open chrome`, `abre navegador` and `open navegador` do this for you.
If you start Chrome from a desktop launcher, add
`--force-renderer-accessibility` to your user-level launcher too (do not edit system
files).

`dilo native-host <origin>` is the relay Chrome starts; do not run it by hand. It
accepts only the Dilo extension origin and refuses every other extension ID.

### Setup: API key for cloud dictation

Cloud dictation uses OpenRouter. Export the key in the environment that starts Dilo,
never in the repository:

```bash
export OPENROUTER_API_KEY="sk-or-..."   # put this in your session environment, not in git
```

How to set it for the Xfce autostart session is UNVERIFIED; `.profile` or
`.xsessionrc` often works depending on your display manager. Without a key, dictation
shows `Dictation needs OPENROUTER_API_KEY; local commands still work`. The default
daily cap is $0.05; the key is never printed, logged or stored by Dilo. To use a
different environment file, start Dilo from a shell that has the key.

### Setup: autostart (optional)

After installing and checking the first live test, you can start Dilo when Xfce or
GNOME logs in. Dilo does not enable this itself. On GNOME, use the installed
`~/.local/bin/dilo` for this, because the entry starts the program that wrote it:

```bash
dilo install-autostart   # writes ~/.config/autostart/dilo.desktop
dilo remove-autostart    # removes that entry; running it again is harmless
```

The entry has `OnlyShowIn=XFCE;GNOME;`, so other desktops do not start it. When
Dilo starts, it waits for microphone capture and for the status area
(StatusNotifierWatcher and its host) if they are not ready yet, instead of failing.
`dilo install-autostart --dir <directory>` and `dilo remove-autostart --dir
<directory>` use another autostart directory. Startup after a real Xfce login is
UNVERIFIED; run `dilo run` manually for the first live test.

## Commands in both languages

Every command has a Spanish and an English form. The fixed grammar accepts the
command word in its own language; wake with `dilo` or `hey dilo` (or `Super+Space`),
then say the command.

| Spanish | English | Action |
| --- | --- | --- |
| `etiquetas` | `labels` | Show numbered labels |
| `clic <número>` | `click <number>` | Click a label or zoom into a grid cell |
| `escribe <texto>` | `type <text>` | Type text locally |
| `dictado` | `dictation` | Start cloud dictation |
| `borra` | `delete` | Delete one word |
| `enter`, `tab`, `escape` | same | Press that key |
| `flecha arriba` | `arrow up` | Press Arrow Up |
| `flecha abajo` | `arrow down` | Press Arrow Down |
| `control c` | `control c` | Press Ctrl+C |
| `sube` | `scroll up` | Scroll up |
| `baja` | `scroll down` | Scroll down |
| `abre <app>` | `open <app>` | Open an app alias |
| `siguiente pestaña` | `next tab` | Switch to the next tab |
| `pestaña anterior` | `previous tab` | Switch to the previous tab |
| `cierra pestaña` | `close tab` | Close the active tab at once |
| `para` | `stop` | Cancel everything |

## Voice, wake word and hotkey

Local voice commands run offline with Vosk; no audio leaves the laptop for them. Say
`dilo` or `hey dilo` as the first words after silence, joined with a command
(`dilo etiquetas`, `hey dilo etiquetas`) or followed by a short pause and the command.
Dilo stays in Listening for `listening_timeout_secs` of silence (10 s by default), and
`para` or `stop` cancels at once. A number that could continue to a longer visible
label waits 300 ms before clicking; if no longer label is visible it does not wait.

`Super+Space` (GNOME: `Super+Alt+Space`) starts listening without the wake word; pressed again it cancels. Set
`wake_word = false` to use only `Super+Space`; while idle, Vosk is not fed audio during
silence. The typed-command box opens with `dilo box`; scripted commands use
`dilo cmd "<command>"` (for example `dilo cmd "etiquetas"`). `dilo cmd` talks to the
running instance over `$XDG_RUNTIME_DIR/dilo/command.sock` (mode 0600).

The two small Vosk models hear the same audio, one per language. `para`/`stop` from
either model always wins; if only one model matches a whole command, or both match the
same action, it runs; for different numbers, the language that showed the current
labels or grid wins (`etiquetas` means Spanish, `labels` means English); for other
conflicts a fixed command beats free text, then the language of the last unambiguous
command wins, then `primary_language` (Spanish by default). Mixing Spanish and English
inside one command (for example `clic seven`) is not reliably supported by the fixed
grammar; wake with `dilo` or `hey dilo`, pause, then say the command in the other
language.

Synthetic tests show that near-homophones such as `digo`, `digo etiquetas` and
`hey digo` can still trigger the wake word with the small Vosk models. This residual
risk is pending live-voice testing.

## Settings

Settings live in `$XDG_CONFIG_HOME/dilo/config.toml`, normally
`~/.config/dilo/config.toml`. The file is optional; the example is
[config.example.toml](config.example.toml). Copy it there if you want to edit:

```bash
mkdir -p ~/.config/dilo
cp config.example.toml ~/.config/dilo/config.toml
```

An invalid value prints a clear message such as `dilo: config: min_confidence:
expected a number from 0 to 1; using the default`, uses that setting's default and
keeps applying the valid settings. A broken TOML file reports the parse error and uses
all defaults. A missing file is not an error. Errors appear on stderr.

| Setting | Default | Accepted values and meaning |
| --- | --- | --- |
| `listening_timeout_secs` | `10` | Whole number 1 to 600: silence before Listening returns to Idle |
| `min_confidence` | `0.6` | Number 0 to 1: recognitions below this are ignored |
| `end_silence_ms` | `160` | Whole number 100 to 2000: silence after speech that ends a command |
| `primary_language` | `"es"` | `"es"` or `"en"`: wins when the two models disagree and nothing else decides |
| `microphone` | system default | Device ID or part of its name, such as `"Headset"`; omit to follow and reconnect |
| `wake_word` | `true` | `true` accepts `dilo` and `hey dilo`; `false` leaves only `Super+Space` |
| `floating_logo` | `true` | `true` shows the floating logo widget; `false` hides it |
| `floating_logo_scale` | `2` | Whole number 1 to 8: logo multiplier (`2` draws 64x64) |
| `[apps]` | built-in aliases | Alias to a program string or list of a program and arguments |
| `[keys."<class>"]` | see below | `delete_word`, `next_tab`, `previous_tab`, `close_tab` chords |

Built-in app aliases include `chrome`, `navegador`, `terminal`, `editor`, `zed`,
`spotify`, `claude`, `sideboard`, `pizarra` and `agentes`. `abre` and `open` launch
only configured aliases, without a shell. Sideboard is detected at
`~/dev/sideboard/target/release/sideboard` or `.../debug/sideboard` if it is not in
`PATH`. Override an alias like this:

```toml
[apps]
sideboard = "/opt/sideboard/sideboard"
terminal = ["ptyxis", "--new-window"]
```

Key chords are per lowercase window class or `default`; a terminal class without its
own entry starts from the terminal defaults (`ctrl+w` delete word, `ctrl+shift+w`
close tab). Valid chord keys are a single letter or digit, or `BackSpace`, `Delete`,
`Tab`, `Escape`, `space`, `Home`, `End`, `Page_Up`, `Page_Down`, `Up`, `Down`, `Left`,
`Right` and `F1` to `F12`; modifiers are `ctrl`, `shift`, `alt` and `super`. Enter is
deliberately not accepted in a chord.

```toml
[keys."ptyxis"]
delete_word = "ctrl+w"
next_tab = "ctrl+Page_Down"
previous_tab = "ctrl+Page_Up"
close_tab = "ctrl+shift+w"
```

## Labels, grid and terminals

`etiquetas` and `labels` scan the active window through AT-SPI, number the visible
clickable elements in reading order and draw labels in a click-through overlay above
that window. `clic 1` and `click 1` click label 1; if there is no exact label, the
click zooms the grid. When the app exposes nothing, the same command shows the 8 by 6
numbered grid; clicks zoom through 4 by 3 to 3 by 3, where a click clicks the point, so
any 20 by 20 pixel target is reachable in three grid commands.

Labels expire after `listening_timeout_secs` while idle or when the window moves,
resizes, scrolls or loses focus; `para` and `stop` hide them and cancel pending work.
A cold scan has a 120 ms hard deadline and returns whatever was found; if nothing was
found the grid is shown. In terminals (`Ptyxis`, `xterm` and similar window classes)
`etiquetas` shows a short notice instead of labels; typing, keys and scrolling still
work there.

`para` and `stop` cancel everything: pending scans, typing, clicks, herdr actions and
plain and cloud dictation. Closing a tab with `cierra pestaña` or `close tab` runs at
once without confirmation.

## Floating logo widget

A small Dilo logo floats at the top center of the primary monitor with a small top
margin. It is an override-redirect ARGB window that never takes keyboard focus or
changes the active window; it stays above other windows and moves back to the primary
monitor when monitors change. The artwork is the exact `assets/logo/logo.map` pixel
art drawn at `floating_logo_scale` times its 32 by 32 size (2 draws 64 by 64 with
nearest-neighbor pixels and transparency). Without a compositor the SHAPE extension
clips the bounding and input regions to the visible pixels, so there is no black box.
Idle shows only the logo and does no redraws.

Listening and Dictating show a small rounded gray pill just below the logo with a
short word and a round stop button. While a command or cloud transcription is running
the pill shows the working word. The words follow `primary_language`: Spanish shows
`Escuchando`, `Dictando` and `Trabajando`; English shows `Listening`, `Dictating` and
`Working`. Recognized speech is never shown. Clicking the logo does the same as
`Super+Space`; clicking the stop button does the same as `para`/`stop`. Clicks outside
the visible logo and pill pass through to the app below, and labels or the grid draw
above the widget. When a label or grid click targets a point under the widget, Dilo
empties the widget input region for that click so the app underneath receives it. The
widget never appears as the active window or in AT-SPI label scans. The tray icon is
unchanged. Set `floating_logo = false` to turn the widget off; an invalid
`floating_logo_scale` prints a clear error and uses the default 2.

## Keys, typing and tabs

`escribe` and `type` use a second, unrestricted local Vosk pass on the same utterance,
offline, and never type the command word. Line breaks become spaces and Dilo never
presses Enter by itself. Typing stops if the active window changes or on `para`/`stop`.

`borra` and `delete` remove one word with Ctrl+Backspace in desktop apps and Ctrl+W in
terminals. Tab commands use Ctrl+Page_Down, Ctrl+Page_Up and Ctrl+W in desktop apps,
and Ctrl+Shift+W closes a terminal tab. When the active terminal runs herdr, tab
commands control herdr's own tabs through `herdr tab` (`list`, `focus`, `close`),
staying in the focused tab's workspace and wrapping around. Dilo requires exactly one
herdr TUI process in the active terminal's process tree. Ptyxis shares one process and
one `ptyxis-agent` across windows and tabs, so Dilo cannot tie a herdr tab to the
active Ptyxis window; while herdr is present in a Ptyxis process, tab commands show a
safe uncertain notice, press no keys and close nothing. The same notice is used for
other shared terminal processes or when herdr fails or times out. Real herdr tabs are
tested with a fake `herdr` executable only.

## Chrome extension and pages

The extension in `extension/` numbers the visible links, buttons and inputs of the
active tab, draws labels and activates a numbered element itself. It covers open
shadow DOM and permitted iframes. It sends only numbers, rectangles and fixed reasons
to Dilo, never page text or URLs. It is Manifest V3 with no build step and asks only
for `nativeMessaging`. On pages where content scripts cannot run (such as
`chrome://` pages) or when the extension is not connected, Dilo falls back to the
grid. Labels painted by the extension come from the extension; `para` and `stop`
clear them. Closing the browser does not affect Dilo, and no network port is opened.

## Cloud dictation

Say `dictado` or `dictation` to start, then speak; say `para` or `stop` alone (or
press `Super+Space`) to cancel a request in flight. Local Vosk keeps listening for
those stop words during dictation; the same words inside a sentence are sent as
text. The recorded utterance is sent to OpenRouter `/api/v1/audio/transcriptions`
with automatic language detection and the primary model `openai/whisper-large-v3-turbo`;
`openai/whisper-large-v3` is the backup model on transient or malformed failures.
The response is cleaned of tags, control characters and line breaks and typed only if
the window that had focus when dictation started still has focus. Dilo never presses
Enter for dictation.

A daily cap of $0.05 is enforced before sending, with a local ledger at
`$XDG_STATE_HOME/dilo/openrouter_usage.json` (normally
`~/.local/state/dilo/openrouter_usage.json`) recording seconds, cost and request
count. At the cap, with no key, with no network or with a provider error, Dilo shows a
fixed overlay notice, logs only the fixed notice text and returns to local commands.
Audio is never saved by Dilo and the API key is never printed or logged. Only the local
fake server has been tested; real OpenRouter calls and real provider latency are
UNVERIFIED. The approval for up to $0.05 of live testing remains unspent.

## Privacy and safety

- Local voice commands, labels, keys, typing and tabs run offline. A release check
  under `strace` saw no `AF_INET`/`AF_INET6` syscalls during local commands.
- Audio goes to the cloud only after `dictado`/`dictation` activation, never
  continuously, and never before activation. Audio is not saved by default.
- The OpenRouter key comes from `OPENROUTER_API_KEY` in the environment. It is never
  committed, logged, printed or placed in error messages.
- The Chrome extension sends only numbers, rectangles and fixed reasons; no page text,
  no URLs. The native messaging relay opens no network port and accepts only the Dilo
  extension origin. The browser socket is mode 0600 in a mode 0700 directory.
- Dilo never presses Enter by itself after typing or dictation. Closing a tab with
  `cierra pestaña` or `close tab` runs at once without confirmation; there is no
  confirmation state and v1 has no command that closes windows or quits apps. The
  tray's Quit item exits Dilo.
- Tests never use the real microphone, the real herdr session, the user's Chrome
  profile or the real OpenRouter API; they use synthetic speech, a fake `herdr`, a
  temporary Chrome profile and a local fake server.

## Known limits

- Xfce on X11 and GNOME 50 on Wayland only. GNOME is tested only on a headless Shell. On
  GNOME, apps in a sandbox (Flatpak) can hide their process ID and then use the grid.
  Scrolling a Wayland app can leave labels in the old place until they expire.
- The real Xfce session, dual monitors, audio routing and status icon area are
  UNVERIFIED. Real Xfce rendering of the floating logo and its repositioning on two
  physical monitors are UNVERIFIED; it was tested on a private Xvfb with xfwm4 and no
  compositor.
- Synthetic speech measures speed, not accuracy with your voice. Wake-word
  near-homophones can trigger falsely; real voice accuracy is UNVERIFIED.
- A single command mixing Spanish and English is not reliably supported.
- `escribe`/`type` free text is weaker than fixed commands and was not exact for all
  synthetic phrases; real voice accuracy is UNVERIFIED. If XTEST typing fails in a
  specific app, the clipboard fallback is not implemented in v1.
- Microphone switching code is kept, but headset testing is deferred; the laptop
  internal microphone is the focus. A pinned `microphone` waits for that device.
- Real apps are UNVERIFIED: Chrome pages use the extension when it is loaded; Ptyxis,
  Claude Code, dani and herdr tab keys need a live check; Claude Desktop, Spotify
  (snap) and Zed may expose no AT-SPI elements and then use the grid. Firefox is
  postponed; the extension is for Chrome only.
- Cloud dictation real network latency, provider routing, clips up to 10 seconds and
  the live $0.05 cap are UNVERIFIED. Only local fake-server latency was measured.
- The 8-hour stability run has not been done; a 30+ minute run is reported in PLAN.md.

## First live test checklist

Run these in the real Xfce session after the setup steps, with `dilo run` in a
terminal first. Keep `para`/`stop` or `Super+Space` handy to cancel.

### Checklist: microphones

1. Start with the internal microphone: say `hey dilo etiquetas`, click a label, and
   say `para`; repeat `Super+Space + etiquetas`.
2. Check that the status icon shows Idle, Listening and Dictating and that Quit exits
   Dilo cleanly. Check the floating logo at the top center of the primary monitor in
   Idle, Listening (`Escuchando`/`Listening`), Dictating (`Dictando`/`Dictating`) and
   while a command or transcription runs (`Trabajando`/`Working`); click the logo to
   toggle listening, click the red stop button, confirm clicks pass through outside the
   logo and pill, and check it follows the primary monitor with two monitors.
3. Plug in the C-Media headset while Dilo runs and repeat one command; unplug it and
   repeat again. The internal microphone is the tested focus; headset switching is
   deferred and UNVERIFIED.
4. Set `wake_word = false`, restart, and confirm wake words do nothing while
   `Super+Space` still works.
5. Test `dictado` and `dictation` once with your key, say a short sentence, then test
   `para` during a request; check that the text lands only in the original window.

### Checklist: everyday apps

| App | Try | What to confirm |
| --- | --- | --- |
| Chrome | `abre chrome`, load the extension, `etiquetas`, `clic 1` | Labels from the extension, click activates the element, `cierra pestaña`/`close tab` closes only the active tab; a `chrome://` page falls back to the grid |
| Ptyxis | `abre terminal`, `etiquetas`, `escribe hola`, `borra`, `enter`, `flecha arriba` | Terminal notice instead of labels, typing/keys/delete work; with herdr running tab commands show the uncertain notice and change nothing |
| herdr | In a terminal running one herdr TUI, `siguiente pestaña`, `pestaña anterior`, `cierra pestaña` and English forms | Real herdr tabs focus/close in the focused workspace; if Dilo cannot tie the process, it must show a notice and do nothing |
| Claude Desktop | `etiquetas` on its window, `clic 1` | AT-SPI labels appear and click; otherwise grid works |
| Claude Code | In its terminal, `escribe`, `borra`, `control c`, `flecha arriba`, `enter` | Text and keys reach Claude Code; `borra` removes one word; `para` cancels long typing |
| dani | Same checks as Claude Code in its terminal | Typing, delete-word and keys work; no Enter is sent by Dilo itself |
| Zed | `etiquetas` / `labels`, then `clic` grid path | AT-SPI labels if exposed; otherwise the 8 by 6 grid zooms and clicks the target |
| Spotify (snap) | `etiquetas`, `clic`, `sube`, `baja` | AT-SPI labels if exposed; otherwise grid and scroll work |
| Sideboard | `abre pizarra`, `etiquetas`, `clic` on Export or a menu | AT-SPI label click opens the menu; otherwise grid reaches the control |

## Development and checks

The checks are:

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo audit
```

Tests that need X11, D-Bus, audio models or Chrome skip with a clear message when
those are missing. They use private Xvfb displays, temporary directories and
synthetic speech; see PLAN.md section 6 and section 10 for how latency, memory and
idle CPU were measured.

`cargo test --test gnome_app` runs Dilo and the extension on a private headless GNOME
Shell 50 with its own home and D-Bus session. It needs GNOME Shell, Xwayland and GTK 3
and 4 for Python; `DILO_REQUIRE_GNOME=1` makes a missing one an error.

### Continuous integration

[GitHub Actions](.github/workflows/ci.yml) runs these checks and a release build on
Ubuntu 26.04 for every pull request and every push to `main`. The run summary of the
Test job lists skipped and ignored tests; the GNOME session job runs `gnome_app`. The live OpenRouter test never runs there.
