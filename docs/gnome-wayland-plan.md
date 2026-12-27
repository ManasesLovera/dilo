# GNOME on Wayland plan

## Current state

| Piece | Where | State |
| --- | --- | --- |
| Backend interface, D-Bus contract | `origin/main` `719f725` | Landed (#17) |
| GNOME Shell extension | `bf655c3` (#19) | Not on `main` |
| Rust GNOME backend | `27b4cec` (#20) | Not on `main` |
| CI | `df46dbc`, `55fe546` (#18) | Open, green |

The tree of `719f725` equals `525425d`, the parent of `bf655c3`. Test merges of the GNOME work and of the CI branch showed no conflicts.

Target versions: Ubuntu 26.04.1, GNOME Shell and Mutter 50.1, GTK 4.22.4, at-spi2 2.60.4, Rust 1.97.1, zbus 5.19.0, atspi 0.30.0.

## Options and choice

| Need | Chosen | Rejected |
| --- | --- | --- |
| Overlay, active window | Shell extension | A normal Wayland client cannot place itself over other windows or see which one is active |
| Hotkey | `grab_accelerator` in the extension | GlobalShortcuts portal: adds a permission dialog |
| Input | Clutter virtual devices in the extension | RemoteDesktop portal and libei: consent dialog, and absolute motion needs a screen cast stream. uinput: `/dev/uinput` is root-only here |
| Text | `Main.inputMethod.commit()`, then keys, then clipboard for Xwayland | Keys alone: Mutter drops characters missing from the layout |
| Label positions | AT-SPI WINDOW extents plus the window rects | SCREEN extents: Wayland apps do not know their position |
| Tray | Existing `ksni` icon | None needed: Ubuntu's AppIndicator extension is enabled here |
| Autostart | `OnlyShowIn=XFCE;GNOME;`, already in #20 | None |

No new crate is needed. #20 makes zbus a direct dependency at the version already locked.

## Results from the headless session

- Working: connection, typing `hola canción ñandú`, delete word, Enter, scroll, `para`, the grid and a clean exit.
- `Super+Alt+Space` is free and fires.
- Clipboard paste of `ñandú é €` works in an Xwayland GTK 3 app.
- Chrome accepts committed text and keys when run with `--disable-gpu`. With the default GPU setup it received no input in the headless session.
- The merged code passes `clippy --all-targets --all-features -D warnings`. Its test suite was not run.

## Defects to fix

| # | Defect | Cause |
| --- | --- | --- |
| 1 | GTK 4 apps never get labels, only the grid | GTK 4 reports `Sensitive` but not `Enabled`; the filter requires both |
| 2 | Clicks miss in Xwayland windows with a system title bar | The AT-SPI size matches neither rect, or the reported origin is not (0, 0) and is ignored |
| 3 | A click can fail with `PointBlocked` when the pointer starts in the top left corner | One axis of the first motion was clipped there, probably by the hot corner barrier. Seen in a separate test extension; `_movePointer` sends one motion |
| 4 | Accented text is refused in Xwayland apps | The layout lacks the character; the user chose clipboard paste |

## Implementation steps

### Step 1: land the existing work

In the worktree `~/dev/worktrees/dilo/feat/gnome-on-wayland-in-dilo`:

```bash
git fetch origin
git merge --ff-only origin/main
git cherry-pick bf655c3 27b4cec df46dbc 55fe546
```

If #18 has been merged by then, skip its two commits. Do not touch the main checkout.

### Step 2: labels for GTK 4

- In `src/labels/mod.rs`, remove the `State::Enabled` requirement from `visible_and_enabled`; keep `Sensitive`. This is shared with X11.
- Leave `required_states()` in `src/labels/atspi.rs` alone. It serves the Collection query, which GTK 4 lacks, so GTK 4 uses the tree walk.
- Add a unit test for a control with `Sensitive` but no `Enabled`, and one without `Sensitive`.

### Step 3: window origin

`cold_scan` discards the x and y of `window_extents`. Pass them to `Surface::origin`, and apply these rules in order:

1. The size fits `frame`: base is the frame corner.
2. The size fits `buffer`: base is the buffer corner.
3. System title bar: with `dw = frame.w - w*scale` and `dh = frame.h - h*scale`, if `dw` is -2 to 16 and `dh` is 2 to 80, then `border = max(dw/2, 0)` and base is `(frame.x + border, frame.y + dh - border)`.
4. Otherwise `None`, handled as today.

Then subtract the window's own x and y, times `scale`, from the base.

Measured cases for unit tests, all at scale 1:

| Toolkit | Frame | Buffer | AT-SPI window | Expected origin |
| --- | --- | --- | --- | --- |
| GTK 4 Wayland | 390,266 500x300 | 376,254 528x329 | 0,0 500x300 | 390,266 |
| GTK 3 Wayland | 390,243 500x347 | 364,220 552x399 | 0,0 552x399 | 364,220 |
| GTK 4 Xwayland | 390,248 500x337 | 365,223 550x387 | 0,0 500x300 | 390,285 |
| GTK 3 Xwayland, title bar | 390,248 500x337 | 365,223 550x387 | 0,-37 500x337 | 390,285 |
| Chrome Wayland | 127,39 1026x755 | 115,29 1050x780 | 0,0 1050x780 | 115,29 |

Rules 1 to 3 and step 2 were prototyped: labelled buttons were then clicked correctly in every GTK case except the fourth row. Subtracting the window's x and y is the fix for that row and has not been run.

### Step 4: pointer motion

In `_movePointer` (`gnome-extension/input.js`), send the same absolute motion again while the pointer is not at the target, within the existing 250 ms limit. A second motion landed exactly in every test run.

### Step 5: hotkey

- Default to `<Super><Alt>space` in `gnome-extension/service.js`, and make the Rust GNOME backend send it explicitly in `Hello`.
- Update the schema description, `gnome-extension/README.md`, `docs/gnome-dbus.md`, `README.md` and the comments in `config.example.toml` and `src/config.rs`.
- Keep the `Super+Space` override code for users who set that hotkey themselves. X11 is unchanged.

### Step 6: clipboard paste

Only in `typeText`, only for an X11 client, and only when `canType` fails for some character:

1. Run the usual input checks and save the current clipboard text.
2. Set the clipboard to the whole text, check again, and send Ctrl+V.
3. After about 500 ms, restore the saved text, but only if the clipboard still holds Dilo's text.
4. Restore at once on cancel, session end or `disable()`.

Other rules:

- Refuse known X11 terminal classes with `UnsupportedText`, because Ctrl+V does not paste there.
- Keep the control character check, so a paste cannot contain a line break.
- Never log clipboard content.
- Replace "It never uses the clipboard" in the contract. Document that clipboard managers may record the text and that non-text content is lost.

### Step 7: installer and documentation

- Embed the extension files with `include_bytes!` so `dilo install-gnome-extension` works without the sources; keep `--from`. The branch comments already ask for this.
- `README.md` must say that user extensions have to be allowed. They are disabled on this machine (`disable-user-extensions` is `true`), so the user must run:

```bash
gsettings set org.gnome.shell disable-user-extensions false
```

- Update the README status and limits, PLAN.md section 0, and the "not run yet" note in `docs/gnome-dbus.md`.

## Test plan

### Unit and regression tests

Run the full suite with `CARGO_TARGET_DIR` on disk, because a build takes about 6 GB and filled the `/tmp` quota here.

Baseline at `13f9d75`: everything passed except `dictation_app`, which ended with an unexplained SIGTERM in the full run and passed alone. Investigate it if it returns.

### Headless GNOME test

Add `tests/gnome_app.rs`, following the private-session pattern of the other tests:

- Use `dbus-run-session`, a temporary `HOME` and `XDG_RUNTIME_DIR` (mode 0700), and `GSETTINGS_BACKEND=keyfile` with the extension enabled and `disable-user-extensions=false`.
- Start `gnome-shell --headless --virtual-monitor 1280x800 --wayland-display <name>`.
- Run `dilo install` into the temporary `HOME`. The extension accepts only `~/.local/bin/dilo`.
- Set `LIBGL_ALWAYS_SOFTWARE=1` for Dilo and the test apps.
- Cover GTK 4 and GTK 3, on Wayland and Xwayland: type accented text, delete, Enter, label and click the button, scroll, `para`.
- Also cover the first click from the corner, clipboard restore, typing stopping on a focus change, the extension being disabled while running, and a killed Dilo leaving nothing on screen.
- Skip with a `SKIP` message when a tool is missing.

Working drafts are in `/tmp/dilo-coder/` (`drive3.py`, `app.py`, `keyfile`). The patched copy is in `/tmp/dilo-land/`. Both are temporary.

## CI design

Keep the workflow from #18: format, audit, clippy, release build, tests and extension checks on `ubuntu-26.04`, with pinned actions and checksums.

- Add a `GNOME session` job that runs `cargo test --locked --test gnome_app`. Install `gnome-shell`, `gir1.2-gtk-4.0`, `gir1.2-gtk-3.0`, `python3-gi`, `at-spi2-core`, `xwayland` and `dbus`, plus the Vosk files the other jobs fetch.
- Fail early if a prerequisite is missing, so the test cannot skip silently.
- A headless Shell has not been tried on a GitHub runner. If it cannot start there, report that; do not hide it with `continue-on-error`.

## Risks

- **Security:** while connected, the extension can type and click anywhere. The caller check does not stop malware already running as the same user.
- **GNOME updates:** the extension uses private Shell APIs and declares only version 50.
- **Scrolling:** Shell cannot see wheel events sent to Wayland apps, so labels can stay in the wrong place until they expire.
- **Shared filter:** step 2 also affects X11, so the X11 AT-SPI tests must pass.

## Not verifiable without the real session

- Fractional scaling, two monitors, and lock and unlock.
- Autostart, the tray icon, microphones and voice.
- Ptyxis, Claude Desktop, Spotify, Zed and Sideboard, and Chrome with its normal GPU setup.

## Sources

Mutter 50.1 source (`meta-virtual-input-device-native.c`), the installed Shell 50.1 JavaScript, the [RemoteDesktop portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html), the [GlobalShortcuts portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html), the [GNOME 50 porting guide](https://gjs.guide/extensions/upgrading/gnome-shell-50.html), [toolkit origin measurements](https://github.com/agent-sh/computer-use-linux/pull/583) and the [runner images](https://github.com/actions/runner-images).

## Outcome on 2026-12-27

All steps are implemented, with these differences and results:

- The window offset rule of step 3 now has a passing run: clicks land in a GTK 3 Xwayland window with a system title bar, and the headless test fails without the rule.
- The fix of step 4 was not enough. On the CI runner the pointer starts in the top left corner, and the clipped motion itself opened the overview. The extension now first steps 1 unit off a top or left edge. This did not reproduce locally, so only the CI job covers it.
- A fifth defect appeared while writing the test: the first AT-SPI connection can fail or take seconds while the accessibility registry starts, and Dilo then offered only the grid until restarted. It now keeps connecting in the background.
- Nothing was run in a real GNOME session, and the CI job has not been confirmed by this document.
- The `/tmp` paths named in this plan were temporary working copies.
- The zbus advisory RUSTSEC-2026-0724 was published after the plan was written. `ksni` now uses zbus 6.9.0; `atspi` still needs zbus 5, so `.cargo/audit.toml` ignores the advisory, as decided by the user.
