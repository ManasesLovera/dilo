# Dilo implementation plan

Status: approved on 2026-12-25. The system packages are installed. Implementation runs
as one pull request per task, and no OpenRouter credit has been spent. The M0 checks
that need no logout are done, see section 9; the Xfce session is still untested.

**UNVERIFIED** marks anything not confirmed on this laptop or in a primary source.
Time budgets are design goals to measure, not results.

## 0. Findings that change the brief

Checked on 2026-12-25.

| Brief says | Reality | Effect on the plan |
| --- | --- | --- |
| Ubuntu 24.04 LTS | Ubuntu 26.04.1 LTS, kernel 7.0 | Package commands target 26.04 |
| "Ubuntu on Xorg" session | GNOME 50 on Wayland; Xorg is not installed and GNOME no longer has an X11 session | **Decided: Xfce on X11**, installed next to GNOME. Dilo will not work in the GNOME session. Replaced on 2026-12-27: GNOME support was added, see docs/gnome-wayland-plan.md |
| Backup: `fish-audio/transcribe-2-pro:free` | The transcription model lookup returns 404, with and without `:free`. `transcribe-1-pro` and `transcribe-1` are listed | Needs a new backup, see decision D3 |
| Prefer Groq through provider selection | OpenRouter's own pages disagree on whether this endpoint applies it | Test in M0 before relying on it |
| `escribe <texto>` as a local command | A restricted vocabulary cannot recognize free text | Second, unrestricted local pass, see decision D4 |

### Your answers and what they change

| Answer | Effect on the plan |
| --- | --- |
| Install what is needed | Packages and downloads in section 7 are approved |
| No recordings for now | M0 checks speed with synthetic speech. Real accuracy is judged in your first live test |
| Internal microphone and headset | Both are supported, with switching while Dilo runs |
| Spanish, English and mixed speech | Every command gets an English form, and two local models run side by side |
| Wake word "dilo" | Accepted only as the first word after a silence, to limit accidents |
| `borra` or `delete` | Deletes one word |
| `cierra pestaña` or `close tab` | Runs at once, without confirmation |
| Hotkey `Super+Space` | Starts listening without the wake word; pressed again, it cancels |
| MIT license | No code is reused from the two GPL projects |

### Your everyday apps

| App | Interface | Expected way to click |
| --- | --- | --- |
| Google Chrome | Browser | Extension for pages in M4; grid until then |
| Terminal (Ptyxis) | GTK 4 | No labels: typing, keys and scrolling |
| herdr | Runs in the terminal | Same as the terminal |
| Claude Code | Runs in the terminal | Same as the terminal |
| dani | Runs in the terminal | Same as the terminal |
| Claude Desktop | Desktop app | AT-SPI, possibly only with an accessibility flag: UNVERIFIED |
| Spotify (snap) | Desktop app | AT-SPI, possibly only with an accessibility flag: UNVERIFIED |
| Zed | Custom-drawn | AT-SPI support UNVERIFIED; grid if it exposes nothing |
| Sideboard | egui | AT-SPI support UNVERIFIED; the canvas will need the grid |

Several of these may expose nothing, so the **grid moves from M6 to M1**. Firefox and
VS Code are no longer test targets, because they are not on your list.

The laptop's internal microphone is the only capture device connected now. A C-Media
USB headset is saved as the default input but is unplugged.

### Verify-first status

| # | Check | Status |
| --- | --- | --- |
| 1 | Session type | **Done.** Wayland today; Xfce on X11 from M0 |
| 2 | AT-SPI exposure | **Partial.** Chrome, Sideboard, Claude Desktop (login screen) and Zed checked on a private X server, section 9. Your everyday apps in Xfce, Ptyxis on X11 and Spotify remain |
| 3 | Provider selection | **Documentation conflicts.** The API reference and speech-to-text guide list `order`, `only` and `ignore`. The transcription tutorial, updated 2026-09-24, says they are not applied. UNVERIFIED until a live call |
| 4 | Vosk and Whisper latency, 20 commands | **Vosk done** with synthetic speech, section 9: speed passes; the wake word and the choice between languages do not. Whisper waits for M5 |
| 5 | Accuracy, 10 mixed phrases | **Postponed** until you want to record |
| 6 | Crate maintenance | **Done.** Direct dependencies in section 4; audit of all of them in section 9 |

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
    CAP -->|20 ms frames, bounded| STT[STT thread: VAD + Vosk es and en]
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
| Firefox snap, if added later | Goes through the WebExtensions portal, which is present here; behavior in Xfce UNVERIFIED | Works without the portal |

**Recommendation: native messaging.** It opens no port and needs no secret. The relay
is the same binary, `dilo native-host`, which forwards messages to a Unix socket in
`$XDG_RUNTIME_DIR` with mode 0600.

## 2. Threading model

| Thread | Runs | Why |
| --- | --- | --- |
| Audio callback (owned by cpal) | Copies fixed-size frames into a bounded queue | Must never wait, allocate or log |
| STT | Silence detection, wake word, both Vosk models | CPU work, isolated from the UI and network |
| Core (main) | Parser, state machine, cancellation | One owner of state, so no shared locks |
| X11 | Overlay, hotkey, XTEST | One connection and strict action order |
| IO | Single-threaded tokio: AT-SPI, HTTP, status icon, Unix socket | These are all waiting work, and atspi and ksni are async |

Rules:

- Threads communicate only through channels. Queues that carry audio are bounded; if
  one is full, the frame is dropped and counted, and capture continues.
- Each action carries a generation number. "para" increases a shared atomic counter,
  and older work is discarded before it can click or type.
