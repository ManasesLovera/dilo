# Dilo implementation plan

Status: waiting for approval. No application code has been written, nothing has been
installed and no OpenRouter credit has been spent.

**UNVERIFIED** marks anything not confirmed on this laptop or in a primary source.
Time budgets are design goals to measure, not results.

## 0. Findings that change the brief

Checked on 2026-12-25.

| Brief says | Reality | Effect on the plan |
| --- | --- | --- |
| Ubuntu 24.04 LTS | Ubuntu 26.04.1 LTS, kernel 7.0 | Package commands target 26.04 |
| "Ubuntu on Xorg" session | GNOME 50 on Wayland; Xorg is not installed and GNOME no longer has an X11 session | **Decided: Xfce on X11**, installed next to GNOME. Dilo will not work in the GNOME session |
| Backup: `fish-audio/transcribe-2-pro:free` | The transcription model lookup returns 404, with and without `:free`. `transcribe-1-pro` and `transcribe-1` are listed | Needs a new backup, see decision D3 |
| Prefer Groq through provider selection | OpenRouter's own pages disagree on whether this endpoint applies it | Test in M0 before relying on it |
| `escribe <texto>` as a local command | A restricted vocabulary cannot recognize free text | Second, unrestricted local pass, see decision D4 |

### Verify-first status

| # | Check | Status |
| --- | --- | --- |
| 1 | Session type | **Done.** Wayland today; Xfce on X11 from M0 |
| 2 | AT-SPI exposure | **Partial.** See the next table; must be repeated in Xfce |
| 3 | Provider selection | **Documentation conflicts.** The API reference and speech-to-text guide list `order`, `only` and `ignore`. The transcription tutorial, updated 2026-09-24, says they are not applied. UNVERIFIED until a live call |
| 4 | Vosk and Whisper latency, 20 commands | **Not run.** Needs libvosk, recordings and credit |
| 5 | Accuracy, 10 mixed phrases | **Not run.** Needs recordings and credit |
| 6 | Crate maintenance | **Done** for direct dependencies, section 4. Transitive dependencies are checked in M0 |

AT-SPI results in the current Wayland session, with `toolkit-accessibility` off:

| App | Result |
| --- | --- |
| Chrome 159, no flag | 3 nodes, frames only: nothing to label |
| Ptyxis (terminal) | 92 nodes in 148 ms, walking node by node |
| Firefox 161 (snap) | Not in the accessibility tree during the scan: UNVERIFIED |
| VS Code 1.147 | Not in the accessibility tree during the scan: UNVERIFIED |
| Chrome and VS Code with `--force-renderer-accessibility` | UNVERIFIED |

Three design consequences:

- Ptyxis reported a button at screen position (0, 0) but window position (1759, 0).
  Dilo will use window coordinates plus the X11 window origin, never raw screen
  coordinates. Client-side shadows (`_GTK_FRAME_EXTENTS`) need correcting too.
- One D-Bus round trip per node is too slow. Use bulk queries (AT-SPI Cache or
  Collection) and keep a warm cache.
- Web pages should rely on the browser extension, not on AT-SPI.

Network from this laptop to OpenRouter, public endpoint, one sample each: 191 ms to
first byte on a new connection and 62 ms on a reused one. No audio was involved.

The laptop also had 3.9 of 4.0 GiB swap in use, which can distort latency results.
M0 measurements must record memory pressure.

### Reference projects

| Project | License | What to learn | Code reuse |
| --- | --- | --- | --- |
| smllb/qhints-rs | GPL-3.0 | X11 window handling, role and state filters, 150 ms scan timeout with a 250 ms hard deadline | None, unless Dilo becomes GPL-3.0 |
| AlfredoSequeida/hints | GPL-3.0 | Per-app accessibility setup | None, same reason |
| david-tejada/rango | MIT | Finding clickable elements and placing hints | Allowed with its copyright notice |

qhints-rs uses GTK3 for its overlay and xdotool for clicks, so neither part fits here.

## 1. Architecture and command path

```mermaid
flowchart LR
    MIC[Microphone] --> CAP[Audio callback]
    CAP -->|20 ms frames, bounded| STT[STT thread: VAD + Vosk]
    HK[Hotkey and typed box] --> CORE
    STT -->|recognized phrase| CORE[Core: parser + state machine]
    CORE -->|draw, click, keys| X11[X11 thread: overlay + XTEST]
    CORE <-->|requests, results| IO[IO thread: tokio]
    IO <--> ATSPI[AT-SPI cache]
    IO <--> OR[OpenRouter]
    IO <--> TRAY[Status icon]
    IO <-->|Unix socket| RELAY[Native messaging relay]
    RELAY <--> EXT[Browser extension]
    STT -.->|para: cancel| CORE
```

