//! The widgets themselves: clock, media, lyrics, GitHub, disks and notes.

pub(super) const DEFAULT_CSS: &str = r#"
.desktop-widgets {
    font-family: "Noto Sans", "Adwaita Sans", "Inter", sans-serif;
    color: @ms_on_surface;
}
.desktop-widgets .desktop-heading {
    color: @ms_primary;
    font-weight: 700;
    border-color: alpha(@ms_primary, 0.35);
}
.desktop-widgets .desktop-clock { color: alpha(@ms_primary, 0.88); font-weight: 900; }
.desktop-widgets .desktop-date { color: alpha(@ms_primary, 0.88); font-weight: 600; }
.desktop-widgets .desktop-accent { color: @ms_primary; font-weight: 700; }
.desktop-widgets .desktop-muted { color: @ms_on_surface_variant; }
.desktop-widgets .desktop-meter { background: alpha(@ms_on_surface, 0.16); }
.desktop-widgets .desktop-meter .desktop-meter-fill { background: @ms_primary; }
.desktop-widgets .desktop-control { color: @ms_on_surface; }
.desktop-widgets .desktop-control:hover { background: alpha(@ms_primary, 0.22); }
.desktop-widgets .desktop-control:disabled { opacity: 0.4; }
.desktop-widgets .desktop-art { background: alpha(@ms_primary, 0.22); color: @ms_primary; }
.desktop-widgets .desktop-lyric { color: @ms_on_surface_variant; }
.desktop-widgets .desktop-lyric-active { color: @ms_primary; font-weight: 700; }
"#;
