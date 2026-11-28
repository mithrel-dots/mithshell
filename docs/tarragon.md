# TarraGon frontend

Mithshell includes a native GTK4 frontend for the TarraGon daemon. TarraGon
owns discovery, querying, ranking, plugin lifecycle, and action execution;
Mithshell only presents the protocol data. New result-producing plugins do not
require Mithshell changes.

## Installation

Install a TarraGon version with native UI sessions. The primary install path is:

```sh
mithshell setup tarragon
```

This is a standalone local command -- it never talks to the mithshell
daemon over IPC, so it works even before mithshell has ever been started.
In order:

1. Checks that `git` and a Go toolchain (`go`) are on PATH.
2. Clones TarraGon (or fast-forward pulls an existing checkout) unless a
   `tarragon` binary is already on PATH and `--force` was not passed.
3. Builds it -- `just build` inside the checkout if it has a `justfile`,
   otherwise `go build -o build/tarragon ./cmd/` -- and copies the result to
   `~/.local/bin/tarragon`.
4. Generates a default config with `tarragon config generate` unless
   `~/.config/tarragon/tarragon.{toml,yaml,json}` already exists.
5. Installs and enables `systemd/tarragon.service` from the checkout as
   `~/.config/systemd/user/tarragon.service`, unless `--no-service` was
   passed.

Flags:

```sh
mithshell setup tarragon \
  --repo https://github.com/mithrel-dots/TarraGon.git \
  --src-dir ~/.cache/mithshell/tarragon-src \
  --no-service \
  --force
```

`--repo` and `--src-dir` override the clone URL and local checkout
directory (which otherwise defaults under `$XDG_CACHE_HOME/mithshell`).
`--no-service` skips the systemd unit. `--force` rebuilds and reinstalls
even when a `tarragon` binary is already on PATH; without it, running the
command again is a no-op past the config/service steps.

### Manual install

If you'd rather not use the automated flow, the same steps done by hand:

```sh
git clone --depth 1 https://github.com/mithrel-dots/TarraGon.git
cd TarraGon && just build   # or: go build -o build/tarragon ./cmd/
install -Dm755 build/tarragon ~/.local/bin/tarragon
tarragon config generate    # only if ~/.config/tarragon/tarragon.toml doesn't exist
install -Dm644 systemd/tarragon.service ~/.config/systemd/user/tarragon.service
systemctl --user daemon-reload
systemctl --user enable --now tarragon.service
```

### Connect Mithshell

Mithshell defaults to the daemon's embedded NATS listener at `127.0.0.1:4222`.
Set `nats_tcp = true` at the top level of `tarragon.toml`. TarraGon versions
with optional authentication (starting at `bfc45a4`) accept local connections
without credentials by default. No Mithshell config change is needed. To
restrict access on a shared machine, set the same nonempty `TARRAGON_NATS_TOKEN`
in the environments of both processes.

Restart TarraGon after changing listener settings; a plugin reload does not
rebind the listener. Restart Mithshell after changing its environment. If the
daemon uses a different `nats_port`, set `TARRAGON_NATS_PORT` to that port for
Mithshell. Connection and authentication failures appear as an offline state;
Mithshell retries the selected transport every second.

Open `mithshell search --monitor focused` or use the dashboard's search button.
The example Hyprland binding in `contrib/hyprland.conf` uses `SUPER+SPACE`.

**Unix compatibility:** Set `MITHSHELL_TARRAGON_TRANSPORT=unix` in Mithshell's
environment and enable `run_ipc` in TarraGon. This uses NDJSON and does not
require a token. `TARRAGON_UI_SOCKET` overrides the path only in this mode.
Mithshell resolves the socket path once, in this order:

1. `TARRAGON_UI_SOCKET`, used verbatim, when set and non-empty.
2. `$XDG_RUNTIME_DIR/tarragon/ui.sock`, when `XDG_RUNTIME_DIR` is set and
   non-empty (the common case on any systemd or elogind session).
3. `/tmp/tarragon-{euid}/ui.sock`, the effective UID as a decimal string,
   when neither of the above is available.

## Launcher geometry

The launcher has a base size of `820x620`, scaled with the rest of the island.
It opens in an independent top-layer window, but its internal surface retains
the island's original transition: width, height, vertical position, and content
opacity animate from the current island geometry. The independent surface is
stacked behind the island, hiding its origin beneath the persistent pill until
it expands away. The island remains free to display notifications while search
stays open. The launcher starts 20% down the monitor, clamped so the complete
surface leaves clearance for its lower shadow.