### Path of "clic siete"

End of speech means the last voiced audio sample.

| Step | Where | Budget |
| --- | --- | --- |
| Confirm silence | STT | 160 ms |
| Finish decoding | STT | 40 ms |
| Parse and check that label 7 exists | Core | 2 ms |
| Hide labels, move pointer, click through XTEST | X11 | 10 ms |
| **Total** | | **212 ms, target under 300 ms** |

The silence wait dominates. Some phrases can continue: "clic treinta" may become
"clic treinta y dos". When a longer valid label exists, Dilo waits 300 ms, for a total
of about 352 ms. **That case misses the target by design**, because clicking the wrong
item is worse. The wait is skipped if no longer label is on screen.

### Path of "etiquetas" after recognition

| Step | Warm cache | Cold cache |
| --- | --- | --- |
| Get elements | 5 ms | 120 ms, hard timeout |
| Filter, number and lay out | 5 ms | 5 ms |
| Draw with Cairo and upload | 35 ms | 35 ms |
| Compositor shows the frame | 33 ms | 33 ms |
| **Total, target under 200 ms** | **78 ms** | **193 ms** |

On timeout, Dilo shows whatever was found, or the grid if nothing was.

### Path of a dictation

| Step | Budget |
| --- | --- |
| Confirm silence, longer than for commands | 500 ms |
| Encode and upload on a warm connection | 200 ms |
| Transcribe | 400 ms |
| Check the result and type it | 100 ms |
| **Total, target under 1.5 s** | **1.2 s** |

OpenRouter's model page showed latency of 0.35 s for Groq and 1.10 s for DeepInfra. If Groq
cannot be selected, some requests may miss the target.

### Browser link: native messaging or WebSocket

| | Native messaging | Localhost WebSocket |
| --- | --- | --- |
| Open port | None | Yes, reachable by any local process |
| Authentication | Browser checks the extension ID; socket is limited to your user | Token and Origin checks we must write and maintain |
| Extra process | Small relay started by the browser | None |
| Firefox snap | Goes through the WebExtensions portal, which is present here; behavior in Xfce UNVERIFIED | Works without the portal |

**Recommendation: native messaging.** It opens no port and needs no secret. The relay
is the same binary, `dilo native-host`, which forwards messages to a Unix socket in
`$XDG_RUNTIME_DIR` with mode 0600. If the Firefox snap blocks it in M0, use the
WebSocket for Firefox only, after your approval.

## 2. Threading model

| Thread | Runs | Why |
| --- | --- | --- |
| Audio callback (owned by cpal) | Copies fixed-size frames into a bounded queue | Must never wait, allocate or log |
| STT | Silence detection, wake word, Vosk | CPU work, isolated from the UI and network |
| Core (main) | Parser, state machine, safety rules | One owner of state, so no shared locks |
| X11 | Overlay, hotkey, XTEST | One connection and strict action order |
| IO | Single-threaded tokio: AT-SPI, HTTP, status icon, Unix socket | These are all waiting work, and atspi and ksni are async |

Rules:

- Threads communicate only through channels. Queues that carry audio are bounded; if
  one is full, the frame is dropped and counted, and capture continues.
- Each action carries a generation number. "para" increases a shared atomic counter,
  and older work is discarded before it can click or type.
- The X11 thread types in small batches and checks that counter between them.
- Network requests can be aborted. Audio already sent cannot be recalled.
- During dictation, STT keeps listening locally for "para" spoken alone. The word
  inside a sentence is text, not a cancellation. The hotkey also cancels.

### States

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Listening: wake word or hotkey
    Listening --> Listening: command
    Listening --> Dictating: dictado
    Listening --> Confirming: risky command
    Dictating --> Listening: text inserted
    Confirming --> Listening: sí or no
    Listening --> Idle: 10 s of silence
    Dictating --> Idle: para
    Confirming --> Idle: para
    Listening --> Idle: para
