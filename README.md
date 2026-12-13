# omapic

A fast, keyboard-driven image viewer and *temporary* organizer for
[Omarchy](https://omarchy.org) / Arch Linux — paired with `omapicd`, an optional
local AI indexing daemon for faces, tags, locations, and captions. Native Rust +
GTK4, themed live from your Omarchy `colors.toml`.

<img src="docs/screenshot.png" alt="omapic: thumbnail grid with bin badges and marks, preview with info line, status line with context hints">

> **Full workflow guide:** open [`docs/index.html`](docs/index.html) in a
> browser (or press `Ctrl+K` → *Open full manual (browser)* inside `omapic`;
> `F1` / `?` shows the 2-column key card).

## The core loop

```
library (Ctrl+L) or folder (Ctrl+O) → cull into bins 1–9 → filter or arrange → act (Ctrl+K)
```

The bottom status bar always reads left-to-right as **`Source › View › Filter`**
(e.g. `library › all 44090 › filter: @alice loc:rio · 142`,
`cluster: @person_42 › 9:4`, or `~/Pictures/2026-04 › 1:18`).

`omapic` is **not** a database-locked DAM. Bins, marks, rotations, and custom
ordering live in memory and vanish when you quit. Disk files are only touched
when you run an explicit command from `Ctrl+K` (or `Ctrl+E`) and confirm it (`y`).

Three ideas carry everything:

- **Bins (`1`–`9`, `0`) & marks (`m`)** — exclusive numbered piles plus one
  independent mark flag. `Shift+Arrows` / `Ctrl+A` select ranges, `Del` moves
  selected image(s) to desktop trash (with `y` confirmation), `Ctrl+Z` /
  `Ctrl+Shift+Z` undo/redo.
- **Views (`Alt+1`…`0`, `Alt+M`, `Alt+U`, `Esc`)** — isolate one bin, your
  marks, or what is still undecided. Reorder any view by hand (`Alt+←`/`Alt+→`
  or drag).
- **Commands (`Ctrl+K`)** — move, copy, link, rename in manual order, export
  resized JPEGs (`Ctrl+E`), make a contact sheet, save lossless JPEG EXIF
  rotations, trash rejects, or run a shell command on exactly what is currently
  shown.

## Everyday workflows

- **Pick the sharpest frame**: `Space`/`Enter` enlarges, `c` pins frame A for
  2-up A/B compare (`Shift+C` re-pins), and `z` zooms to 100% with synchronized
  pan (`Shift+Arrows` or drag) and preserved zoom position across frames.
- **Library-first, folders one key away**: launching `omapic` with no folder
  opens your entire indexed **`library`** newest-first (engineered for 30k–50k+
  photos; `omapic -l` or `Ctrl+L` jumps back to it anytime). `Ctrl+O` opens the
  directory navigator with live image counts and recent folders (`Shift+Enter`
  for subfolders), `[` / `]` step across sibling folders, and `Ctrl+Shift+O`
  (or drag-and-drop) adds images into the active view.
- **Filter & search fast**: `/` or `Ctrl+F` filters live with boolean logic and
  instant facet autocomplete (`Tab` AND, `Shift+Tab` OR):
  `@person #tag #solo #duo loc:rio 22-26 04.26-03.27 january #evening d:"golden hour" -blurry`.
  Click any tag, person, or location chip under the preview to narrow further.
- **Name people & fix face mistakes**: press `p` to rapidly name unnamed face
  clusters from 4 tight face crops — closest ArcFace matches surface right in
  the header (`Tab` + `Enter` merges, empty `Enter` skips, `Ctrl+I` ignores
  strangers, `Ctrl+O` opens a `cluster: @person_XX` session to clean false
  positives before merging). Press `b` on any photo to toggle face boxes and
  click any box to reassign, reject (`Ctrl+X`), or mark not-a-face (`Ctrl+D`).
- **Fix faces by keyboard**: press `f` to step through the selected photo's
  faces left to right (the current box is highlighted). `Enter` assigns the
  typed name and moves on (empty input keeps the face), `→`/`←` skip,
  `Ctrl+X` rejects, `Ctrl+D` marks not-a-face. If the caption names the old
  person, it is rewritten to the new name; the dialog says so beforehand.
- **Fix captions**: press `e` to edit the selected photo's AI caption. Edited
  captions are kept when Stage 2 runs again (`omapicd caption reset PATH…`
  hands them back to the AI).
- **World map**: press `g` to swap the grid for an offline map of the shown
  photos (current filter and bin), drawn in the theme's colours. Drag to pan,
  scroll or `+`/`-` to zoom, `f` to fit. Hover a dot to preview its newest
  photo, click it (or `Shift`-drag a box) to filter to those photos; the
  filter gets a `near:LAT/LON/3km` or `area:S/W/N/E` word you can edit and
  combine like any other. The base map comes from Natural Earth (public
  domain): run `omapicd maps pull` once (~7 MB).
- **Share, shell & pipelines**: `Ctrl+C` copies a web-sized `1600px` image
  (~250 KB) to the clipboard, `Ctrl+Shift+C` copies selected file path(s), and
  `Ctrl+E` exports the shown workspace as resized JPEGs (`Ctrl+K` also offers
  custom clipboard sizes and templated shell commands with `{}`, `{.}`, `{+}`);
  `omapic --print DIR | xargs -d '\n' ...` feeds any view straight into a pipe.

## Background AI indexing (`omapicd`)

`omapic` reads `~/.local/share/omapic/index.db` strictly **read-only** (SQLite
WAL mode, live-reloaded). The companion `omapicd` binary indexes folders locally
in two stages:

1. **Stage 1 (`--fast`, ONNX via `ort` + CUDA/CPU)**: SCRFD face detection,
   ArcFace 512-dim recognition & clustering, SigLIP 2 zero-shot theme tagging,
   and offline reverse geocoding of EXIF GPS coordinates.
2. **Stage 2 (VLM captions)**: a short caption and single-word tags, enriched with
   each photo's capture time, GPS location, and already-named people. Runs on a
   local Ollama model (default `qwen3-vl:8b-instruct`) or, with `--backend claude`,
   on Claude Haiku via the Anthropic API (`$ANTHROPIC_API_KEY`, parallel requests).

3. **Rule tags (no AI)**: fixed tags from EXIF camera data, folder names and a
   pixel colour check: `#bw`, `#fujifilm`, `#iphone`, `#phone`, `#camera`,
   `#analogue`, `#scan`, `#flexaret`, film stocks like `#portra400` or `#hp5`.
   The rules live in an editable file, `~/.config/omapic/tag-rules.toml`
   (created with sensible defaults on first use). New photos get them during
   `scan`/`watch`; after editing the file run `omapicd rules apply`, and
   `omapicd rules check PHOTO…` shows what a photo matches.

```bash
omapicd models pull                     # SCRFD, ArcFace, SigLIP 2 ONNX
ollama pull qwen3-vl:8b-instruct        # optional Stage 2 VLM

omapicd scan --fast ~/Pictures/2026     # 1. faces + tags + locations first
# name clusters in omapic with `p`, prune tiny stranger clusters if desired:
omapicd people prune --min-photos 3
omapicd scan --retag-vlm ~/Pictures/2026 # 2. context-aware captions & tags
# or caption with Claude Haiku (~$0.25 per 1,000 photos):
omapicd scan --retag-vlm --backend claude --jobs 16 ~/Pictures/2026

omapicd watch ~/Pictures                # continuous inotify watcher
omapicd status                          # progress & counts
```

## Install

```bash
sudo pacman -S --needed rust gtk4 libjpeg-turbo sqlite imagemagick wl-clipboard
git clone https://github.com/tilman-schieber/omapic
cd omapic

cargo install --path .                  # → ~/.cargo/bin/omapic
cargo install --path omapicd            # → ~/.cargo/bin/omapicd (optional)

# Desktop entry, icon, and offline workflow manual:
install -Dm644 data/org.omapic.Omapic.desktop -t ~/.local/share/applications/
install -Dm644 data/org.omapic.Omapic.svg -t ~/.local/share/icons/hicolor/scalable/apps/
install -Dm644 docs/index.html docs/screenshot.png -t ~/.local/share/omapic/docs/
```

Or build an Arch package (`cd pkg && makepkg -si`, add `-d` if using
rustup/mise). `imagemagick` is only needed for contact sheets and shell presets;
`wl-clipboard` only keeps yanked paths after quitting.

## Safety & theming

- Every file operation is planned and checked before touching disk — nothing is
  ever overwritten, overlapping renames use safe temporary names with rollback,
  and trash uses the recoverable desktop trash.
- `omapic` never writes to the SQLite index; face/tag edits delegate cleanly to
  `omapicd` and persist permanent rejections so future scans never bring false
  positives back.
- Colours load from `~/.local/state/omarchy/current/theme/colors.toml` with live
  reload and a dark fallback outside Omarchy. Window class: `org.omapic.Omapic`.

## Development

```bash
cargo test --workspace
cargo run -- ~/Pictures
OMAPIC_SCRIPT="Right 1 Right 2 alt+1 snap:/tmp/shot.png" cargo run -- DIR
```

## License

[MIT](LICENSE)
