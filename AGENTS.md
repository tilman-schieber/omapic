# AGENTS.md — omapic & omapicd

Monorepo for two Rust binaries:
- **`omapic`** (workspace root): fast, keyboard-driven GTK4 image viewer & temporary organizer. Strictly **read-only** on SQLite; all AI metadata writes delegate to `omapicd`.
- **`omapicd`** (`omapicd/`): local AI tagging, EXIF GPS reverse-geocoding, and face-clustering CLI/daemon that owns `~/.local/share/omapic/index.db`.

---

## 1. `omapic` CLI

Every invocation starts an independent window (`NON_UNIQUE`).

```bash
omapic                       # indexed library (newest-first) if index.db exists & CWD has no images; else CWD images
omapic -l, --library         # open the entire indexed SQLite library newest-first
omapic DIR                   # images in DIR
omapic FILE                  # all images in FILE's directory, with FILE selected
omapic FILE1 FILE2 ...       # exact files in given order (useful to show a curated list to the user)
omapic -r DIR                # recursive (skips hidden & symlinked dirs, capped at 20,000 images)
```

### Flags & Environment
- `-l, --library`: open the entire indexed SQLite library newest-first regardless of CWD.
- `-r, --recursive`: include subfolders when opening directories.
- `--db PATH` / `--db=PATH`: override SQLite metadata index (precedence: `--db` → `$OMAPIC_DB` → `$XDG_DATA_HOME/omapic/index.db` → `~/.local/share/omapic/index.db`).
- `--print` / `--print0`: on quit, print currently shown image paths (newline- or NUL-separated, in display order) and skip the unsaved-session quit confirmation.
- `OMAPIC_SCRIPT` *(debug builds only)*: space-separated UI smoke-test steps run 400 ms apart (`Right`, `alt+1`, `shift+Right`, `ctrl+k`, `text:foo_bar`, `type:foo`, `drop:/path`, `snap:/tmp/out.png`). `OMAPIC_SCRIPT_START` sets initial delay in ms (default `2500`).

### Launching `omapic` for the user
To visually show a set of files to the user, spawn `omapic <file1> <file2> ...` detached/in background (do not block on it).

---

## 2. `omapicd` CLI

### Global Flags & Environment
- `--db PATH`: SQLite DB override (default `$OMAPIC_DB` or `~/.local/share/omapic/index.db`).
- `--models-dir PATH`: ONNX models dir (default `~/.local/share/omapic/models`).
- `$OMAPICD_BACKEND`: default Stage 2 backend (`ollama` or `claude`; default `ollama`).
- `$OMAPICD_MODEL`: default Ollama VLM model (`qwen3-vl:8b-instruct`). The Claude backend defaults to `claude-haiku-5-5` (override with `--model`).
- `$ANTHROPIC_API_KEY`: required for `--backend claude`.
- `$OLLAMA_HOST`: default Ollama URL (`http://127.0.0.1:11434`).

### Indexing & Maintenance
```bash
omapicd models pull                          # download SCRFD, ArcFace, SigLIP 2 ONNX models
omapicd status                               # counts: images (stage 1 / stage 2), faces, people, tags, locations, rejections
omapicd backfill-location                    # extract EXIF GPS & offline reverse-geocode for already-indexed rows
omapicd backfill-date                        # extract EXIF/filename capture dates (`taken_at`) for already-indexed rows
omapicd prune [PATH...]                      # delete given paths (or all missing files) from index.db

omapicd scan [OPTIONS] <DIR_OR_FILE>...      # one-shot index (resumable; skips already-indexed mtime+size)
  --fast                                     # Stage 1 only (SCRFD + ArcFace + SigLIP 2 + EXIF GPS), skip Stage 2 VLM
  --retag-vlm                                # re-run Stage 2 VLM even on already-captioned images
  --cpu                                      # disable CUDA for ONNX Runtime
  --prune                                    # delete DB rows whose files no longer exist on disk
  --backend ollama|claude                    # Stage 2 backend (claude = Anthropic API, needs $ANTHROPIC_API_KEY)
  --jobs <N>                                 # parallel Stage 2 requests (default 1 ollama, 8 claude)
  --model <NAME>                             # override VLM model
  --ollama-url <URL>                         # override Ollama endpoint

# assign-face / reject-face / not-a-face-id / reassign also swap the old person's display name in the caption
# (whole word, e.g. "Jonas laughing" → "Leonel laughing"); without a new name they report "caption still mentions …".
omapicd maps pull [--force]                  # Natural Earth base map → ~/.local/share/omapic/maps (*.rings, places.tsv)
omapicd rules apply [--jobs N]               # re-apply ~/.config/omapic/tag-rules.toml to all images (source='rule')
omapicd rules check <PATH>...                # show make/model/lens, colorfulness and matching rule tags
omapicd rules path                           # print (and create if missing) the rule file location

omapicd caption set <PATH> <TEXT>            # hand-edit a caption (omapic `e`); sets caption_edited=1 so Stage 2 keeps it
omapicd caption reset <PATH>...              # clear caption_edited so the next `scan --retag-vlm` regenerates it

omapicd watch [--fast] [--cpu] [--backend ...] [--model ...] [--ollama-url ...] <DIR>...
                                             # continuous inotify watcher
```