- The X11 thread types in small batches and checks that counter between them.
- Network requests can be aborted. Audio already sent cannot be recalled.
- During dictation, STT keeps listening locally for "para" or "stop" spoken alone. The word
  inside a sentence is text, not a cancellation. The hotkey also cancels.

### States

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Listening: wake word or hotkey
    Listening --> Listening: command
    Listening --> Dictating: dictado
    Dictating --> Listening: text inserted
    Listening --> Idle: 10 s of silence
    Dictating --> Idle: para
    Listening --> Idle: para
```

Staying in Listening between commands avoids repeating the wake word every time.

There is no confirmation state. The only closing command in v1 is `cierra pestaña`,
which you want to run at once. Closing the last tab may also close its window. A
command that closes windows directly would need confirmation, but v1 has none.

### Commands in both languages

| Spanish | English | Action |
| --- | --- | --- |
| `etiquetas` | `labels` | Show numbered labels |
| `clic <número>` | `click <number>` | Click a label or zoom into a grid cell |
| `escribe <texto>` | `type <text>` | Type text |
| `dictado` | `dictation` | Start cloud dictation |
| `borra` | `delete` | Delete one word |
| `enter`, `tab`, `escape` | same | Press that key |
| `flecha arriba`, `flecha abajo` | `arrow up`, `arrow down` | Press an arrow key |
| `control c` | same | Press Ctrl+C |
| `sube`, `baja` | `scroll up`, `scroll down` | Scroll |
| `abre <app>` | `open <app>` | Open an app |
| `siguiente pestaña`, `pestaña anterior` | `next tab`, `previous tab` | Switch tabs |
| `cierra pestaña` | `close tab` | Close the tab at once |
| `para` | `stop` | Cancel everything |

## 3. Folder structure

One crate and one binary. The extension is plain JavaScript with no build step.

```text
dilo/
├── Cargo.toml
├── build.rs              finds libvosk and sets the runtime library path
├── PLAN.md
├── src/
│   ├── main.rs           subcommands: run, cmd, native-host
│   ├── core.rs           event loop, states, cancellation
│   ├── command.rs        fixed command list and parser, pure functions
│   ├── numbers.rs        Spanish and English numbers to integers
│   ├── backend.rs        desktop interface, session detection
│   ├── config.rs         TOML settings and app aliases
│   ├── metrics.rs        per-step timing, no content
│   ├── audio.rs          capture, device switching, bounded queue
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
│   │   ├── backend.rs    desktop interface on X11: event loop, typed box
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
- **Two languages:** the Spanish and English small models hear the same audio, each
  with its own restricted vocabulary. `para` and `stop` from either model always win,
  so a cancel is never swallowed. If only one model matches a whole command, or both
  match the same action, it runs. For different numbers, the language of the command
  that showed the current labels or grid wins (`etiquetas` means Spanish, `labels`
  means English). For other conflicts, a fixed command beats free text, then the
  language of the last unambiguous command wins, then the primary language (Spanish by
  default). The check that a number is on screen runs after this choice, never to
  switch to the other model's number. Measured with the M0 method (`clic`/`click` 1 to
  99 with matching label language, synthetic speech): Spanish 91 of 99 right for its
  own model, 91 correct, 0 blocked, 8 wrong; English 93 of 99 right for its own model,
  93 correct, 0 blocked, 6 wrong; peak RSS 239 MB (244764 kB). Synthetic accuracy is
  not real accuracy. The 160 ms of silence is fed to both models before asking for the
  result. App names work in both languages through aliases. Mixing inside one command,
  such as "clic seven", is not covered in the first iteration.
- **Microphones:** Dilo follows the system default input and reconnects when a headset
  is plugged in or removed. A setting can pin one device. The silence threshold adapts
  to each microphone.
- **Deleting a word:** Ctrl+Backspace in desktop apps and Ctrl+W in terminals, set per
  app. Behavior in herdr, Claude Code and dani is UNVERIFIED.
- **Tabs:** keys are set per app. When herdr is in use in the active terminal,
  they act on herdr's tabs through `herdr tab`; otherwise they act on Ptyxis tabs.
- **Vocabulary:** command words, app aliases and the label numbers on screen. The
  `vosk` 0.3.1 crate can set a grammar only when creating a recognizer, so Dilo
  prepares a new recognizer when labels change. M0 measured about 1.5 ms, so this is
  cheap enough.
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
listed no advisory for any version below. Transitive dependencies were checked with
`cargo-audit` and `cargo-deny`, section 9.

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
| rubato | Not needed if the audio system delivers 16 kHz; still UNVERIFIED |
| tokio-tungstenite | Only needed if the WebSocket fallback is approved |

### libvosk

- It is not in Ubuntu's repositories and must be downloaded.
- The newest release with a Linux x86_64 library zip among those checked is **0.3.45,
  from 2022-12-14**. Release 0.3.50 lists no Linux files. The upstream repository is
  still active (last push 2026-12-15) and uses Apache-2.0.
- Models: `vosk-model-small-es-0.42` (39 MB) and `vosk-model-small-en-us-0.15`
  (40 MB). Vosk's model page lists both as Apache 2.0.
- **Memory:** both models fit; M0 measured a 233 MB peak against the 400 MB target.
- Proposed location: `~/.local/share/dilo/`, with recorded SHA-256 checksums.
  `build.rs` reads `VOSK_LIB_DIR` and sets the runtime path, so no system-wide
  library is installed.

**If Vosk fails M0,** the alternative is `sherpa-onnx` 2.0.4: official Rust crate,
Apache-2.0, released 2026-12-09, no OSV advisory. A suitable streaming Spanish model
and its speed on this CPU are UNVERIFIED. Whisper through OpenRouter is not a
replacement for commands, because they must work offline.

