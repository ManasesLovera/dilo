# Dilo

A voice remote control for the Linux desktop, written in Rust.

Say a short command in Spanish and it runs: show numbered labels on screen, click one
by number, type text, press keys, scroll, switch tabs or open apps. Dilo also does
dictation and is designed to work hands-free.

Dilo is not an AI agent. No language model decides what to do: commands are matched
against a fixed list.

> **Status: early development.** M1 typed commands, M2 local voice commands
> (Spanish and English, wake word and Super+Space) and M3 keys, typing, tabs and
> herdr tab control work end to end in tests. Dictation and browser integration
> are still in progress. See [PLAN.md](PLAN.md) for the design, milestones and
> open decisions.

## Planned commands

| Command | Action |
| --- | --- |
| `etiquetas` | Show numbered labels |
| `clic <número>` | Click a label |
| `escribe <texto>` | Type text |
| `dictado` | Start dictation |
| `borra` | Delete |
| `enter`, `tab`, `escape` | Press that key |
| `flecha arriba`, `flecha abajo` | Press an arrow key |
| `control c` | Press Ctrl+C |
| `sube`, `baja` | Scroll up or down |
| `abre <app>` | Open an app |
| `siguiente pestaña`, `pestaña anterior` | Switch tabs |
| `cierra pestaña` | Close the tab |
| `para` | Cancel everything |

## Local voice commands

Voice commands run offline with Vosk; no audio leaves the laptop for them. Say
`dilo` or `hey dilo` as the first words after silence, joined with a command
(`dilo etiquetas`, `hey dilo etiquetas`) or followed by a short pause and the
command. Dilo stays in Listening for 10 seconds of silence, and `para` or `stop`
cancels at once. A longer visible number is waited for 300 ms before clicking;
without one, Dilo does not wait.

Synthetic tests show that near-homophones such as `digo`, `digo etiquetas` and
`hey digo` can still trigger the wake word with the small Vosk models. This is a
documented residual risk pending live-voice testing; the measured rate is reported
by `cargo test --test speech residual_near_homophone_false_wakes_are_reported`.

A single command must stay in one language: the small Vosk models cannot mix Spanish
and English inside one command (for example `dilo labels` or `clic seven`). Wake
with `dilo` or `hey dilo`, pause, and then say the English command.

`Super+Space` starts listening without the wake word, and pressed again cancels.
To use only Super+Space, set `wake_word = false` in `$XDG_CONFIG_HOME/dilo/config.toml`:

```toml
wake_word = false
```

The typed-command box is no longer opened by Super+Space. Open it with `dilo box`
and send scripted commands with `dilo cmd "etiquetas"`. While idle, Vosk is not fed
audio during silence.

Default app aliases are configured in `config.rs`. `abre` and `open` launch only
configured aliases, without a shell. Sideboard is not in `PATH`: Dilo detects
`~/dev/sideboard/target/release/sideboard` or `~/dev/sideboard/target/debug/sideboard`,
and `[apps] sideboard = "/path/to/sideboard"` overrides it. Other aliases can be
overridden the same way:

```toml
[apps]
sideboard = "/opt/sideboard/sideboard"
terminal = ["ptyxis", "--new-window"]
```

## Keys, typing and tabs

`escribe` and `type` use a second, unrestricted local Vosk pass on the same
utterance, offline, and never type the command word. Line breaks in text become
spaces; Dilo never presses Enter by itself. Typing stops if the active window
changes or on `para` or `stop`.

`borra` and `delete` remove one word with Ctrl+Backspace in desktop apps and Ctrl+W
in terminals. Tab commands use Ctrl+Page_Down, Ctrl+Page_Up and Ctrl+W in desktop
apps; Ctrl+Shift+W closes a terminal tab. Terminals are detected by window class.
Keys can be overridden per app in `$XDG_CONFIG_HOME/dilo/config.toml`:

