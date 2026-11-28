# Focused artwork: GTK and GPUI

These are native headless Wayland captures of the two measured releases:
GTK `e816bbb` and GPUI `74ba29f`. No poster or album art was added to the
screenshots afterwards.

## Anime launcher: Cowboy Bebop

[GTK: full poster preview](gtk-cowboy-bebop.png) ·
[GPUI: the same focused result](gpui-cowboy-bebop.png)

`@anime search Cowboy Bebop` returned the same four **live** results from the
real anime plugin in each session. The first row, the 26-episode TV series,
is selected. The GTK launcher fits the full 230×320 cover into a **217×301 px**
area on the right without stretching or clipping it. GPUI highlights the
same result but does not render the plugin's preview image.

Both are 868×674 native-resolution `grim` crops, taken at the same position
and scale. The privately launched TarraGon (`96f9db3`) and anime plugin
(`3199478`) used the public AniList catalog, signed out; the disposable cover
cache was prewarmed from the [public cover](https://s4.anilist.co/file/anilistcdn/media/anime/cover/medium/bx1-GCsPm7waJ4kS.png).
No user watchlist, account or playback was accessed. Cover artwork from
[Cowboy Bebop on AniList](https://anilist.co/anime/1/Cowboy-Bebop/);
rights belong to the respective owners.

## Media circle: compact and hover

[![The GTK media circle beside the clock, then expanded on hover](media-circle.png)](media-circle.png)

Both releases received the same private MPRIS metadata: **Night Transit** by
**Luna Vale**, a fictional track with an original record illustration. On
the 4K output, automatic shell scale was 1.45 and `[circles] right = "media"`.
GTK painted a **47×47** circle beside the pill. Hovering expanded it at the
same origin to a **464×197** card with the artwork, track, transport controls
and elapsed time. It is a hover expansion, not a separate click-to-open page.
Clicking Pause changed the private player's playback state.

- Native GTK crops: [compact](gtk-media-compact.png) · [expanded](gtk-media-expanded.png) ·
  [card detail](gtk-media-card.png) · [title tooltip](gtk-media-title-hover.png) ·
  [after pausing](gtk-media-control-hover.png).
- Same source in GPUI: [compact pill](gpui-media-compact.png) ·
  [dashboard media controls](gpui-media-dashboard.png). The track is present,
  but the port does not draw a side circle or album artwork.

Both daemon status responses identified the cover and track. The painted GTK
cover matched the fixture in the compact (42×42) and expanded (126×126)
views. No personal media or desktop was captured; the combined sheet adds
captions outside the native-resolution crops.

## Run the native acceptance gates offline

From the repository root, pass built binaries to the runner:

```sh
python3 -B scripts/check-native-parity.py --gtk "$GTK_BIN" --gate anime --gate media
python3 -B scripts/check-native-parity.py --gpui "$GPUI_BIN"
```

`anime` replays the signed-out plugin's result schema over TarraGon IPC with
two generated 230×320 posters and a row with no cover. It checks the painted
detail pane, changes focus with the keyboard, detaches and verifies the
selected action and editable query. `media` regenerates the Night Transit
sleeve above, checks its pixels and circular clip at both sizes, clicks the
private player's transport twice and moves the circle by reloading config.
`outputs` checks exact-connector reload, automatic hotplug, targeted open and
unplug. Omitting `--gate` runs all three, including after an earlier failure.

Each gate gets a fresh private Weston → Hyprland session and activation-free
bus. The runner verifies socket peers before input or capture, prints one JSON
result per gate and exits nonzero for any failure. It uses the native harness's
`MITHSHELL_TEST_WESTON` and `MITHSHELL_TEST_NESTED_COMPAT` overrides. Captures
stay in memory; no catalog, player, account or Rust build is needed.

[Recorded gate output](native-gates-2026-11-28.jsonl), GTK `e816bbb` and
GPUI `74ba29f`: both artwork gates passed on the frozen GTK release.
Its additional hotplug gate failed: Hyprland advertised `PARITY-2`, but the
shell reported no window and the compositor had no mapped island there.