```

Staying in Listening between commands avoids repeating the wake word every time.

## 3. Folder structure

One crate and one binary. The extension is plain JavaScript with no build step.

```text
dilo/
├── Cargo.toml
├── build.rs              finds libvosk and sets the runtime library path
├── PLAN.md
├── src/
│   ├── main.rs           subcommands: run, cmd, native-host
│   ├── core.rs           event loop, states, confirmations, cancellation
│   ├── command.rs        fixed command list and parser, pure functions
│   ├── numbers.rs        Spanish numbers to integers
│   ├── config.rs         TOML settings and app aliases
│   ├── metrics.rs        per-step timing, no content
│   ├── audio.rs          capture and bounded queue
│   ├── vad.rs            silence detection
│   ├── stt/
│   │   ├── mod.rs        SpeechEngine trait
│   │   ├── vosk.rs       commands, wake word, local free text
│   │   └── openrouter.rs dictation, backup model, spend cap
│   ├── labels/
│   │   ├── mod.rs        Label type, numbering, filtering
│   │   ├── atspi.rs      scan, cache, events, timeout
│   │   └── grid.rs       numbered zoom grid
│   ├── x11/
│   │   ├── mod.rs        connection, active window, hotkey
│   │   ├── overlay.rs    transparent click-through window
│   │   └── input.rs      mouse, keys, Unicode typing
│   ├── browser.rs        socket protocol and native messaging relay
│   └── tray.rs           status icon
├── extension/            manifests, background and content scripts
└── tests/                parser tables, state tests, recorded-audio runner
```

`command.rs`, `numbers.rs` and `core.rs` do not depend on X11, audio or the network,
so they can be tested alone.

Dilo's own code starts with `#![forbid(unsafe_code)]`, since the FFI lives in the
`vosk` crate. If M0 shows we need a direct libvosk call, it goes in one documented
module and the rule becomes `deny` with a single exception.

### Key design choices

- **Speech engine trait:** takes 16 kHz mono audio and returns text, timing and engine
  name. Commands and dictation can therefore change engine separately.
- **Vocabulary:** command words, app aliases and the label numbers on screen. The
  `vosk` 0.3.1 crate can set a grammar only when creating a recognizer, so Dilo
  prepares a new recognizer when labels change. The cost is UNVERIFIED. If it is too
  high, use a fixed 1 to 99 grammar and reject numbers that are not shown.
- **Overlay:** an override-redirect ARGB window over the active window, with an empty
  input region so clicks pass through. Cairo draws to memory and x11rb uploads it.
- **Typing Spanish:** XTEST sends key codes, not characters. Characters missing from
  the layout are assigned to spare key codes once at startup, restored on exit and
  reassigned after a layout change. xdotool uses a similar method, so it may not solve
  every failure. Clipboard paste would be the next fallback, with your approval.
- **Terminals:** detected by window class. `etiquetas` shows a short notice there;
  only typing, keys and scrolling are active.
- **Browser pages:** the extension draws labels and activates elements itself. On
  pages where extensions cannot run, Dilo uses the grid.

## 4. Crates

Versions, dates and licenses come from crates.io on 2026-12-25. The OSV database
listed no advisory for any version below. Transitive dependencies are still
UNVERIFIED and will be checked with `cargo-audit` and `cargo-deny` in M0.

| Crate | Version | Purpose | License | Maintenance |
| --- | --- | --- | --- | --- |
| x11rb | 0.14.0 | Windows, XTEST, hotkey | MIT OR Apache-2.0 | Active, 2026-07-16 |
| cairo-rs | 0.22.11 | Draw labels | MIT | Active, 2026-11-14; part of gtk-rs-core, not gtk3-rs |
| xkeysym | 0.2.1 | Characters to key symbols | MIT OR Apache-2.0 OR Zlib | Slow, 2024-06-07; small and stable scope |
| atspi | 0.30.0 | Accessibility tree and events | Apache-2.0 OR MIT | Active, 2026-05-06 |
| ksni | 0.4.0 | Status icon without GTK | Unlicense | Active, but released 2026-12-24: check for regressions |
| cpal | 0.18.2 | Audio capture | Apache-2.0 | Active, 2026-08-16 |
| earshot | 2.0.0 | Voice activity detection | MIT OR Apache-2.0 | Active, 2026-11-28 |
| vosk | 0.3.1 | Bindings to libvosk | MIT | **Weak:** released 2024-10-27, last repository push 2025-07-28 |
| tokio | 1.55.0 | IO thread runtime | MIT | Active, 2026-12-20 |
| reqwest | 0.13.5 | HTTP with connection reuse | MIT OR Apache-2.0 | Active, 2026-09-08 |
| base64 | 0.23.1 | Audio inside the JSON request | MIT OR Apache-2.0 | Active, 2026-08-04 |
| serde | 1.0.230 | Data types | MIT OR Apache-2.0 | Active, 2026-12-08 |
| serde_json | 1.0.157 | API and extension messages | MIT OR Apache-2.0 | Active, 2026-12-07 |
| toml | 1.2.3 | Settings file | MIT OR Apache-2.0 | Active, 2026-11-25 |
| tracing | 0.1.45 | Structured logs | MIT | Active, 2026-12-14 |
| tracing-subscriber | 0.3.24 | Log output | MIT | Active, 2026-12-14 |