## 5. Milestones

**First iteration: M0 to M3.** I report results after each one and stop only if a check
fails or a decision is yours. After M3 you test by voice in your everyday apps, and we
decide what to improve before starting M4.

| Milestone | Result | Iteration |
| --- | --- | --- |
| M0 | Installation and throwaway checks | First |
| M1 | Labels, grid and clicks with typed commands | First |
| M2 | Voice in Spanish and English, wake word | First |
| M3 | Keys, typing, tabs and terminal | First |
| M4 | Chrome extension | Later |
| M5 | Cloud dictation | Later |
| M6 | Settings and autostart | Later |

### M0: throwaway checks

Code is throwaway, kept outside the repository and never committed. The output is a
results table added to this plan.

Tasks:

1. Install Xfce, libvosk and both models. Confirm login, both monitors, sound, the
   status icon area and that GNOME still works.
2. Scan the everyday apps through AT-SPI: elements, time and coordinates. Test Chrome,
   Claude Desktop and Spotify with and without `--force-renderer-accessibility`.
3. Test an overlay that is transparent, on top and click-through on both monitors.
4. Type `ñ á é í ó ú ü ¿ ¡` through XTEST in each app, with the `us` and `latam`
   layouts.
5. Generate 20 commands in each language with `espeak-ng` and time both Vosk models
   together: median, p95, memory and the cost of creating a recognizer. Synthetic
   speech measures speed, not accuracy with your voice.
6. Check capture from the internal microphone and the headset, and switching between
   them. The headset must be plugged in for this.
7. Test the delete-word and tab keys in each app.
8. Run `cargo-audit` and `cargo-deny` on the proposed dependencies.

Acceptance:

- Each everyday app has a known way to click: AT-SPI, extension, grid or keys only.
- Both models together decode with p95 under 300 ms from end of speech.
- Memory for both models is measured against the 400 MB target.
- No OpenRouter credit is spent.

Risks:

- GDM 50 had a bug that broke X11 sessions. Ubuntu's changelog lists the fix in 50.1
  and this laptop has 50.3. If login still fails, LightDM is the fallback, with your
  approval.
- Vosk may exceed the memory target or lack words such as "etiquetas" or "dilo".
- If neither Vosk nor sherpa-onnx passes, stop and review the targets with you.

### M1: desktop labels and grid with typed commands

Usable result: press `Super+Space`, type `etiquetas`, then `clic 7`, in any app.

Tasks:

- Build the parser, numbers, state machine and timing logs.
- Add the hotkey and a small typed-command box that leaves the target window active.
- Add the AT-SPI scan, event-updated cache and hard timeout.
- Add the overlay, mouse click, status icon and `para`.
- Add the grid: 8 by 6 cells, then 4 by 3, then 3 by 3. `clic <número>` zooms in at the
  first two levels and clicks at the third.
- Add `dilo cmd "..."` for scripted tests.

Acceptance:

- Labels appear in under 200 ms at p95 over 50 runs, in each app that exposes elements.
- 50 of 50 clicks land on the chosen element, across both monitors.
- `etiquetas` opens the grid when no elements are found, except in terminals.
- Any 20 by 20 pixel target on either monitor is reachable in three grid commands.
- A frozen app cannot delay the overlay beyond the scan timeout.
- `para` hides labels and cancels pending work.

Risks: missing or stale elements, wrong offsets from window shadows, and apps with
very large trees. Labels are cleared when the window moves, scrolls or loses focus.

### M2: local voice and wake word

Usable result: hands-free `etiquetas`, `clic <número>`, `sube`, `baja`,
`abre <app>` and `para`, plus their English forms, with no network.

Tasks:

- Add capture, voice detection, both Vosk models and the vocabulary built from current
  labels.
- Add microphone selection and reconnection.
- Add the wake word. Voice detection runs first, so Vosk sleeps during silence.
- Add scrolling and `abre <app>` using a configured list of aliases for your apps.
- Show Idle, Listening and Dictating states in the status icon.

Acceptance:

- In your live test, at least 95% of 100 spoken commands are correct and no wrong
  command runs. Results are counted separately by language and microphone.
- Plugging in or removing the headset does not require a restart.
- Unambiguous commands: p95 under 300 ms. Commands with a longer possible number are
  reported separately.
- At most one false activation in one hour of normal speech or video.
- Idle CPU is under 5% of one core and total memory is under 400 MB.
- Everything works with the network disconnected.

Risks: "dilo" is a short, common word and may activate by accident; room noise; the
internal microphone's quality; and unknown words, solved with aliases.

### M3: keys, typing and terminal

Usable result: work by voice in the terminal, herdr, Claude Code and dani.

Tasks:

- Add `enter`, `tab`, `escape`, `flecha arriba`, `flecha abajo`, `control c` and
  `borra`.
- Add `escribe <texto>` with Unicode typing and a local free-text pass.
- Add tab commands and delete-word, with key maps per app.
- Add terminal detection.

Acceptance:

- A 200-character Spanish text is typed exactly in Chrome, Ptyxis, Claude Code, dani,
  Claude Desktop and Zed, 20 times each.
- Typing never sends Enter, even if the recognized text contains a line break.
- `borra` and `delete` remove exactly one word in each of those apps.
- `cierra pestaña` and `close tab` close only the active tab, without asking.
- `para` stops a long text within 100 ms after it is recognized.
- If focus changes while typing, typing stops.

Risks: some apps react late to keyboard map changes, and local free text may be
inaccurate.

### M4: Chrome extension