**Two-stage pipeline notes:**
- **Stage 1 (`--fast`)**: SCRFD face detection + 5-point alignment + ArcFace 512-dim recognition/clustering (`MIN_CLUSTER_SIZE = 3`) + 125-concept SigLIP 2 zero-shot tagging + offline EXIF GPS reverse-geocoding.
- **Stage 2 (Ollama or Claude VLM)**: short caption (≤ 15 words) + 2–5 single-word tags (multi-word/hyphenated tags are dropped), enriched with capture time (EXIF/filename, incl. time of day so light is described correctly), GPS location, and already-named people (with left/center/right hints when ≤ 8 faces). The prompt forbids head counts, listing people, and repeating date/season/place names (those are indexed separately); names are used only for a clearly identified person doing something, and famous visible landmarks are named. Stage 1 ONNX sessions are automatically skipped if only Stage 2 is pending, and dropped before Stage 2 starts so ONNX and Ollama do not compete for RAM/VRAM.
- **Map view** (`src/ui/map.rs`, key `g`): a `gtk::Stack` swaps the grid for a cairo `DrawingArea`. Base map = Natural Earth rings converted by `omapicd maps pull` (`omapicd/src/maps.rs`, format `OMRINGS1`: u32 count, per ring u32 n + f32 bbox + f32 lon/lat pairs; 50m layers zoomed out, 10m above `DETAIL_SCALE`). Photos come from `Session::ids_matching(filter.without_geo())` and `ImageMeta::coords` (images.lat/lon); picking writes a `near:`/`area:` word (`query::GeoArea`, 1e-5° integers so `Atom` stays `Eq`) via `Query::with_geo`. OSM detail zoom is planned, not built.
- **Rule tags** (`omapicd/src/rules.rs`, defaults in `omapicd/src/default_tag_rules.toml`): `[[rule]]` entries with `tags` plus case-insensitive regex conditions on EXIF `make`/`model`/`lens` and the full `path`, and `bw = true` (Hasler–Süsstrunk colorfulness < 2.0, stored in `images.colorfulness`). Applied in Stage 1 for new photos; stored with `source = 'rule'` so Stage 2 never deletes them (VLM upserts keep `source = 'rule'` on conflict). Tag rejections are respected.
- **Run long scans in an isolated systemd user unit**, never inside the user's terminal session cgroup (prevents `systemd-oomd` from killing the terminal):
  ```bash
  systemd-run --user --unit=omapicd-scan --property=Nice=10 \
    omapicd scan --fast /path/to/dir
  ```

### People & False-Positive Management
Always use `omapicd people` / `omapicd tags` instead of hand-editing SQLite — these commands maintain permanent rejection tables and immediately recompute person centroids.