### Rejected crates

| Crate | Reason |
| --- | --- |
| webrtc-vad | Last release 2019 |
| rustpotter (wake word) | Last release 2023; Vosk can detect the wake word |
| global-hotkey | x11rb already covers one hotkey |
| rubato | Not needed if the audio system delivers 16 kHz; check in M0 |
| tokio-tungstenite | Only needed if the WebSocket fallback is approved |

### libvosk

- It is not in Ubuntu's repositories and must be downloaded.
- The newest release with a Linux x86_64 library zip among those checked is **0.3.45,
  from 2022-12-14**. Release 0.3.50 lists no Linux files. The upstream repository is
  still active (last push 2026-12-15) and uses Apache-2.0.
- Model: `vosk-model-small-es-0.42`, 38 MiB, the current small Spanish model. Its
  license is UNVERIFIED.
- Proposed location: `~/.local/share/dilo/`, with recorded SHA-256 checksums.
  `build.rs` reads `VOSK_LIB_DIR` and sets the runtime path, so no system-wide
  library is installed.

**If Vosk fails M0,** the alternative is `sherpa-onnx` 2.0.4: official Rust crate,
Apache-2.0, released 2026-12-09, no OSV advisory. A suitable streaming Spanish model
and its speed on this CPU are UNVERIFIED. Whisper through OpenRouter is not a
replacement for commands, because they must work offline.

## 5. Milestones

Each milestone ends with a demo and measurements, then waits for your approval.

### M0: throwaway checks

Code lives on a `spike/m0` branch and is never merged. The output is a results table
added to this plan.

Tasks:

1. With your approval, install Xfce and confirm login, both monitors, sound, the
   status icon area and that GNOME still works.
2. Repeat the AT-SPI scan for Firefox, Chrome, VS Code and Ptyxis: elements, time and
   coordinates. Test Chrome and VS Code with and without
   `--force-renderer-accessibility`.
3. Test an overlay that is transparent, on top and click-through on both monitors.
4. Type `ñ á é í ó ú ü ¿ ¡` through XTEST in each app, with the `us` and `latam` layouts.
5. Record 20 commands and 10 mixed Spanish and English phrases, with your consent.
   Delete them when M0 ends unless you choose to keep them for tests.
6. Compare Vosk and Whisper on the 20 commands: median, p95 and accuracy. Measure
   Vosk memory and the cost of creating a recognizer.
7. Send the 10 phrases to Whisper with language `es` and with automatic detection.
   Report word error rate and errors in English terms.
8. Test `provider.only: ["groq"]` and `provider.order`. Look for the serving provider
   in the response or the OpenRouter activity page.
9. Send one native message from the Firefox snap and from Chrome.
10. Run `cargo-audit` and `cargo-deny` on the proposed dependencies.

Acceptance:

- Every item under "Verify first" has a measured answer.
- At least 19 of 20 commands are recognized, with p95 under 300 ms from end of speech.
- The spend stays under $0.05.

Risks:

- GDM 50 had a bug that broke X11 sessions. Ubuntu's changelog lists the fix in 50.1
  and this laptop has 50.3. If login still fails, LightDM is the fallback, with your
  approval.
- Vosk may exceed the memory target or lack words such as "etiquetas".
- If neither Vosk nor sherpa-onnx passes, stop and review the targets with you.

### M1: desktop labels with typed commands

Usable result: press a hotkey, type `etiquetas`, then `clic 7`.

Tasks:

- Build the parser, numbers, state machine and timing logs.
- Add the hotkey and a small typed-command box that leaves the target window active.
- Add the AT-SPI scan, event-updated cache and hard timeout.
- Add the overlay, mouse click, status icon and `para`.
- Add `dilo cmd "..."` for scripted tests.

Acceptance:

