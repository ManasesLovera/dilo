# Dilo

A voice remote control for the Linux desktop, written in Rust.

Say a short command in Spanish and it runs: show numbered labels on screen, click one
by number, type text, press keys, scroll, switch tabs or open apps. Dilo also does
dictation and is designed to work hands-free.

Dilo is not an AI agent. No language model decides what to do: commands are matched
against a fixed list.

> **Status: planning.** There is no application code yet. See [PLAN.md](PLAN.md) for
> the design, milestones and open decisions.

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
