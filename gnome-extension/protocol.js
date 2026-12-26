// Names, limits and errors of the D-Bus contract in docs/gnome-dbus.md, version 1.

export const VERSION = 1;
export const SHELL_NAME = 'com.manaseslovera.Dilo.Shell';
export const DILO_NAME = 'com.manaseslovera.Dilo';
export const OBJECT_PATH = '/com/manaseslovera/Dilo/Shell';
export const INTERFACE = 'com.manaseslovera.Dilo.Shell1';
export const WINDOW_TYPE = '(tusu(iiii)(iiii)ddi)';

const ERROR_PREFIX = 'com.manaseslovera.Dilo.Error.';

/** An error of the contract. `code` is its name without the prefix. */
export class DiloError extends Error {
    constructor(code, message) {
        super(message);
        this.name = 'DiloError';
        this.code = code;
    }

    get dbusName() {
        return `${ERROR_PREFIX}${this.code}`;
    }
}

/** Fails with `InvalidArguments` unless `condition` holds. */
export function requireArgument(condition, message) {
    if (!condition)
        throw new DiloError('InvalidArguments', message);
}

/** Checks a `t` value, which GJS has already converted to a number. */
export function requireInteger(value, name) {
    requireArgument(Number.isSafeInteger(value) && value >= 0,
        `${name} must be at most 2^53 - 1`);
}

export const INTERFACE_XML = `
<node>
  <interface name="${INTERFACE}">
    <method name="Hello">
      <arg name="min_version" type="u" direction="in"/>
      <arg name="max_version" type="u" direction="in"/>
      <arg name="options" type="a{sv}" direction="in"/>
      <arg name="version" type="u" direction="out"/>
      <arg name="info" type="a{sv}" direction="out"/>
      <arg name="active" type="${WINDOW_TYPE}" direction="out"/>
    </method>
    <method name="GetActiveWindow">
      <arg name="active" type="${WINDOW_TYPE}" direction="out"/>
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
      <arg name="active" type="${WINDOW_TYPE}"/>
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
</node>`;