## Search and result state

Queries are throttled on the leading edge over a 16 ms window: the first
keystroke after an idle period is dispatched immediately, and only a burst
faster than the window (held keys repeating, or a very fast typist) is
coalesced into its final keystroke. Empty root input is handled locally; scoped
views send literal text, including empty text. Each update replaces that query's
complete list, even after the first round finishes. Monitors and nested views
have independent query IDs. Editing or closing a view sends `end` for its ID,
including when its acknowledgement arrives after close. Live feeds use ordinary
daemon history, without a `watch:true` reservation.

Use **↑/↓** to select results and **Alt+↑/↓** to recall older/newer search
queries. Recall refreshes results and leaves the query editable with the cursor
at the end. Moving past the newest query restores the draft you were typing;
history stops at the oldest query without wrapping. Editing a recalled query
starts a new draft.

Each monitor's launcher keeps up to 100 distinct queries in memory for its
lifetime. The final nonempty query is recorded when an action is launched or
the launcher closes (including switching to dashboard/weather). Repeated queries
move to the newest position; intermediate keystrokes are not recorded.

The header reports:

- aggregate result count;
- completed and total targeted plugin counts;
- pending and failed plugin counts;
- maximum reported plugin latency after completion.

All normalized results are displayed in TarraGon's order. Each row can show:

- icon;
- label or result ID fallback;
- description;
- category or plugin fallback.

Up and Down change selection, Enter runs the selected result's default action,
Escape goes back from a nested view or closes the root launcher. Alt+Left goes
back without closing the root. Pointer selection is supported. Scrolling
the result pane does not move the outer island viewport.

## Preview and metadata

The right pane follows the selected result. File metadata is displayed above
the preview, followed by TarraGon ranking metadata and then the preview itself.
It displays every normalized field that is useful to a frontend:

- label and description;
- plugin and category;
- blended score and frecency score;
- `preview_path`;
- all advertised actions.

All preview loading runs on a dedicated worker. Selection changes carry a
generation number, so a slow result from an older selection cannot replace the
current preview.

### Text and source

Regular UTF-8 text files are shown in a read-only monospace `GtkTextView`
inside a two-axis `GtkScrolledWindow`. Long files and long lines can therefore
be scrolled vertically and horizontally without moving the outer island.

Mithshell uses Tree-sitter highlight queries for:

- Rust;
- C and C++;
- Go;
- Python;
- JavaScript, JSX, TypeScript, and TSX;
- Bash and shell scripts;
- JSON;
- TOML;
- YAML;
- HTML;
- CSS;
- Markdown.

Language detection uses filename, extension, and Python/shell shebangs, with a
plain-text fallback. Metadata includes language, encoding, file size, filename,
and line count. Preview input is bounded to 512 KiB and 5,000 lines; larger
files clearly report truncation. Tree-sitter byte ranges are converted to GTK
character offsets before tags are applied, including for multibyte UTF-8 text.

### Images

PNG, JPEG, WebP, GIF, BMP, TIFF, SVG, and AVIF paths are displayed in a
contained `GtkPicture`. Image headers provide format and resolution without
decoding the complete image on GTK's main thread. Metadata also includes file
size and filename.

### Video

MP4, Matroska, WebM, MOV, AVI, M4V, WMV, FLV, MPEG, and MPG paths use
`ffprobe` for metadata and `ffmpegthumbnailer` for a frame around 10% into the
video. Available metadata includes resolution, codec, pixel format, frame rate,
frame count, duration, bit rate, file size, and filename.

Thumbnail processes have a five-second timeout and are never launched through
a shell. Generated PNGs are cached at
`$XDG_CACHE_HOME/mithshell/previews`, normally
`~/.cache/mithshell/previews`. Cache keys include canonical path, file size,
and modification time, so changed videos automatically receive new thumbnails.
Mithshell limits finished thumbnails to 32 MiB and evicts the oldest first.

Unsupported binary files retain their metadata and result icon. Preview paths
are canonicalized and must resolve to regular files. TarraGon provides no MIME
type, preview bytes, renderer hint, or preview URL, so classification is local
and intentionally conservative.

## Actions

