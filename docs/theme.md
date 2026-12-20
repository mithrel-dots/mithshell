# Theming

Mithshell reads a subset of CSS itself; there is no GTK CSS engine.

Colours use the [documented palette roles](../config/colors.example.css) and
come from the Material engine, which accepts a colour or a wallpaper.
`theme.engine = "gtk"` reads the `@define-color` roles from
`$XDG_CONFIG_HOME/gtk-4.0/gtk.css` (as written by matugen) and live-reloads
when the file changes, including atomic replacement; a missing or colourless
file falls back to Material with one warning. The reduced-motion
preference follows GSettings, the settings portal and `settings.ini`.

`mithshell reload` replaces the `colors.css` beside the selected config.
`@define-color` overrides affect paint; `theme current` and `palette.json`
still describe the engine result. Rules can target native controls such as
`.compact-pill .compact-clock`, `.workspace-dot.active`,
`progressbar.osd-progress trough`, `.search-result:selected`,
`.search-preview-title` and `.notification-toast.urgency-critical .notification-toast-summary`.
Matching supports type, class, ID and exposed state names, `*`, lists,
descendant and child selectors. User rules take
priority over the shipped sheets. Supported declarations include solid
foreground/background/borders, opacity, font family/weight/style/size,
`-gtk-icon-size`, and pixel padding, radius and minimum dimensions. Text
stacks select installed faces; generic families use fontconfig.

A top-level `@import` can name a `file:///` URI beneath the config directory.
Relative imports work inside such a file, not directly in the entry sheet.
Imports cannot cross a symlink or mount, use the network, or recurse without
limit. `linear-gradient()` supports directions and angles, up to 64 stops,
pixel or percentage positions, hard edges and transparent colors.
`box-shadow` supports offset and inset shadows. The [paint check](../scripts/check-css-contract.py)
exercises these on native controls and checks that reload removes stale paint.

The lock card exposes the `.island-surface.lock-card` and its
descendant styling hooks. The backdrop uses the in-memory pre-lock capture
and `[lock]` blur and dim settings, or opaque black when capture is unavailable.
CSS cannot alter the protective full-output surface.

The compact header exposes preceding siblings for `+` and `~` selectors.
For example, `.compact-content > box + label.compact-battery` targets the
battery after the clock box. Top-level `@media (prefers-color-scheme: light)`
matches, even with a dark engine palette, and does not follow the Material
palette mode.

Dashboard workspace buttons support solid `background-color` hover
transitions when animations are enabled. The `transition` shorthand accepts
one duration in `ms` or `s`, `background-color` or `all`, and `linear` or
`ease` (the default). `none` disables the transition. Other properties,
delays, transition lists and custom timing functions are outside this subset.
The pixel check is
[`scripts/check-css-dynamic.py`](../scripts/check-css-dynamic.py).

Side circles expose `.circle-surface` and `.circle-expanded` as well as
media title, artist, time, progress and transport controls; tray counts and
items; and retained notification rows, badges, and history buttons. For
example, `.circle-surface.circle-expanded .media-circle-title` styles the
title in the open media circle. The
[`check-circle-styles.py`](../scripts/check-circle-styles.py) gate checks a
populated media circle, including CSS replacement and removal.
Native circle placement, input regions, and artwork clipping still use the
shared circle geometry. The media progress canvas consumes the matched
foreground color. The circle rim uses the shipped `border-color 150ms ease`
transition and restarts from its current color when reversed. A user rule can
replace the timing or set `transition: none`. Reduced motion suppresses
the tween; `--no-animations` disables shell geometry motion and leaves the CSS
transition enabled. The gate checks the shipped
endpoints and uses a longer user timing to capture intermediate expand,
collapse and reversal colors. CSS reshaping of the artwork clip is outside
this support.

The mounted compact pill uses the shipped 150 ms `ease` border transition
when opening or closing the dashboard. The
[`check-pill-transition.py`](../scripts/check-pill-transition.py) gate also
lengthens the same-duration list to capture intermediate colors and a reversal.
The fill stays constant and the incompatible outset/inset shadow lists switch
immediately. Reduced motion skips the border tween.

On the voice bubble, recording → processing → saved changes the same native
surface's rim over 200 ms. The [separate voice gate](../scripts/check-voice.py)
checks painted intermediate colors with and without shell motion. The bubble does not take input.

On the OSD, launcher detach button and toast close button, `[icons].style = "glyph"`
uses a font that contains the requested codepoint; a missing glyph uses the
corresponding themed image. `"symbolic"` forces the themed image. Target
`label.icon-glyph.osd-icon` with `font-size` or `image.osd-icon` with
`-gtk-icon-size`; both accept `color`. Application-supplied icons keep their
own names and artwork: `.search-result-icon` can resize an app icon in the
launcher without tinting a full-color image.

This subset applies to nodes exposed by each native painter. It is not a
general GTK layout or CSS engine. Arbitrary selectors, nested at-rules,
`!important`, radial and repeating gradients, interpolation color spaces and
general CSS transitions are outside it. The [native theme check](../scripts/test-theme.py)
also covers palette roles, fonts and icon fallback.