- Labels appear in under 200 ms at p95 over 50 runs, in each app that exposes elements.
- 50 of 50 clicks land on the chosen element, across both monitors.
- A frozen app cannot delay the overlay beyond the scan timeout.
- `para` hides labels and cancels pending work.

Risks: missing or stale elements, wrong offsets from window shadows, and apps with
very large trees. Labels are cleared when the window moves, scrolls or loses focus.

### M2: local voice and wake word

Usable result: hands-free `etiquetas`, `clic <número>`, `sube`, `baja`,
`abre <app>` and `para`, with no network.

Tasks:

- Add capture, voice detection, Vosk and the vocabulary built from current labels.
- Add the wake word. Voice detection runs first, so Vosk sleeps during silence.
- Add scrolling and `abre <app>` using a configured list of Spanish aliases.
- Show Idle, Listening and Dictating states in the status icon.

Acceptance:

- At least 95% of 100 spoken commands are correct, and no wrong command runs.
- Unambiguous commands: p95 under 300 ms. Commands with a longer possible number are
  reported separately.
- At most one false activation in one hour of normal speech or video.
- Idle CPU is under 5% of one core and total memory is under 400 MB.
- Everything works with the network disconnected.

Risks: "dilo" is a short, common word and may activate by accident; room noise; the
internal microphone's quality; and unknown words, solved with aliases.

### M3: keys, typing and terminal

Usable result: work in a terminal by voice.

Tasks:

- Add `enter`, `tab`, `escape`, `flecha arriba`, `flecha abajo`, `control c` and
  `borra`.
- Add `escribe <texto>` with Unicode typing and a local free-text pass.
- Add tab commands, with key maps per app and the confirmation step.
- Add terminal detection.

Acceptance:

- A 200-character Spanish text is typed exactly in Firefox, Chrome, VS Code and Ptyxis,
  20 times each.
- Typing never sends Enter, even if the recognized text contains a line break.
- `cierra pestaña` does nothing until confirmed.
- `para` stops a long text within 100 ms after it is recognized.
- If focus changes while typing, typing stops.

Risks: some apps react late to keyboard map changes, and local free text may be
inaccurate.

### M4: browser extension

Usable result: numbered links, buttons and inputs in Chrome and Firefox.

Tasks:

- Build one extension with a manifest for each browser.
- Number only visible elements, including open shadow DOM and permitted iframes.
- Add the relay, its host manifests and a versioned message format.
- Ask for the minimum permissions and send no page text or URLs to Dilo.

Acceptance:

- Labels appear in under 200 ms at p95 on 10 everyday sites.
- At least 95% of visible links, buttons and inputs get a working label.
- An unknown extension ID cannot connect, and nothing listens on a network port.
- Closing the browser does not affect Dilo.

Risks: the Firefox snap, sites with unusual controls, and Firefox signing. Regular
Firefox needs a signed extension for permanent installation.

### M5: cloud dictation

Usable result: say `dictado`, speak, and see the text inserted.

Tasks:

- Add the OpenRouter client, connection reuse and a warm connection on activation.
- Add the Groq preference, if M0 proves that it works, and the approved backup model.
- Remove tags such as `<|speaker:0|>`, control characters and line breaks.
- Add the daily cap, a timeout and a local record of seconds and cost.

Acceptance:

- p95 is under 1.5 s from end of speech for 30 phrases of up to 10 seconds.
- A test server confirms that no audio is sent before activation.
- At the cap, dictation stops with a clear message and local commands still work.
- The API key never appears in logs, errors or debug output.
- Text is inserted only if the original window still has focus.

Risks: provider choice, network variation and invented text on near-silent audio.
Clips without detected speech are not sent.

### M6: grid, settings and autostart

Usable result: Dilo starts with Xfce and works in apps that expose nothing.

Tasks:

- Add the grid: 8 by 6 cells, then 4 by 3, then 3 by 3. `clic <número>` zooms in at the
  first two levels and clicks at the third.
- Document the settings file and report errors without crashing.
- Add an Xfce autostart entry, with a switch to disable it.

Acceptance:

- Any 20 by 20 pixel target on either monitor is reachable in three commands.
- `etiquetas` opens the grid when no elements are found.
- An invalid setting shows a clear message and uses its default.
- After login, Dilo starts only in Xfce. It stays stable for 8 hours without memory
  growth above 10%.

Risks: three commands per click is slow, so the grid remains a fallback.

## 6. Test plan