Right-click a row or press Shift+Enter for its alternatives. Enter runs the
producer's default (or its first non-secondary action). A secondary offer is
always an explicit menu choice, even when it is the only action.

Mithshell sends the exact query ID, plugin, result ID, and action name back to
TarraGon, including the opaque `offer_id` when present. Each select requests
progress. Mithshell matches the receipt by `request_id`, then routes progress
and completion by `action_id`. A successful normal selection closes its invoking view;
`keep_open` actions and failures remain open and display the daemon or plugin
message. The five-second deadline applies to the receipt, not playback. After a
receipt the daemon owns the completion deadline. Losing the connection leaves
the outcome unknown. Mithshell never
replays the selection: the backend may already have carried it out.

Result actions may provide a `type` field:

- Untyped actions perform a normal selection and close the launcher after success.
- `keep_open` performs a normal selection but leaves the launcher open after success.
- `query_replace` replaces the search query and leaves the launcher open without
  sending a selection request.
- `open` pushes the current view and queries the destination plugin with its
  text and optional context. Back restores the parent list and selected row
  without replaying the query. A successful select may also request Open or Back.

The immediate `{"type":"ok"}` response means only that TarraGon accepted the
request; Mithshell waits for `select_response` before reporting success.

## Plugin inventory

The `PLUGINS` toggle requests TarraGon status and lists every discovered
plugin. The summary includes discovered, enabled, connected, and on-call
counts. Each row displays all status metadata exposed by TarraGon:

- name, description, icon, and source;
- enabled state;
- lifecycle (`daemon`, `on_demand_persistent`, or `on_call`);
- transport connection state;
- prefix and whether it is required;
- general-suggestion eligibility;
- capabilities.

When a query exists, inventory rows additionally show aggregate state:

- `pending`;
- `done`, result count, and elapsed milliseconds;
- `empty` and elapsed milliseconds;
- `error` and the plugin error message.

An enabled `on_call` plugin is shown as available even though it is normally not
connected between invocations. An enabled, disconnected
`on_demand_persistent` plugin is shown as idle because TarraGon starts it on a
matching query.

## Reload and lifecycle

The refresh button sends TarraGon's `reload` request. Mithshell displays the
reload response and requests fresh status after success. Reload behavior is
defined by TarraGon: it discovers new plugins, reapplies supported overrides,
and starts or stops affected daemon plugins. It does not necessarily reread
all metadata for already discovered plugins.

After a disconnect, server `close`, or NATS slow-consumer error, Mithshell
opens a fresh session for the remaining views. It resubmits root searches and
scoped views opened by their own plugin. A cross-plugin destination waits for
the user's next edit. Selections and reloads are never replayed.

## Protocol implementation

The worker sends one empty request to `tarragon.ui.open`, subscribes to the
returned session's `.out` subject and flushes before publishing to `.in`.
Each query, selection and control is one JSON publish. The worker continues
receiving and decoding while GTK renders. It sends an empty publish after
30 idle seconds and the raw bytes `close` on shutdown. The Unix adapter uses
one persistent socket, newline-delimited JSON and a best-effort `detach` at
shutdown.

Supported requests:

- `query`
- `end`
- `select`
- `status`
- `reload`
- `detach` (Unix)

Supported responses:

- `ack`
- `update`
- `status`
- `reload_response`
- `select_response`
- `action_progress`
- protocol `error` messages
- receipt `ok` messages

TarraGon's Go `update.payload` field is a `[]byte`, so its actual JSON wire
value is a base64 string containing the aggregate JSON. Mithshell decodes that
string before deserializing query, plugin, result, score, preview, and action
state.

## Known backend limits

These constraints come from TarraGon's current UI protocol:

- Persistent plugins can remain pending indefinitely; TarraGon has no normal
  response timeout for them.
- Preview paths have no MIME or trust metadata; Mithshell applies local type,
  regular-file, size, and process-time limits.
- Status has no process ID, health history, version, or last-seen timestamp.
- Aggregate updates are broadcasts and complete snapshots, not deltas.
- Superseded stream queries may never receive a final snapshot. There is no
  aggregate history/fetch API.
- `reload` is available, but plugin installation and configuration remain
  TarraGon CLI responsibilities.

Wallpaper changing, clipboard history, and future providers will use the same
result, preview, state, and action UI when their TarraGon plugins are installed.
