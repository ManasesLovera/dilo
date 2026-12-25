# Dilo

A voice remote control for the Linux desktop, written in Rust.

Say a short command in Spanish and it runs: show numbered labels on screen, click one
by number, type text, press keys, scroll, switch tabs or open apps. Dilo also does
dictation and is designed to work hands-free.

Dilo is not an AI agent. No language model decides what to do: commands are matched
against a fixed list.

> **Status: early development.** M1 works end to end through the Super+Space typed
> command box and `dilo cmd "..."`; voice, dictation and browser integration are still
> in progress. See [PLAN.md](PLAN.md) for the design, milestones and open decisions.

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
- Destructive actions, such as closing a window, need confirmation.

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
