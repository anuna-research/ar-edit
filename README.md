# ar-edit

A CLI video editor that enables transcript-based editing. Edit video by manipulating text transcripts rather than scrubbing timelines. Transcribe locally with whisper.cpp, preview with VLC, render with ffmpeg.

## Quick install

With a recent stable Rust toolchain and Cargo installed, build and install with:

```bash
cargo install --locked --git https://git.anuna.io/anuna-research/ar-edit.git ar-edit
```

The binary is installed to `~/.cargo/bin` by default; ensure that directory is on
your `PATH`. Install [ffmpeg](https://ffmpeg.org/) for video processing and
[whisper.cpp](https://github.com/ggerganov/whisper.cpp) for transcription (see
[Dependencies](#dependencies)), then check your setup:

```bash
ar-edit --help
ar-edit doctor
```

## How it works

1. **Transcribe** — whisper.cpp produces word-level timestamps for each source video
2. **Index** — ffmpeg detects scene changes and extracts thumbnails for visual context
3. **Edit** — build an edit document by selecting word ranges, scene ranges, or time ranges from sources
4. **Preview** — watch the assembled edit in VLC with optional timecode/shot ID overlay
5. **Render** — ffmpeg concatenates segments into a final video with optional subtitles

The edit document is a thin reference layer — it stores only source IDs and range pointers. Transcripts and scene indices are the source of truth for timing and content.

## Dual-mode interface

- **TUI mode** (`ar-edit tui`) — interactive ratatui terminal UI for humans
- **CLI mode** (`ar-edit <command> --json`) — structured output for LLM agents

Both modes operate on the same project files. The TUI watches for external changes so human and agent edits stay in sync.

## Usage

```bash
# Project setup
ar-edit init my-project
cd my-project
ar-edit add interview.mp4 broll.mp4
ar-edit doctor                          # check ffmpeg, whisper.cpp, VLC

# Transcription
ar-edit transcribe --all
ar-edit transcripts search "climate"

# Visual indexing
ar-edit index --all
ar-edit index set-description src-001 --scene 0 --text "Wide shot of office"

# Demo bundles recorded by `ar-crawl session --record` (SPEC-004)
ar-edit demo import ../demo/               # silent source + narration transcript
                                           # + step scenes + markers/POIs + cursor log

# Editing
ar-edit edit create rough-cut
ar-edit edit add-segment rough-cut --source src-001 --from-word 0 --to-word 52
ar-edit edit add-segment rough-cut --source src-002 --from-scene 0 --to-scene 2
ar-edit edit show rough-cut
ar-edit validate rough-cut

# Export without rendering
ar-edit edit export rough-cut -o shots.csv
ar-edit edit export rough-cut -o timeline.json
ar-edit edit export rough-cut -o captions.srt --max-words 7

# Review
ar-edit play rough-cut --overlay
ar-edit undo rough-cut
ar-edit redo rough-cut

# Render
ar-edit render rough-cut -o final.mp4 --subtitles

# Markers (source review)
ar-edit mark src-001 --from-word 45 --to-word 120 --label select --note "Best take"
ar-edit markers --json

# Points of interest (single-moment annotations)
ar-edit poi add src-001 --at-word 45 --category highlight --note "Key statistic"
ar-edit poi add src-001 --at-ms 62500 --category issue --note "Mic bump"
ar-edit poi list src-001 --category highlight
ar-edit poi remove src-001 --id poi-001

# Text-based editing
ar-edit transcripts export --format editable -o draft.md
# ... edit the markdown ...
ar-edit edit from-transcript draft.md

# Realtime collaboration (SPEC-003, experimental)
ar-edit share                 # prints a pairing phrase, e.g. 7-saturn-pioneer
ar-edit pair 7-saturn-pioneer # join from another machine
ar-edit session status        # session + sync status
```

### Cut lists and subtitle files

`ar-edit edit export <edit>` resolves time, word and scene ranges in playback
order. It prints a JSON array by default. Use `-o` to infer the format from
the filename or `--format json|csv|srt` to choose it explicitly. Existing
files are protected unless you pass `--force`. Use `--dry-run` to check the
export without writing it.

JSON and CSV include the shot and source IDs, project path, original filename,
notes, and source and timeline in/out points in milliseconds. Each out point
is exclusive. CSV combines multiple notes in a single multiline field. The
export works with offline media when the necessary project data is available.

SRT uses the same word timings as embedded subtitles. `--max-words N` breaks up
long segments at word boundaries. Shots without transcripts still contribute
their duration to the timeline. Check the draft against the final audio,
especially if you replace dialogue or add cutaways after export.

### Realtime collaboration (experimental)

`ar-edit share` / `ar-edit pair <phrase>` let two or more instances co-edit a
project over a direct peer-to-peer connection. The edit document is a
[CRDT](specs/concepts/CRDT.md) ([Loro](specs/concepts/Loro.md)), so concurrent
edits merge automatically; source media syncs content-addressed by
[BLAKE3](specs/concepts/BLAKE3.md). The `<num>-<word>-<word>` phrase uses the
[BIP39](specs/concepts/BIP39.md) wordlist; peers find each other **serverless**
via phrase-keyed [pkarr](specs/concepts/pkarr.md) records on the
[BitTorrent Mainline DHT](specs/concepts/Mainline%20DHT.md) (no rendezvous
server to host), then run [SPAKE2](specs/concepts/SPAKE2.md) over the direct
[iroh](specs/concepts/iroh.md) connection.

Status: the CRDT engine, iroh transport, blob-integrity sync, delta reconnect,
presence, and rendezvous relay are implemented and tested in the
`ar-edit-collab` crate. The **live session transport is behind the
`collab-transport` build feature** (needs rustc ≥ 1.91), and the **SPAKE2
pairing is pending a mandatory security review** (ADR-009) before production
use — so `pair` currently validates the phrase and reports status rather than
opening a live session in default builds. See
[SPEC-003](specs/SPEC-003-realtime-collaborative-editing.md) (implementation
status is tracked in its Open Questions, OQ-7/OQ-8).

## Shot ranges

Each shot references a source via one of three range types:

| Type | Flag | Requires | Example |
|------|------|----------|---------|
| Word range | `--from-word / --to-word` | Transcript | `--from-word 0 --to-word 52` |
| Scene range | `--from-scene / --to-scene` | Scene index | `--from-scene 0 --to-scene 2` |
| Time range | `--from-ms / --to-ms` | Nothing | `--from-ms 15000 --to-ms 22000` |

## Project structure

```
my-project/
├── manifest.json
├── sources/
│   ├── src-001.mp4
│   └── src-002.mp4
├── transcripts/
│   ├── src-001.transcript.json
│   └── src-002.transcript.json
├── index/
│   ├── src-001.index.json
│   └── src-002.index.json
├── thumbnails/
│   └── src-001_00m10s.jpg
├── edits/
│   └── rough-cut.edit.json
└── annotations/
    ├── src-001.markers.json
    └── src-001.pois.json
```

## Dependencies

| Tool | Purpose | Required |
|------|---------|----------|
| [ffmpeg](https://ffmpeg.org/) | Video processing, rendering, thumbnails | Yes |
| [whisper.cpp](https://github.com/ggerganov/whisper.cpp) | Local transcription | For transcription |
| [VLC](https://www.videolan.org/) | Preview playback | No (ffplay fallback) |

Run `ar-edit doctor` to check availability.

> **Overlays need a libfreetype-enabled ffmpeg.** The timecode/shot-ID overlay
> (`ar-edit play --overlay`, `ar-edit render --burn-overlay`) is drawn with
> ffmpeg's `drawtext` filter, which is only compiled in when ffmpeg is built
> against libfreetype. Some packaged builds omit it — notably Homebrew's core
> `ffmpeg`. If `ar-edit doctor` reports `overlay (drawtext) MISSING`, install a
> build that includes it (macOS: `brew install homebrew-ffmpeg/ffmpeg/ffmpeg`).
> Everything else works without it.

## Building

```bash
make build          # debug build
make release        # release build
make install        # install to ~/.cargo/bin
make test           # run all tests
make check          # fmt + clippy
make fmt-fix        # auto-format code
```

Or directly with cargo:

```bash
cargo build --release
```

## Specs

See [`specs/`](specs/) for the full specification:

- [SPEC-001](specs/SPEC-001-transcript-video-editor.md) — functional requirements
- [SPEC-002](specs/SPEC-002-points-of-interest.md) — points of interest (single-moment annotations)
- [SPEC-003](specs/SPEC-003-realtime-collaborative-editing.md) — realtime collaborative editing via p2p CRDTs
- [DATA-MODEL](specs/DATA-MODEL.md) — data structures and relationships
- [IMPL-001](specs/IMPL-001-implementation-plan.md) — implementation phases
- [ADR-001](specs/ADR-001-event-sourced-edits.md) — event-sourced edit document
- [ADR-002](specs/ADR-002-tagged-union-shot-ranges.md) — tagged union shot ranges
- [ADR-003](specs/ADR-003-subprocess-architecture.md) — subprocess architecture
- [ADR-004](specs/ADR-004-dual-mode-tui-cli.md) — dual-mode TUI + CLI
- [ADR-012](specs/ADR-012-cross-platform-source-linking.md) — cross-platform source linking

## License

AGPL-3.0 — see [LICENCE](LICENCE).
