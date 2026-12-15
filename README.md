# Seer

A native Mac app for media file management, metadata editing, codec detection, and re-encoding.

**Seer** (Tamil: சீர்) — to prune, order, uniformity, neatness.

Seer is written in Rust with [GPUI](https://www.gpui.rs). FFmpeg is linked
in-process, so nothing shells out to `ffmpeg` or `ffprobe`. The rules it is
built to are in [DESIGN.md](DESIGN.md).

## Features

### Available now

- **File browser** — Finder's keyboard and selection rules, back and forward history, sidebar locations, sorting, hidden files, and live reload when a folder changes
- **Media columns** — Codec and duration for every media file, probed in the background
- **Inspector** — Info, Streams and Bit Rate tabs for the selected file
- **Quick Look** — Press Space to preview the selected file without leaving the list: images, PDFs, video and audio with a scrubber (frames from formats macOS can't play), code with syntax colours and line numbers, and Markdown rendered or as text; the arrows move through the folder while it's open
- **Bit rate analysis** — Per-stream bit rate chart and statistics
- **Lossless stream removal** — Drop unwanted audio, subtitle and other streams without re-encoding; Seer suggests duplicates and says why, and the original goes to the Trash
- **Bulk rename** in **Clean Up → File Names** shows the inspector's offline suggestions for every video in the folder. Compare the current and proposed names, untick any you want to keep and rename the rest together. Subfolders are optional. Seer skips conflicting names and leaves the contents untouched
- **Clean Up → Streams** lists every video under a folder in one table: its name, year, how many streams it has and what they are by kind, sortable by any column. Rules mark what to tidy in every film at once: stream titles that carry a web address or don't describe their stream, subtitles that aren't in English, and lower-quality copies of a track. Unfold a film to rename or remove any single stream, or to rename the file after the title in its header ("Anjaan.2014.1080p.mkv" to "Anjaan (2014).mkv"), and tick only the films you want done now; the ticked ones are fixed in one go, one rewrite per file, and a file that is only renamed is just renamed
- **Re-encode** — Every video under a folder in one table with its resolution, codec, bit rate, audio and size, and beside each what encoding it again would save and about how long it would take. Sort by any column and filter by resolution (4K, 1440p, 1080p), audio format (TrueHD, DTS, FLAC, AAC…) and channels (7.1, 5.1, stereo). Choose the size to fit the picture in (keep, 1440p, 1080p), the encoder (hardware HEVC, or AV1 for the smallest files) and the quality; only videos worth doing start ticked. The new file is encoded on the startup disk, checked, copied back and swapped in, and the original goes to the Trash. Subtitles, chapters and HDR10 are kept, and audio is copied unless you ask for lossless tracks (TrueHD, DTS-HD MA, FLAC) to be shrunk to E-AC-3 or 7.1 folded to 5.1; Atmos and DTS:X are never touched, and Dolby Vision is left alone, since the new file would lose it; its row says so. The encode runs at low priority, so the Mac stays quick. Once it starts, the sheet lists only the videos you chose, each with its own progress bar, under the whole job's progress. Each finished file says how much it saved and how long it took, the time left is corrected after every file by how long they really take, and the estimates learn from those times, and Run in Background keeps the table as it was, for View › Show Re-encode (or Show Videos in the activity popover) to bring back. The encode goes on when Seer is quit or its window closed, in a process of its own; open Seer again and it shows the re-encode where it is, or how it went once it has finished. That process is also a login item, so a re-encode cut short by a crash or by logging out carries on by itself, and files waiting for a disk are encoded when it is plugged back in, with Seer open or not. The queue survives a crash or an unplugged disk, and can be paused. A file renamed or moved while it waits, in Seer or in Finder, is followed to its new name
- **Background jobs** — Copies, moves, stream removal and name fixes all run in the background with their progress in the status bar; open it (or View › Show Activity) for each file's progress, any errors and a Stop button, and keep browsing while they run. Rewrites take turns on the disk, and quitting while a job runs asks first, so no file is left half-written (a re-encode isn't asked about: it goes on without Seer). Seer logs jobs, quits and crashes to `~/Library/Logs/Seer/Seer.log`
- **Name suggestions** — Clean `Title (Year)` and `Show (Year) - S01E02 - Episode Title` names, worked out offline from the file name, with optional suggestions from Anthropic, OpenAI or OpenRouter using your own API key (stored in the Keychain; only text is sent)
- **File operations** — Copy, move, rename, new folder, Reveal in Finder, Move to Trash; a folder on the same APFS disk is cloned in one call, and copies to another disk run several files at once, faster than `cp` and `ditto` in every case measured
- **Cache** — Analysis results persist in SQLite, keyed by a file fingerprint, so a file that changes is analysed again
- **Lenses** — A bar above the list switches the same folder between Files, Names, Streams and Re-encode. Each tool opens in place of the list instead of over the window, the sidebar stays, and a number beside each says how many videos here it would change.
- **Tools menu** — One button in the titlebar names every tool with its shortcut: Rename Files, Clean Up, Re-encode, Analyse Bit Rate, Activity, Settings and the guide. Every row's right-click menu ends with Clean Up and Re-encode for its folder, or for the folder you right-clicked
- **Suggestions** — With nothing selected, the inspector says what the tools would change in the folder ("2 file names could be tidier", "4 videos could be smaller"), each with the button that opens the tool. Settings turns them off
- **Settings** (⌘,) — Light, dark or the system's appearance, and suggestions on or off, applied at once
- **Seer Guide** (Help menu) — What each tool does, where it is and its shortcut; shown as a welcome the first time Seer opens
- **Restored window state**

### Not ported yet

Filters and search, folders from selection, tag editing, and bit rate export.

### Planned

- **Metadata editing** — EXIF, ID3 and Matroska tags
- **Re-encoding** — Transcoding with presets and hardware acceleration
- **File organisation** — Naming templates and automatic organisation rules

## Getting Started

### Prerequisites

- macOS 13 or later
- [Rust](https://rustup.rs/)
- FFmpeg libraries and pkg-config: `brew install ffmpeg pkgconf`

### Development

```bash
make run                      # run the app; `cargo run -p seer -- <folder>` opens a folder
make test                     # core tests (probe, bitrate, stream removal, cache)
make app                      # build target/release/Seer.app
```

Force an appearance with `SEER_APPEARANCE=light` or `SEER_APPEARANCE=dark`.

### Linting & Formatting

```bash
cargo clippy --workspace --all-targets
cargo fmt --all
```

## Project Structure

| Path | What it is |
|---|---|
| `crates/seer-core` | The engine, with no UI: listing, probing, bit rate analysis, lossless stream removal, naming, copying, previews, cache. Synchronous and unit-tested. |
| `crates/seer` | The GPUI app: sidebar, file list, inspector, Quick Look, background jobs. |
| `site/` | The website: one self-contained page, built by `python3 site/build.py`. |
| `scripts/bundle.sh` | Builds `target/release/Seer.app`. |

## Roadmap

See [ROADMAP.md](./ROADMAP.md) for planned features and development milestones.

## License

MIT