```bash
omapicd people list                          # list all named people & unnamed person_NN clusters with photo counts
omapicd people rename <OLD> <NEW>            # rename cluster, or merge into <NEW> if <NEW> already exists
omapicd people ignore <PERSON> [--undo]      # hide stranger/background cluster from matching & autocomplete
omapicd people prune [--min-photos 3]        # remove unnamed person_NN clusters below threshold
omapicd people recluster [--full]            # re-match faces; --full rebuilds all unlocked unnamed clusters

# Path-based batch fixes (used by omapic's `Ctrl+K` palette):
omapicd people reject <PERSON> <PATH>...     # permanently reject <PERSON> on these files
omapicd people reassign [--from <OLD>] <TO> <PATH>...
                                             # lock face to <TO> (and permanently reject <OLD>)
omapicd people not-a-face [--person <P>] <PATH>...
                                             # permanently suppress non-face detections (statues, posters, paintings)

# Single-detection fixes by image_faces.id (used by omapic's clickable `b` face boxes):
omapicd people assign-face <FACE_ID> <TO>
omapicd people reject-face <FACE_ID>
omapicd people not-a-face-id <FACE_ID>

# AI tag rejection:
omapicd tags reject <TAG> <PATH>...          # permanently hide <TAG> on these files
```

Names are normalized to lowercase with leading `@`/`#` stripped; use underscores for disambiguation (e.g. `alex_work`) so tokens work unquoted in `omapic` filters.

---

## 3. SQLite Index Contract (`index.db`)

- Path: `~/.local/share/omapic/index.db` (WAL mode).
- `omapic` opens it strictly **read-only**, watches for live changes, and ignores tags/faces with `confidence < 0.5`.
- Core tables:
  - `images(id, path, mtime, size, caption, lat, lon, location, indexed_at, stage1_at, stage2_at)`
  - `tags(id, name)` / `image_tags(image_id, tag_id, confidence, source)` / `tag_rejections(image_id, tag_id)`
  - `people(id, name, centroid, ignored)` / `image_faces(id, image_id, person_id, x, y, w, h, confidence, embedding, locked, not_a_face)` / `face_rejections(face_id, person_id)`
- Agents may run read-only `sqlite3` queries against `index.db` for inspection/search; use `omapicd` subcommands for any mutation.

---

## 4. Architecture & Codebase Map

| Path | Role |
|---|---|
| `src/model.rs` | Pure session state (bins `1–9`/`0`, marks, manual/natural order, undo/redo, active filter); no GTK |
| `src/query.rs` | Boolean filter parser (`@person`, `#tag`, `loc:`, `d:`, `faces:`, `tagged`/`untagged`, AND/OR/NOT) & completion |
| `src/meta.rs` | Read-only SQLite reader, facet aggregation, whole-library search, live DB watcher |
| `src/fsops.rs` | Only module in `omapic` that modifies user files (plan → check → execute; lossless JPEG EXIF rotation) |
| `src/cli.rs` | CLI resolution, natural sort, directory listing & counts |
| `src/ui/` | GTK4 window (`mod.rs`), grid (`grid.rs`), preview & 2-up compare (`preview.rs`), floating palette (`palette.rs`), commands (`commands.rs`), face-crop naming overlay (`people.rs`) |
| `docs/index.html` | Minimal offline workflow manual (opened via `Ctrl+K` → *Open full manual (browser)*) |
| `omapicd/src/` | `pipeline.rs`, `faces.rs`, `cluster.rs`, `siglip.rs`, `vlm.rs`, `geo.rs`, `db.rs`, `models.rs` |

### Key Invariants
1. **Never write to SQLite from `omapic`**: all metadata mutations shell out to `omapicd`.
2. **Never touch user files silently**: every file op in `omapic` goes through `fsops::plan` → collision check → single-key confirmation (`y`/`n`).
3. **Keep UI & docs minimal and workflow-focused**: avoid cluttering the main window or turning docs into a flag glossary.

---

## 5. Build, Test & Install

```bash
cargo test --workspace --offline
cargo build --release -p omapic --offline
cargo build --release -p omapicd --offline

# Install binaries (~/.local/bin symlinks to ~/.cargo/bin on this machine):
install -m 755 target/release/omapic ~/.cargo/bin/omapic
install -m 755 target/release/omapicd ~/.cargo/bin/omapicd

# Install offline manual (resolved by `Ctrl+K` → Open full manual):
install -Dm644 docs/index.html docs/screenshot.png -t ~/.local/share/omapic/docs/
```

Desktop entry (`data/org.omapic.Omapic.desktop`), icon (`data/org.omapic.Omapic.svg`), and Arch package recipe live in `data/` and `pkg/PKGBUILD`.
