# Dilo GNOME Shell extension

Lets Dilo work on GNOME 50 with Wayland. It reports the active window, draws the labels,
notices, logo and typed-command box, owns the hotkey, and clicks, scrolls and types. Dilo
talks to it over D-Bus; the protocol is in [docs/gnome-dbus.md](../docs/gnome-dbus.md).

The extension does nothing until the installed Dilo connects. The Chrome extension in
[extension/](../extension) is a separate thing.

## Security note

While connected, this extension can type and click anywhere in your session. It accepts
only the `dilo` binary installed in `~/.local/bin`, and nothing while the screen is
locked. That check does not stop malicious software that already runs as your user; see
Remaining risks in the protocol document. It never logs typed text or window data.

## Install

You need GNOME Shell 50 (`gnome-shell --version`) and `glib-compile-schemas`, which is in
`libglib2.0-bin` on Ubuntu. From the root of the repository:

```bash
DEST=~/.local/share/gnome-shell/extensions/dilo@manaseslovera.com
mkdir -p "$DEST"
cp -r gnome-extension/. "$DEST"
glib-compile-schemas "$DEST/schemas"
```

Then log out and log back in. On Wayland, GNOME Shell finds new or changed extension
files only when it starts. Save your work first, because logging out closes everything.

## Enable

After logging back in:

```bash
gnome-extensions enable dilo@manaseslovera.com
gnome-extensions info dilo@manaseslovera.com
```

The state should be `ACTIVE`. The Extensions app can do the same. Then start Dilo, which
must be installed with `dilo install`.

To update, repeat the installation and log out and back in.

## Hotkey

The default is Super+Alt+Space. If you set Super+Space, which GNOME already uses to
switch the input source, the extension takes that shortcut over while Dilo is connected,
without changing your settings, and gives it back when Dilo stops or the extension is
disabled.

To choose another hotkey:

```bash
SCHEMAS=~/.local/share/gnome-shell/extensions/dilo@manaseslovera.com/schemas
gsettings --schemadir "$SCHEMAS" set org.gnome.shell.extensions.dilo hotkey '<Control><Alt>space'
```

| Value | Meaning |
| --- | --- |
| `''` | The one Dilo asks for, Super+Alt+Space (default) |
| `'disabled'` | No hotkey; use the wake word, the logo or `dilo box` |
| An accelerator, such as `'<Control><Alt>space'` | That hotkey |

The change applies at once. A shortcut that GNOME uses for anything other than switching
the input source is not taken over, so the hotkey then does not work. For example,
`<Super>l` locks the screen by default. To see whether one is in use:

```bash
gsettings list-recursively | grep -i '<Super>l'
```

## Limits of typing

Text goes to applications in one of two ways:

- Applications with Wayland text input, such as GTK and most current toolkits, accept any
  text.
- In others, including X11 applications, Dilo presses keys. Only characters on the
  current keyboard layout work there; letters behind a dead key, such as `á` on the
  Spanish layout, do not. If one character is missing in an X11 application, the whole
  text is pasted with Ctrl+V through the clipboard, which is then restored. Terminals and
  other Wayland applications without text input get nothing.

## Logs

```bash
journalctl --user -b -f -o cat /usr/bin/gnome-shell | grep -i dilo
```

The log has only method names, error names and code locations. If the state is `ERROR`,
this shows the reason:

```bash
gnome-extensions info dilo@manaseslovera.com
journalctl --user -b /usr/bin/gnome-shell | grep -i -A 10 dilo
```

## Disable and uninstall

```bash
gnome-extensions disable dilo@manaseslovera.com
gnome-extensions uninstall dilo@manaseslovera.com
```

Disabling removes everything it draws and gives back any shortcut it took over at once.

## Recovery

If the desktop misbehaves, try these in order:

1. Stop Dilo. The extension then releases its input and removes what it draws.
2. Lock the screen with Super+L and unlock it. This restarts the extension.
3. Disable the extension with the command above.
4. If the desktop does not respond, press Ctrl+Alt+F3, log in on the text console and
   turn it off from there. Then return with Ctrl+Alt+F2, or F1 on some systems:

   ```bash
   export DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$(id -u)/bus"
   gnome-extensions disable dilo@manaseslovera.com
   ```

5. If GNOME does not start, move the extension away from the text console and log in
   again:

   ```bash
   mv ~/.local/share/gnome-shell/extensions/dilo@manaseslovera.com ~/dilo-extension-off
   ```
