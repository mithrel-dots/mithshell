# GPUI source provenance

The root `[patch.crates-io]` selects these two crates for all callers. The
archives are [GPUI Archipelago](https://github.com/gpui-archipelago/gpui-unofficial)
releases derived from [Zed v1.30.2](https://github.com/zed-industries/zed/commit/610ea4b8de1c6e887f03563f067278002f41256e).

| crates.io source archive | SHA-256 (verified against the original `Cargo.lock`) |
| --- | --- |
| [gpui-unofficial-1.30.2.crate](https://static.crates.io/crates/gpui-unofficial/gpui-unofficial-1.30.2.crate) | `8c8eef86aeef28265effefc014397be6c27f96ad8d9e881f092aef6c6c3b0a7a` |
| [gpui-linux-gpui-unofficial-1.30.2.crate](https://static.crates.io/crates/gpui-linux-gpui-unofficial/gpui-linux-gpui-unofficial-1.30.2.crate) | `e561fd86bd05087c72b62718ca2f66470ea8fcd878e435e8765ab52abd5333d1` |

Both imports retain the registry `Cargo.toml`, `README.md`, `LICENSE-APACHE`
and the entire `src/` tree, including inline attributions. Core also retains
`build.rs`, `resources/`, `tests/`, and the three library test inputs:
`examples/image/exif-orientation-rotate-180.jpg`, `IBMPlexSans-Regular.ttf`
and `Lilex-Regular.ttf`. The unmodified fonts are under SIL OFL 1.1; their
`license.txt` and `OFL.txt` accompany them. Neither archive includes a `NOTICE`.

All of those files are third-party. The only edit at import is removing core's
`[[example]]` targets. Standalone crate lockfiles, `Cargo.toml.orig`, benches,
standalone docs, example programs and their other media are omitted.

Mithshell's typed lock changes started as a private prototype kept outside
this repository.
`core.patch` and `linux.patch` were applied to their respective libraries;
each modified upstream Rust file carries a change notice. The initial
`session_lock.rs` and `wayland_lock.rs` copies are now maintained in core's
`src/platform/session_lock.rs` and the backend's `src/linux/wayland/client/session_lock.rs`.

Mithshell also uses the primary Wayland connection for output geometry.
The core [gradient painter](gpui-unofficial/src/style/gradient.rs) and its
style/window integration were added in `43d890f` for native, rounded
multi-stop backgrounds; the window keeps a bounded cache of painted textures.

## AccessKit source provenance

The root manifest also patches these two crates for the Unix AT-SPI adapter.
The crates.io archives match the checksums in the original `Cargo.lock`.

| crates.io source archive | SHA-256 |
| --- | --- |
| [accesskit_unix-0.22.1.crate](https://static.crates.io/crates/accesskit_unix/accesskit_unix-0.22.1.crate) | `03e156ed3802e35eefe894ef2671bc6c889303d8a7e110b5e1b48f504b91362f` |
| [accesskit_atspi_common-0.19.1.crate](https://static.crates.io/crates/accesskit_atspi_common/accesskit_atspi_common-0.19.1.crate) | `023da0e5097f46df7092d5280b02efb9bbf8d93298daeced42652463e357d636` |

The imports retain the upstream source and its inline attributions, manifests,
and READMEs. MIT and Apache 2.0 licenses come from [AccessKit revision
`c88605b96d04431f9c3c792464a0f2f253480e94`](https://github.com/AccessKit/accesskit/tree/c88605b96d04431f9c3c792464a0f2f253480e94),
the revision recorded in both archives. `accesskit_atspi_common/LICENSE.chromium`
reproduces the Chromium license for the attributed code in `src/adapter.rs`.

Mithshell carries the Unix accessibility changes from `97f6ef4`: selected
text readback, whole-field `EditableText.SetTextContents`, and focus updates.
The same change updates the existing GPUI core and Wayland adapter in place.
The launcher also opts in to atomic AT-SPI range edits and native Wayland
clipboard operations. The Unix adapter does not expose password text or
publish password text-change events.

## COSMIC Text source provenance

The private lock-field painter uses the vendored [`cosmic-text` 0.19.0](cosmic-text/README.md).
The [registry archive](https://static.crates.io/crates/cosmic-text/cosmic-text-0.19.0.crate)
matches the pre-import `Cargo.lock` SHA-256
`be17b688510d934ce13f48a2beba700e11583e281e0fda99c22bb256a14eda73`;
the upstream revision is `c24886c2471e5606587c46090cd25dbbf209186b`.
The library source and both MIT and Apache 2.0 licenses are included. The
package had no `NOTICE`. Test/bench targets, dev dependencies and sample
assets (including fonts) are not shipped. The private-shaping patch skips
source-text diagnostics and caches only during protected paint; ordinary
shaping keeps its normal behavior. `FontSystem` also caches each face's `wght`
axis range: upstream mapped every installed font file again for each new font
request, which cost about 6 ms per first-seen font on the UI thread.