Usable result: numbered links, buttons and inputs in Chrome.

Tasks:

- Build one extension for Chrome.
- Number only visible elements, including open shadow DOM and permitted iframes.
- Add the relay, its host manifest and a versioned message format.
- Ask for the minimum permissions and send no page text or URLs to Dilo.

Acceptance:

- Labels appear in under 200 ms at p95 on 10 everyday sites.
- At least 95% of visible links, buttons and inputs get a working label.
- An unknown extension ID cannot connect, and nothing listens on a network port.
- Closing the browser does not affect Dilo.

Risks: sites with unusual controls. Firefox is postponed; adding it would need Mozilla
signing and a test of native messaging from the snap.

### M5: cloud dictation

Usable result: say `dictado`, speak, and see the text inserted.

Tasks:

- Add the OpenRouter client, connection reuse and a warm connection on activation.
- With your approval to spend, test the Groq preference through `provider.only` and
  `provider.order`, then compare Whisper with Vosk.
- Let Whisper detect the language, since you mix Spanish and English.
- Add the backup model.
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

### M6: settings and autostart

Usable result: Dilo starts with Xfce and is configured from one file.

Tasks:

- Document the settings file and report errors without crashing.
- Add an Xfce autostart entry, with a switch to disable it.

Acceptance:

- An invalid setting shows a clear message and uses its default.
- After login, Dilo starts only in Xfce. It stays stable for 8 hours without memory
  growth above 10%.

Risks: Xfce may start Dilo before audio or the status icon area is ready.

## 6. Test plan

| Level | What | How |
| --- | --- | --- |
| Unit | Parser, numbers, text cleanup, spend cap | Tables of valid, invalid and ambiguous phrases |
| State | Cancellation, focus changes | Simulated events and a fake clock |
| Speech | Speed, and regressions in both languages | Synthetic speech now; your recordings later, if you agree |
| Live | Accuracy with your voice | Your test after M3, with both microphones |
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

You approved these on 2026-12-25. `sudo` will ask for your password.

### Needed for M0

A simulation of the first command showed 36 new packages, no upgrades and no removals.
The second adds the synthetic voice for tests and was not simulated:

