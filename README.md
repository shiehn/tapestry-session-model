![Tapestry](docs/images/session-model.png)

# Tapestry

**The multi-track session model: tracks, clips, lanes and scenes, edits with undo, a crash-safe project store.**

Tapestry is the component that holds what a project is and how it changes, and is part of **Signals & Sorcery**, an
ecosystem of Rust audio components for building high-performance audio applications and DAWs.

**Status: In progress. The crash-safe project store, [`tapestry-store`](crates/tapestry-store), is here. The session
model and its edits are planned.**

**Documentation:** [signalsandsorcery.com/components/tapestry-session-model](https://signalsandsorcery.com/components/tapestry-session-model/) · [all twelve components](https://signalsandsorcery.com/components/) · [for agents](https://signalsandsorcery.com/#for-agents) · [llms.txt](https://signalsandsorcery.com/llms.txt)

## What it does

Every DAW has a document: tracks in folders, clips on a timeline, automation, a tempo map, plugin chains, maybe a
grid of launchable clips. Every DAW also needs undo that never lies, and a project folder that survives a crash in the
middle of a save. Tapestry is those three things as one generic model.

### The model

- **Tracks and folders**, with ordering, folder submixes and sends.
- **Clips**, MIDI and audio, of one clip type used both on a timeline lane and in a launcher slot.
- **Lanes**: each track has a timeline lane and an optional column of launcher slots. Take lanes and comping are part
  of the design.
- **Scenes and launch groups**: rows of slots that launch together, with a flag for whether a group owns its tracks.
- **An optional section layer** (intro, verse, chorus) above the timeline.
- **Automation lanes** for any parameter, with curves.
- **Tempo, meter and key maps**, using [Orrery](https://github.com/shiehn/orrery-musical-time)'s types.
- **Plugin chains as data**: which plugin, in which slot, with a reference to its saved state.
- **App data on every entity**: namespaced, size-capped, opaque values an application attaches to a project, track,
  clip or scene. Tapestry stores and versions them but never reads them, so an application can add its own concepts
  without forking the model.

The goal is that one model can describe a linear, timeline-first DAW, a session and arrangement DAW with a clip
launcher, and new shapes nobody has built yet.

### Edits with inverses

Every change is an **intent**: a typed edit that applies to the document and returns the new document and its
inverse. Intents are written to an append-only log. That gives you linear undo and redo, replay of a whole session
from the log, and an inverse self-check (apply, invert, compare) that tests run over every intent. Applications can
register their own intents beside the built-in ones, and get undo and replay for free.

### The project store

A project is a folder: canonical JSON for the document, content-addressed blob stores (audio, plugin state, renders),
append-only logs, and a manifest. Saving uses a two-step commit with file-system barriers, so a crash at any moment
leaves either the old project or the new one, never a mix. Opening verifies what it reads. Unused blobs are collected,
and a lock stops two processes writing one project. Applications register their own stores and logs in the same
folder.

**This part exists now,** as [`tapestry-store`](crates/tapestry-store):
- **Atomic multi-file commits.** A power cut, a crash or a full disk at any instant leaves a project that opens as the
  last committed version or the one before it. The flushes and barriers are chosen per platform: `F_FULLFSYNC` on
  macOS, `fsync` or `syncfs` on Linux, `NtFlushBuffersFileEx` on Windows.
- **Content-addressed blobs** (SHA-256), streamed in, never rewritten, and collected through a trash with a grace
  period.
- **Append-only logs** whose records survive a crash up to the last committed one.
- **One writer at a time,** with a record of a writer that died holding the project.
- **A normative on-disk format,** [`FORMAT.md`](crates/tapestry-store/FORMAT.md), so another program can read, verify
  and recover a project without this crate.
- **Checked by simulation.** A simulated file system cuts power at every step of every commit, compaction, open and
  heal, keeping or losing each unflushed write, and the project must open as the old or the new version every time.
  It also injects a full disk and failed flushes at every step.

## The crate

```sh
cargo add tapestry-store --git https://github.com/shiehn/tapestry-session-model
```

`cargo run -p tapestry-store --example autosave -- <folder>` runs an autosave loop with a session file, an edit log and
one sample. Features: `real-io` (the default: the real file system on macOS, Linux and Windows) and `serde` (JSON
helpers). The web and mobile build the simulator and the pure logic without `real-io`.

## How it will be used

```rust
// Illustrative sketch: planned, not final.
use tapestry::{Project, Store, intents::*};

let mut store = Store::create("MySong.project", StoreSpec::default())?;
let mut doc = store.open_document()?;

let drums = doc.apply(TrackInsert::audio("Drums"))?;
let clip = doc.apply(ClipPlace::new(drums, media_ref, Bars(1)..Bars(9)))?;
doc.apply(AutomationAdd::volume(drums).point(Bars(8), -12.0))?;

doc.undo()?;                       // the automation point is gone
doc.redo()?;                       // and back
store.commit(&doc)?;               // crash-safe save

// An application's own intent, with undo and replay for free:
doc.registry_mut().register::<MyApp::SetMood>();
```

## Design principles

- **One source of truth.** Every change goes through an intent, so the log, undo and replay always agree with the
  document.
- **Crash safety is tested.** The store runs against a crash simulator that interrupts writes at every step.
- **Versioned formats.** The document, the store layout and the log all carry versions, are documented, and refuse
  unknown major versions.
- **Generic by rule.** No concept from any one product lives in the model. Product concepts attach through app data
  and app intents.
- **No global state.** A project is a value. Many can be open at once.
- **Headless.** The model is plain data and functions; it needs no window and no audio.
- **Platforms.** Pure Rust over the file system: macOS, Windows and Linux. A WebAssembly build that edits projects in
  a browser is a later exploration.

## How it fits

Tapestry is in the "musical structure" row of Signals & Sorcery, beside
[Procession](https://github.com/shiehn/procession-timeline-engine). It depends on
[Orrery](https://github.com/shiehn/orrery-musical-time) for time types and
[Runecraft](https://github.com/shiehn/runecraft-audio-core) for its floor. It produces the mixer description that
[Leyline](https://github.com/shiehn/leyline-audio-graph)'s compiler turns into a graph, and refers to media in
[Scriptorium](https://github.com/shiehn/scriptorium-audio-media) by content. Above it,
[Grimoire](https://github.com/shiehn/grimoire-daw-engine) turns a project into a playback description for Procession
and exposes intents through its protocol.

What Tapestry deliberately doesn't do:

- **No playback.** It describes; Procession and Leyline play.
- **No user interface.** Editors emit intents; Tapestry applies them.
- **No collaborative merging.** It is a linear log, not a CRDT. Real-time collaboration is a different problem.
- **No interchange yet.** Import and export of an open DAW project format is a later addition.

## The Signals & Sorcery components

Signals & Sorcery is an ecosystem of twelve Rust audio components ([signalsandsorcery.com](https://signalsandsorcery.com)). Each one is useful on its own, and together they
make a complete engine for audio applications and DAWs. Components meet at small published interfaces (traits, plain
data types, a wire protocol and documented file formats), never at each other's internals, so any one of them can be
replaced by another crate or by your own code.

| Component | Repository | Role | Status |
|---|---|---|---|
| [Runecraft](https://signalsandsorcery.com/components/runecraft-audio-core/) | [runecraft-audio-core](https://github.com/shiehn/runecraft-audio-core) | Shared contracts, realtime safety, process isolation and realtime-safe logging: the floor every other component stands on | Available (0.4, macOS) |
| [Orrery](https://signalsandsorcery.com/components/orrery-musical-time/) | [orrery-musical-time](https://github.com/shiehn/orrery-musical-time) | Tempo and meter, transports, bar, beat and sample maths, timed MIDI | Available (0.4, macOS) |
| [Summoner](https://signalsandsorcery.com/components/summoner-plugin-host/) | [summoner-plugin-host](https://github.com/shiehn/summoner-plugin-host) | Out-of-process VST3 and Audio Unit plugin hosting with crash isolation | Available (0.4, macOS) |
| [Aethergate](https://signalsandsorcery.com/components/aethergate-audio-platform/) | [aethergate-audio-platform](https://github.com/shiehn/aethergate-audio-platform) | Audio devices (cpal, CoreAudio, a fake device for tests) and shared-memory meters | Planned |
| [Leyline](https://signalsandsorcery.com/components/leyline-audio-graph/) | [leyline-audio-graph](https://github.com/shiehn/leyline-audio-graph) | A realtime audio graph with delay compensation, and a compiler from an edit model to a graph | Planned |
| [Cantrips](https://signalsandsorcery.com/components/cantrips-audio-dsp/) | [cantrips-audio-dsp](https://github.com/shiehn/cantrips-audio-dsp) | Built-in mixer DSP: sampler, fader, pan, meters, compressor | Planned |
| [Scriptorium](https://signalsandsorcery.com/components/scriptorium-audio-media/) | [scriptorium-audio-media](https://github.com/shiehn/scriptorium-audio-media) | Decode and encode, a sample store, streaming voices, crash-safe recording | Planned |
| [Tapestry](https://signalsandsorcery.com/components/tapestry-session-model/) | [tapestry-session-model](https://github.com/shiehn/tapestry-session-model) | Tracks, clips, lanes and scenes; edits with undo; a crash-safe project store | In progress: the store is here |
| [Procession](https://signalsandsorcery.com/components/procession-timeline-engine/) | [procession-timeline-engine](https://github.com/shiehn/procession-timeline-engine) | What plays in each block: regions, notes, automation, launches | Planned |
| [Grimoire](https://signalsandsorcery.com/components/grimoire-daw-engine/) | [grimoire-daw-engine](https://github.com/shiehn/grimoire-daw-engine) | The assembled engine and its headless JSON-RPC protocol | Planned |
| [Familiar](https://signalsandsorcery.com/components/familiar-plugin-sdk/) | [familiar-plugin-sdk](https://github.com/shiehn/familiar-plugin-sdk) | An SDK for plugins and panels that extend a Signals & Sorcery engine | Planned |
| [Glyphwork](https://signalsandsorcery.com/components/glyphwork-audio-ui/) | [glyphwork-audio-ui](https://github.com/shiehn/glyphwork-audio-ui) | Audio UI widgets: meters, knobs, faders, waveforms | Planned |

Dependencies point down, never up. A component may depend on components in the rows below it, never on one above
it, and most need far less than everything below them.

```text
Extend and display   Familiar, Glyphwork
The engine           Grimoire
Musical structure    Tapestry, Procession
Signal flow          Leyline
Sound and devices    Cantrips, Scriptorium, Aethergate, Summoner
The floor            Runecraft, Orrery
```

## Licence

MIT. See [LICENSE](LICENSE).