| Level | What | How |
| --- | --- | --- |
| Unit | Parser, numbers, text cleanup, spend cap | Tables of valid, invalid and ambiguous phrases |
| State | Cancellation, confirmations, focus changes | Simulated events and a fake clock |
| Speech | Accuracy and speed | Recorded files replayed at real speed |
| Desktop | Labels, clicks, typing | Test window with known targets in the Xfce session |
| Network | Timeout, 429, 5xx, provider failure | Local fake server, no credit used |
| Privacy | No early audio, no secrets in logs | Fake server plus a search for a dummy key |
| Endurance | CPU, memory, dropped frames | 8-hour run |

Tests that spend credit are run by hand and never by default.

### Latency logging

Every command gets an ID and monotonic timestamps:

```text
speech_end -> silence_confirmed -> stt_done -> parsed -> action_sent -> visible
```

Dictation adds `upload_start`, `first_byte` and `response_done`. For labels, `visible`
is the time the X server confirms the drawing; real screen delay is checked with a
screen recording.

Logs contain the command type, times, engine and result. They exclude spoken text,
audio, page content and the API key. Reports show median, p95 and maximum per step.

Idle CPU is reported as a percentage of one core. Total memory includes the browser
relay but not the browser.

## 7. System packages

Nothing here will run without your approval.

### Needed for M0

A simulation showed 36 new packages, no upgrades and no removals:

```bash
sudo apt install --no-install-recommends xserver-xorg xfce4
```

Then log out and choose the Xfce session on the login screen. GNOME stays installed.

### Already installed

`build-essential`, `pkg-config`, `clang`, `libasound2-dev`, `libcairo2-dev`,
`at-spi2-core`, `gir1.2-atspi-2.0`, `pipewire-alsa`, Rust 1.97.1 and Cargo 1.97.1.

### Only if a check fails

```bash
sudo apt install xdotool   # XTEST typing is unreliable
sudo apt install lightdm   # GDM cannot start Xfce; changes the login screen
```

### Downloads outside apt

- `vosk-linux-x86_64-0.3.45.zip` from the vosk-api GitHub releases, about 7 MB.
- `vosk-model-small-es-0.42` from alphacephei.com, 38 MiB.
- Development tools for M0:

```bash
cargo install --locked cargo-audit@0.23.0 cargo-deny@0.22.3
```

Dilo also needs desktop accessibility turned on. This is a user setting, currently
`false`, and it may slightly slow some apps:

```bash
gsettings set org.gnome.desktop.interface toolkit-accessibility true
```

## 8. Decisions and open questions

### Already decided

- **Session:** Xfce on X11. Confirmed by you on 2026-12-25.

### Needs your approval

| # | Decision | Recommendation |
| --- | --- | --- |
| D1 | Install `xserver-xorg` and `xfce4` | Yes; M0 cannot continue without them |
| D2 | Download libvosk and the model, and turn on accessibility | Yes |
| D3 | Backup dictation model | `openai/whisper-large-v3` through the same endpoint. It costs more than Turbo. The Fish Audio 1 models are listed, but their price and quality are UNVERIFIED |
| D4 | Engine for `escribe <texto>` | Local Vosk without a restricted vocabulary: works offline, less accurate. Use `dictado` for quality |
| D5 | Wake word | Start with "oye dilo". It should trigger by accident less often than "dilo" |
| D6 | Add "sí" and "no", valid only while confirming | Yes; hands-free confirmation needs them |
| D7 | Ask before `cierra pestaña` | Yes, since a tab may hold unsaved text |
| D8 | Meaning of `borra` | One Backspace. Deleting a word or the last dictation would be a different command |
| D9 | M0 credit limit | $0.05 |
| D10 | Daily cloud limit | $0.05 |
| D11 | Browser link | Native messaging |
| D12 | Firefox signing in M4 | Unlisted signing with a Mozilla account; the alternative is reloading the extension after each restart |
| D13 | License for Dilo | MIT, which means no code from the two GPL projects |

Cost basis: Groq's listed price of $0.000011 per second is about $0.04 per hour of
audio. The daily limit equals about 75 minutes, and $3.90 equals about 98 hours. A
minimum charge per request would reduce this and is UNVERIFIED through OpenRouter.

### Open questions

1. Which apps do you use every day besides Firefox, Chrome, VS Code and Ptyxis?
2. Which hotkey do you prefer? Proposed: `Super+Space`, if Xfce leaves it free.
3. Will you use the internal microphone or a headset?

### Next step

Reply with approval or changes for D1 to D13. M0 starts only after that.