```bash
sudo apt install --no-install-recommends xserver-xorg xfce4
sudo apt install --no-install-recommends espeak-ng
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
- `vosk-model-small-es-0.42` and `vosk-model-small-en-us-0.15` from alphacephei.com,
  about 79 MB together.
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

### Decided by you on 2026-12-25

| # | Decision | Result |
| --- | --- | --- |
| - | Session | Xfce on X11 |
| D1 | Install `xserver-xorg` and `xfce4` | Approved |
| D2 | Download libvosk and the models, turn on accessibility | Approved |
| D5 | Wake word | "dilo" |
| D7 | `cierra pestaña` | No confirmation |
| D8 | `borra` and `delete` | Delete one word |
| D13 | License | MIT |
| - | Hotkey | `Super+Space` |
| - | Microphones | Internal and headset |
| - | Recordings | Not now |
| - | Tab commands inside herdr | Control herdr's tabs |

D6, adding "sí" and "no", is dropped because nothing in v1 needs confirmation.

### Defaults I will use unless you object

| # | Decision | Default |
| --- | --- | --- |
| D3 | Backup dictation model | `openai/whisper-large-v3` through the same endpoint; it costs more than Turbo |
| D4 | Engine for `escribe <texto>` | Local Vosk without a restricted vocabulary: works offline, less accurate, and weak on mixed sentences |
| D10 | Daily cloud limit | $0.05 |
| D11 | Browser link | Native messaging |
| D12 | Browsers in M4 | Chrome only; Firefox postponed |

### Still needs your approval, before M5

- **D9:** a $0.05 limit for the live Whisper tests. The first iteration spends nothing.

Cost basis: Groq's listed price of $0.000011 per second is about $0.04 per hour of
audio. The daily limit equals about 75 minutes, and $3.90 equals about 98 hours. A
minimum charge per request would reduce this and is UNVERIFIED through OpenRouter.

### Next step

Start M1. Before M2, decide how to handle the wake word and how to choose between the
two languages (section 9). The checks that need you to log in to the Xfce session are
listed at the end of section 9.

## 9. M0 results

Measured on 2026-12-25 on this laptop (i7-4712MQ) while GNOME and other programs were
running. Swap was full (4.0 of 4.0 GiB) throughout. All X11 tests used a private Xvfb
display at 1920x1080 with xfwm4, its own D-Bus and accessibility bus, and a temporary
`HOME`. These are not results from the real Xfce session.

### Targets missed or at risk

| Finding | Effect on the design |
| --- | --- |
| **The wake word fails in continuous speech.** Said at normal speed as `dilo <command>`, "dilo" was lost | M2 cannot assume it works. See the wake word table below |
| **The wake word also triggers on other words.** 3 of 10 unrelated phrases at speed 130 | The M2 limit of one false activation per hour is at risk |
| **Choosing between the languages is open.** Confidence cannot be compared, and running nothing on disagreement blocked 32 of 85 correct Spanish numbers and 26 of 93 English ones | M2's targets (95% correct, no wrong command) are at serious risk. Decide before M2, see below |
| Spanish heard "clic treinta y dos" as "clic treinta y ocho", one of 14 wrong Spanish numbers in 99 | Wrong clicks are possible. Test numbers first in the live test |
| Chrome exposes 2 nodes and nothing to label without `--force-renderer-accessibility` | Start Chrome with the flag, or use the grid until the M4 extension |
| Reading Chrome node by node took 168 ms and Sideboard 158 ms (Python), over the 120 ms cold budget | Use AT-SPI Collection where it exists (Chrome: 6 ms with positions). Sideboard has no Collection, so it needs a warm cache; a cold `etiquetas` there would miss the 200 ms total |
| Overlay draw and upload p95 was 37 ms against a 35 ms budget, drawing only two rectangles | Real labels will cost more. Measure again in M1 |
| Decode p95 was 47 ms against a 40 ms step budget | No change: end of speech to result is about 210 ms, under the 300 ms target |

### Speech: Vosk with synthetic speech

Method: 20 commands per language from section 2, made with `espeak-ng` (`es-419` and
`en-us`) as 16 kHz mono WAV. Both small models ran in two threads with restricted
grammars (1 to 99 labels), fed 20 ms chunks in real time. Each of the 40 clips ran 5
times without and 5 times with 160 ms of trailing silence, using `vosk` 0.3.1 and
libvosk 0.3.45. The time is from the last chunk until both results were ready.

| Measure | Median | p95 | Max |
| --- | --- | --- | --- |
| Decode after the last audio, load average 2 to 4 | 23 ms | 47 ms | 65 ms |
| Decode after 160 ms of silence, load average 2 to 4 | 23 ms | 48 ms | 63 ms |
| Decode after the last audio, load average 8 to 11 | 27 ms | 52 ms | 886 ms |
| Create a recognizer, 30 or 99 labels | 0.5 to 1.1 ms | 1.4 ms | 1.4 ms |

The first recognizer under load once took 73 ms. Loading a model took 0.7 to 1.3 s.
Peak RSS of the test process with both models was **233 to 238 MB** (target 400 MB),
with nothing swapped out.

Recognition is not an accuracy result for your voice. With 160 ms of silence, English
matched 20 of 20 and Spanish 17 of 20. The Spanish misses were "clic treinta y dos",
"tab" (English caught it) and "abre chrome". Without the silence Spanish also lost
"borra" and the "c" of "control c".

### Choosing between the languages

Method: `clic 1` to `clic 99` and `click 1` to `click 99`, one synthetic sample each,
through both models with 160 ms of silence and a 0.6 confidence floor. The rule tested
runs a number only when the models do not give different valid numbers.

| Spoken | Right for its own model | Right under the rule | Correct but blocked | Wrong number accepted |
| --- | --- | --- | --- | --- |
| Spanish | 85 of 99 | 53 of 99 | 32 | 7 |
| English | 93 of 99 | 67 of 99 | 26 | 4 |

For example, Spanish "clic veinte" was heard correctly (0.98), but English returned
"click ninety" (1.00). Comparing confidence fails too: for "clic treinta y dos",
English returned "click twenty four" at 0.95 to 1.00. English "escape" was also heard
by Spanish as "escribe" (0.82 to 0.96), a conflict if `escribe` counts as a command.
No replacement rule has been measured.

### Missing words and aliases

| Word | Spanish model | English model | Smallest workaround |
| --- | --- | --- | --- |
| `etiquetas`, `dilo`, `clic` | Present | `etiquetas`, `dilo` missing | None needed: they are Spanish words |
| `labels`, `click` | `labels` missing | Present | None needed |
| `chrome` | Present, but "abre chrome" was not recognized | Present | Alias `navegador` |
| `zed` | Missing | Present | Alias `editor` |
| `sideboard` | Missing | Present | Alias `pizarra` |
| `herdr` | Missing | Missing; "open herdr" ran as "open terminal" | Alias `agentes` |
| `ptyxis` | Missing | Missing | Alias `terminal` |
| `terminal`, `spotify`, `claude`, `dani` | Present | Present | None needed |

The aliases `navegador`, `editor`, `pizarra`, `agentes` and `terminal` were each
recognized once from Spanish synthetic speech.

### Wake word

Spanish model, 8 commands after "dilo", one pass each. "Joined" adds each whole
`dilo <command>` phrase to the grammar. Speed is the `espeak-ng -s` value.

| Speech | Separate words | Joined phrases |
| --- | --- | --- |
| Speed 175, no pause | 0 of 8 | 1 of 8 |
| Speed 130, no pause | 4 of 8 | 8 of 8 |
| Speed 175, comma after "dilo" | 0 of 8 | 8 of 8 |
| Speed 130, comma after "dilo" | 8 of 8 | 8 of 8 |

A recognizer that knows only "dilo" heard it 0 of 8 times at speed 175 and 8 of 8 at
130. At speed 130 it also heard "dilo" in 3 of 10 unrelated phrases: "digo que sí", "el
hilo" and "hola mundo". This puts M2's limit of one false activation per hour at risk.
Synthetic speech may be the cause, so this is UNVERIFIED with your voice. Proposed for
M2: joined phrases, then test with your voice. If that fails, you choose between a pause
after "dilo", another wake word, or the hotkey only.

### Overlay and typing

| Check | Result |
| --- | --- |
| ARGB transparency | Passed: 50% red over white read back as (255, 127, 127) |
| Click-through, empty input region | Passed: a click under the overlay reached the button |
| Focus and stacking | Passed: focus unchanged; stayed above a window raised later |
| Full screen draw and upload of two rectangles, 50 runs | Median 22 ms, p95 37 ms (budget 35 ms: missed), max 63 ms; up to 148 ms in an earlier run under load |
| `ñ á é í ó ú ü ¿ ¡` through XTEST, `us` layout | Exact, 9 spare key codes assigned |
| Same with `latam` | Exact, 6 assigned; also exact with all 9 reassigned |

Every typing run sent 360 characters into a GTK 3 entry, and all were exact, including
with no delay after remapping or between keys. The test restored the first two levels
of the key map. Code: `x11rb` 0.14.0 and `cairo-rs` 0.22.11. Screen reading on Xvfb
needed `xfwm4 --vblank=off`.

### Accessibility

Desktop accessibility was on in the private session, and for Sideboard and Claude
Desktop `org.a11y.Status IsEnabled` was also set to true. With accessibility off,
Chrome did not appear on the bus, with or without the flag. Times are Python
`libatspi`, 5 scans, cache cleared on the application object. Clickable means a
visible button, link, entry or similar.

| App | Nodes / clickable | Node by node, median | Coordinates |
| --- | --- | --- | --- |
| Chrome 159, no flag | 2 / 0 | 2 ms | Nothing to click |
| Chrome 159, flag | 255 / 47 | 168 ms; Collection 2 ms, 6 ms with positions | 30 of 30 page buttons clicked; an earlier run that waited 150 ms per click counted 15 |
| Sideboard debug build `7accef6` | 54 / 7 | 158 to 177 ms; no Collection | "Export" click opened its menu |
| Claude Desktop, login screen, no flag | 2 / 0 | 1 ms | Nothing to click |
| Claude Desktop, login screen, flag | 38 / 5 | 24 ms; Collection 1 ms with positions | "Menu" click opened the menu |
| Zed 1.33.0, software rendering | Not on the bus | None | Use the grid |
| Spotify (snap) | UNVERIFIED | None | The snap forces its own `HOME`, so it cannot be isolated |

- Window coordinates plus the X11 window origin were correct in all click tests, with
  client-side shadows included in the origin.
- Sideboard reports an empty application name, so Dilo must match applications by
  process ID.
- The logged-in Claude Desktop interface and Zed on the real GPU are UNVERIFIED.

### Capture devices

`arecord -l` and `wpctl status` show one capture device: the internal 92HD91BXX analog
input (card 0, device 0). The C-Media headset is unplugged. Nothing was recorded, so
16 kHz delivery and device switching are UNVERIFIED.

### Dependency audit

A temporary crate with the versions of section 4 locked 303 packages. `cargo-audit`
0.23.0 and `cargo-deny` 0.22.3 found no vulnerability.

- Three "unmaintained" warnings: `zvariant`, `zvariant_derive` and `zbus_names`
  (RUSTSEC-2026-0370 to 0372). They come through `atspi` 0.30.0, the newest release.
  They were merged into `zbus` 6, so watch for an `atspi` update.
- `zbus` is built twice (5 for `atspi`, 6 for `ksni`).
- `cargo deny check` passes when the allowed licenses are MIT, Apache-2.0,
  Apache-2.0 WITH LLVM-exception, BSD-3-Clause, ISC, Unicode-3.0, Unlicense and MIT-0.

### Still needs the real Xfce session

- Login, both monitors, sound, the status icon area and that GNOME still works.
- Overlay and clicks on both monitors with the real GPU and compositor settings.
- AT-SPI for the everyday apps, including Ptyxis, logged-in Claude Desktop, Spotify
  and Zed.
- Typing in each real app and in herdr, Claude Code and dani; delete-word and tab keys.
- Both microphones, switching between them and 16 kHz capture.
- Wake word and command accuracy with your voice.

## 10. Final validation results

Measured on 2026-12-25 with the release binary (Rust 1.97.1, `target/release/dilo`) on
private Xvfb displays chosen with `-displayfd`, xfwm4 without a compositor, a private
`dbus-run-session`, synthetic 16 kHz `espeak-ng` speech, a fake `herdr`, a temporary
Chrome for Testing profile and a local fake OpenRouter server. The machine was loaded
(load average 6 to 36 across the runs and swap 4.0 of 4.0 GiB in use). Synthetic
accuracy is not accuracy with a real voice. No real microphone, user Chrome profile,
real herdr or real OpenRouter call was used.

### Measured results

| Check | Target or requirement | Measured on 2026-12-25 | Result |
| --- | --- | --- | --- |
| Every command in Spanish and English through synthetic audio | All 18 commands in both languages work end to end | All 18 commands produced their action in both languages: labels, click, type, dictation, delete, enter, tab, escape, arrow up/down, control c, scroll up/down, open, next/previous/close tab and para/stop | Pass, with the synthetic free-text limit below |
| Synthetic `escribe`/`type` free text | Command works; exact text is a live-voice question | Typing executed in both languages; synthetic Vosk text was not exact for every phrase (for example English `hello world` was heard partly wrong) | Command pass; exact synthetic text UNVERIFIED |
| Cancellation | `para`/`stop` hides labels, stops pending work and dictation | Cancelled click, scroll, typing and dictation work in the synthetic runs and in the existing state, voice, keys and dictation tests | Pass |
| Offline local commands | Local commands work with no network and no early cloud audio | Under `strace -f -e trace=network`, a local labels/click/scroll/para run made no `AF_INET` or `AF_INET6` syscalls; the fake server saw no requests before dictation activation | Pass |
| Settings | Invalid setting shows a clear message and uses its default | `config_metrics` covers every setting, bad values, broken TOML and the example file; 8 tests pass | Pass |
| Autostart entry | Runs only in Xfce; waits for audio and status area | `dilo.desktop` has `OnlyShowIn=XFCE;`; a test started Dilo with the audio source delayed 1.5 s and a fake StatusNotifierWatcher starting late: Dilo stayed up, answered commands, loaded models after audio appeared and registered its tray after the watcher appeared | Pass in synthetic session |
| User install | Release binary in `~/.local/bin` with libvosk findable | `dilo install` copies the binary and `libvosk.so` to `~/.local/lib/dilo/`; `readelf -d` shows RUNPATH with the build libvosk directory and `$ORIGIN/../lib/dilo`; the installed copy runs | Pass |
| Idle CPU | Under 5% of one core; Vosk asleep in silence | 1.121% of one core over 180.2 s; Vosk decoder threads used 0 ticks | Pass |
| Total memory | Under 400 MB | Validation runs peaked at 267 to 288 MB VmHWM; the 180 s idle run peaked at 253.7 MB; the stability run peaked at 327 MB (334,824 kB) including its 59 MB synthetic WAV buffer | Pass |
| 30+ minute stability | At least 30 minutes watching memory growth | 31.98 minutes (1918.6 s), sampled every 5 s while 80 command cycles ran: VmHWM stayed between 334,304 and 334,824 kB (+0.16% for the whole run); after warm-up VmRSS was 334,652 kB at 60 s, median 317,960 kB and 318,444 kB at the end (no upward trend; pages were evicted under swap pressure) | Pass for 32 minutes; 8-hour run UNVERIFIED |
| 8-hour stability | No memory growth above 10% over 8 hours | Not run | UNVERIFIED |
| Dependency audit | `cargo-audit` reports no vulnerability | 292 crate dependencies scanned; no vulnerability; 3 unmaintained warnings (RUSTSEC-2026-0370, 0371, 0372 via `atspi`/`zbus` 5, same as M0) | Pass with warnings |
| Repository checks | `fmt`, `clippy -D warnings`, all tests | `cargo fmt --all --check` and `cargo clippy --all-targets --all-features -- -D warnings` passed. After the round-1 fixes, `cargo test --all-features --no-fail-fast` ran once from 22:42 to 23:05 (load average 18.79 before, 9.90 after, with a spike to 131 during the run) and exited 101: only `typed_app` failed, at `xfwm4 did not become ready`; every other target passed, including `atspi`, `browser`, `chrome_app`, `dictation_app`, `speech`, `voice_app` (idle 1.963% of one core, 0 Vosk ticks) and `x11`, with 2 ignored tests (live OpenRouter and the x11 sigterm helper). `typed_app` passed alone at load average 10.22 to 10.81. Earlier targeted runs after the fixes: `lib` 35 passed at load 17.64 to 19.08; `startup` 2 passed at load 25.04 to 23.97; `dictation_app` passed at load 15.74 to 14.69; `browser` failed twice under load (extension did not connect at load 19 to 26; 17 of 20 labels at load 23.49 to 24.86) and passed at load 18.91 to 19.06; `chrome_app` passed at load 22.29 to 23.80 and 21.26 to 18.87, and failed once at load 24.95 to 21.26 with `clic 2` rejected as click failed. The single full `cargo test --all-features` command did not pass in this run. | All targets pass individually; full single-command run failed only `typed_app` under a load spike; not green as one command |

### Latency per step

Timestamps come from the app's metrics log (`speech_end -> silence_confirmed ->
stt_done -> parsed -> action_sent -> visible`, plus `upload_start`, `first_byte` and
`response_done` for dictation). `visible` is the X server confirming the overlay or
input; the 33 ms compositor frame is not included and was not checked with a screen
recording. Values are milliseconds: median, p95, max, and `n`.

| Path and step | Target in section 1 or milestone | Measured (median, p95, max; n) | Result |
| --- | --- | --- | --- |
| Click: confirm silence, speech end to silence confirmed | 160 ms | 184.1, 212.1, 224.2; n=53 | Missed step by ~24 ms; total click still passes |
| Click: finish decoding | 40 ms | 0.0, 0.0, 0.0; n=53 (words are decoded during the trailing silence) | Pass |
| Click: parse and check label | 2 ms | 0.0, 0.8, 0.9; n=53 | Pass |
| Click: hide labels, move pointer, click | 10 ms | 8.6, 17.9, 23.7; n=53 | Median passes; p95 and max miss 10 ms |
| Click: total speech end to visible | Under 300 ms | 194.1, 228.4, 240.6; n=53 (timing loops: 194.1, 228.4, 240.6; n=50) | Pass |
| Click with a longer possible number | ~352 ms by design, misses 300 ms | Not timed separately; `voice_app` scenario 5 clicked grid cells 48 and 32 after the 300 ms wait | UNVERIFIED timing; functional pass |
| Labels: warm cache, after recognition (stt_done to visible) | 78 ms warm total (including 33 ms compositor) | 7.5, 14.2, 18.2; n=50 warm | Pass |
| Labels: first cold scan, after recognition | 193 ms cold total (including 33 ms compositor) | 52.0 and 559.8 for the two cold starts (n=2) | Missed cold budget once under load |
| Labels: all after recognition | Under 200 ms at p95 | 7.9, 90.3, 559.8; n=55 | p95 passes; max cold outlier misses |
| Labels: total speech end to visible | Not the section 1 definition; reported for reference | Spanish timing p95 224.1; English timing p95 270.3 | Over 200 ms if measured from speech end |
| Dictation: confirm silence | 500 ms | 500.1, 524.5, 541.3; n=26 | Median passes; p95 and max miss under load |
| Dictation: encode and upload (upload_start to first_byte) | 200 ms | 271.7, 2774.3, 3216.3; n=26 local fake server, load average 15 to 20 | Missed; includes the warm-up wait after the clock fix; earlier n=30 run at load 6 to 11 measured 24.5, 247.1, 309.2 before the clock fix |
| Dictation: transcribe (first_byte to response_done) | 400 ms | 0.0, 0.0, 0.0; n=26 local fake server | Pass locally; real OpenRouter latency UNVERIFIED |
| Dictation: check and type (response_done to visible) | 100 ms | 53.9, 517.6, 2028.0; n=26 | Median passes; p95 and max miss under load |
| Dictation: total, short phrases (12 Spanish, 14 English) | Under 1.5 s at p95 for 30 phrases up to 10 s | 828.3, 3729.2, 4020.1; n=26 at load average 15 to 20; earlier n=30 run at load 6 to 11 measured 567.1, 789.4, 897.1 | Median passes; p95 and max miss in the loaded re-measurement; 10 s clips UNVERIFIED |
| Dictation: two extra scenario dictations | Under 1.5 s | One had a 2.7 s upload/warm-gate outlier (total 3261.7 ms) on the loaded machine; totals are unaffected by the clock fix; n=32 pooled p95 948.1 ms | Reported miss/outlier; see limitations |

`escribe`/`type` has no latency target in the brief; measured total was 1407 ms median
(n=3; 500 ms text silence plus about 900 ms free-text decode). No target was weakened
to make a row pass.

### UNVERIFIED items

| Item | Why it is UNVERIFIED |
| --- | --- |
| Real Xfce login, autostart after login, dual monitors, real audio routing and status icon area | The user is logged in to GNOME on Wayland; the real Xfce session was not available. Autostart and waiting were tested only on private Xvfb and D-Bus |
| 8-hour stability run and the 10% memory-growth limit over 8 hours | Only the 32 minute stability run above was done |
| Live voice accuracy in Spanish and English, 95% of 100 commands, wake-word false activations | Only synthetic `espeak-ng` speech was used; synthetic accuracy is not voice accuracy |
| Both microphones, headset plug/unplug switching and 16 kHz capture from the internal microphone | No microphone was recorded; the C-Media headset was unplugged and headset testing is deferred |
| Chrome extension on 10 everyday sites, 95% of visible links/buttons/inputs and p95 under 200 ms on real pages | Only the local fixture pages and Chrome for Testing were used |
| Real apps: Chrome profile and live pages, Ptyxis tabs, Claude Code, dani, logged-in Claude Desktop, Zed, Spotify (snap) and Sideboard | They were not driven in the real Xfce session; AT-SPI exposure and real key maps need the user's first live test |
| Real herdr tabs | Tests use a fake `herdr` executable; the user's real herdr tabs were never touched |
| Typing 200 characters 20 times in each real app, and real delete-word and tab keys in each app | Verified on a GTK fixture and xterm only; real apps need the first live test |
| Cloud dictation through the real OpenRouter service, Groq provider routing, 10-second clips, real cost and live daily cap | Only the local fake server was used; no OpenRouter credit was spent ($0.00) |
| Compositor frame visibility delay | Metrics end at X server confirmation; no screen recording was made |
| 300 ms longer-number wait latency | Functional behaviour is tested; latency was not timed separately |

### Defects fixed during validation

- The tray update (`ksni` blocking `Handle::update`) ran inside the IO thread's tokio
  runtime and panicked as soon as the status icon existed and the state changed from
  Idle. The tray now runs on a dedicated thread with a channel, and the startup test
  checks a state update after the watcher appears.
- Dilo gave up after 800 ms when no microphone was available, which could happen when
  Xfce starts autostart before audio. It now waits for capture while accepting early
  requests, then loads the voice models.
- The status icon no longer fails when Xfce's status area starts after Dilo; `ksni`
  keeps waiting for the StatusNotifierWatcher and host.
- Dictation now records `upload_start`, `first_byte` and `response_done` in the step
  latency log, and dictation audio records its speech timing. The clock now starts
  just before `transcribe_audio`, so a warm-up wait stays in the upload step instead
  of appearing in check-and-type; `dictation_app` scenario E holds warm-up for 4 s
  and asserts the wait is in `UploadStart -> FirstByte`, not after `ResponseDone`.
- Chrome extension frame recovery: `extension/background.js` forgot a frame after a
  single 1 s timeout or send error, so later `etiquetas` calls returned partial labels
  or only the grid. It now keeps the frame after a timeout and removes it only on
  unload or when Chrome confirms the frame is gone. A Node simulation of the real
  `background.js` with one slow main-frame reply recovers from 6 labels to 20 and 20
  on the next two requests; the old code failed at 6.
- Dictation without a microphone: the audio wait queued `StartDictation` forever, so
  `dictado` stayed in Dictating. It now answers `StartDictation` with
  `DictationFailed` until capture works and prints one `waiting for microphone`
  message that includes any `Failed` reason. The startup test checks `dictado`
  returns to Idle and the message appears once; a unit test checks the failure reason.
- Chrome test navigation: the earlier claim that this was "not an app or extension
  bug" and that labels "always passed" was wrong. Failures at lines 831, 844, 867 and
  699 included missing labels and `clic 2` click failures before navigation; the
  background frame bug above is a real cause. The navigation helper now opens
  `chrome://version` through Chrome's DevTools HTTP endpoint instead of XTEST typing,
  with longer waits for Chrome startup and overlays. After the fixes `chrome_app`
  passed at load average 22.29 to 23.80 and 21.26 to 18.87, and failed once at load
  average 24.95 to 21.26 with `clic 2` rejected as click failed. The full-suite run
  later passed `chrome_app` in 10.09 s.
- Debug idle CPU: `earshot` now builds with `opt-level = 3` in the dev profile, so
  the debug binary measures realistic idle CPU instead of unoptimized detector
  overhead. A direct debug probe went from 6.1% to 2.0% of one core; release idle
  CPU was already 1.121%. The idle test target passed alone at 2.024% and 0 Vosk
  ticks with load average 7.46 to 6.64.