```toml
[keys."ptyxis"]
delete_word = "ctrl+w"
next_tab = "ctrl+Page_Down"
previous_tab = "ctrl+Page_Up"
close_tab = "ctrl+shift+w"
```

`cierra pestaña` and `close tab` run at once without confirmation. When the active
terminal runs herdr, tab commands control herdr's own tabs through `herdr tab`
(`list`, `focus` and `close`), staying inside the focused tab's workspace and
wrapping around. Dilo ties herdr to the active terminal window through its
`_NET_WM_PID` process tree and requires exactly one herdr TUI process. Ptyxis
shares one process and one `ptyxis-agent` across all windows and tabs, so Dilo
cannot tie a herdr tab to the active Ptyxis window; while herdr is present in a
Ptyxis process, tab commands show an uncertain notice, press no keys and close
nothing. The same safe notice is used for other shared-terminal processes, or
when herdr fails or times out.

### Chrome accessibility flag

Chrome exposes no clickable elements to AT-SPI unless it is started with `--force-renderer-accessibility`. Dilo's built-in `chrome` and `navegador` app aliases include that flag, and Dilo adds it when launching any Chrome binary through an app alias (`google-chrome`, `google-chrome-stable`, `chromium`, `chromium-browser` or `chrome`) unless it is already present. This is Dilo's own launcher: no system file is edited. If you start Chrome outside Dilo with your own user-level launcher, add the same flag there.

## Planned design

- **Commands:** recognized locally with Vosk, so they work offline.
- **Dictation:** Whisper through OpenRouter, with a daily spending cap.
- **Desktop labels:** read through AT-SPI, with a numbered grid as fallback.
- **Web labels:** a small browser extension for Chrome and Firefox.

## Target environment

The first version targets Ubuntu 26.04 with Xfce on X11. Wayland is out of scope.

## Privacy and safety

These are design requirements for the first version:

- Audio goes to the cloud only after activation, never continuously.
- Audio is not saved by default.
- Dilo never presses Enter by itself after typing or dictation.
- Closing a tab with `cierra pestaña` or `close tab` runs at once without
  confirmation; other destructive actions, such as closing a window, need
  confirmation.

## Chrome extension

The extension in `extension/` numbers the visible links, buttons and inputs of the
active tab, draws the labels and activates a numbered element itself. It covers
open shadow DOM and permitted iframes. It sends only numbers, rectangles and
fixed reasons to Dilo: no page text and no URLs. It is Manifest V3 with no build
step and asks only for the `nativeMessaging` permission. A fixed public key in the
manifest keeps the extension ID at `kdchdaofgggjglobnkgpfcdfjdpcnnno`; the private
key is not in the repository.

### Installing the native messaging host

Chrome reaches Dilo through a native messaging host that forwards messages to a
Unix socket at `$XDG_RUNTIME_DIR/dilo/browser.sock` with mode 0600. Nothing listens
on a network port. Install the host manifest and its launcher script with:

```bash
dilo install-native-host
```

It writes `com.manaseslovera.dilo.json` and the `dilo-native-host` launcher into
`$XDG_CONFIG_HOME/google-chrome/NativeMessagingHosts`, or
`~/.config/google-chrome/NativeMessagingHosts` when `XDG_CONFIG_HOME` is unset,
and prints the manifest path. `--dir <directory>` writes to another directory
instead. Then load `extension/` from `chrome://extensions` with Developer mode on.

`dilo native-host <origin>` is the relay Chrome starts from that manifest; do not
run it by hand. It accepts only the Dilo extension's origin and refuses every other
extension ID, then relays messages between Chrome and Dilo until either side
closes.

## Roadmap

| Milestone | Result |
| --- | --- |
| M0 | Throwaway checks of the main technical risks |
| M1 | Desktop labels and clicks with typed commands |
| M2 | Local voice commands and wake word |
| M3 | Keys, typing and terminal |
| M4 | Browser extension |
| M5 | Cloud dictation |
| M6 | Grid fallback, settings and autostart |
