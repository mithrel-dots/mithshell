//! Synchronize workspace subsurfaces with the wallpaper and row decorations.
use super::*;
use wayland_client::protocol::{
    wl_callback, wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface,
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

delegate_noop!(State: ignore WlSubcompositor);
delegate_noop!(State: ignore WlSubsurface);
delegate_noop!(State: ignore WpViewporter);
delegate_noop!(State: ignore WpViewport);
impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        s: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &Q,
    ) {
        s.tick = true;
    }
}

fn overview_scale((w, h): (i32, i32), target: (i32, i32), height: i32, fraction: f64) -> f64 {
    if height > 3 * ROW as i32 {
        // Keep the diagnostic window strip visible below all three rows.
        return (w as f64 / WIDTH as f64).min(h as f64 / height as f64) * 0.96;
    }
    fraction * (w as f64 / target.0 as f64).min(h as f64 / target.1 as f64)
}

struct Axis {
    scale: f64,
    // Visible part of the panel in buffer coordinates.
    source: f64,
    extent: f64,
    // Its position and size in output-local logical coordinates.
    position: i32,
    size: i32,
    current_position: i32,
    current_size: i32,
}

fn axis(screen: i32, panel: i32, center: i32, target: i32, fit: f64, t: f64) -> Axis {
    shifted_axis(screen, panel, center, target, fit, t, 0.)
}

fn shifted_axis(
    screen: i32,
    panel: i32,
    center: i32,
    target: i32,
    fit: f64,
    t: f64,
    offset: f64,
) -> Axis {
    let remaining = 1.0 - t;
    let scale = fit + (screen as f64 / target as f64 - fit) * remaining;
    let midpoint =
        screen as f64 / 2.0 + (center as f64 - panel as f64 / 2.0) * fit * t + offset * scale;
    let start = midpoint - center as f64 * scale;
    let end = start + panel as f64 * scale;
    let source = (-start / scale).max(0.0);
    let limit = ((screen as f64 - start) / scale).min(panel as f64);
    let position = start.max(0.0).round() as i32;
    let current_size = (target as f64 * scale).round() as i32;
    Axis {
        scale,
        source,
        extent: limit - source,
        position,
        size: end.min(screen as f64).round() as i32 - position,
        current_position: (midpoint - current_size as f64 / 2.0).round() as i32,
        current_size,
    }
}

// A layer is rendered on its own output. Translate the entire subsurface
// through the output edge so the compositor never scales a cropped buffer.
fn row_position(axis: &Axis, row: usize, stride: f64) -> i32 {
    axis.current_position + ((row as f64 - 1.) * stride * axis.scale).round() as i32
}

pub(super) fn display(
    globals: &wayland_client::globals::GlobalList,
    queue: &mut Queue,
    s: &mut State,
    shm: &Shm,
    name: &str,
    rows: [Option<Thumbnail>; 3],
    columns: Vec<Option<Thumbnail>>,
) -> Result<()> {
    let current = rows[1].as_ref().context("missing current workspace")?;
    let original = current.original.as_ref().context("missing zoom buffer")?;
    let canvas = compose(&rows, &columns, s.settings.highlight_special);
    let height = (canvas.len() / WIDTH / 4) as i32;
    let (file, overview) = buffer(shm, &queue.handle(), WIDTH as u32, height as u32)?;
    file.write_all_at(&canvas, 0)?;
    let (bg, bg_size) = wallpaper::background(name, shm, &queue.handle())?;
    let scene = Scene {
        bg,
        bg_size,
        overview,
        height,
        original,
        special: current.special,
        target: (current.width as i32, current.height as i32),
    };
    animate(
        globals,
        queue,
        s,
        name,
        scene,
        Duration::from_secs(s.settings.idle_seconds.clamp(1, 600).into()),
        navigation::navigate,
    )?;
    Ok(())
}

struct Scene<'a> {
    bg: wl_buffer::WlBuffer,
    bg_size: (i32, i32),
    overview: wl_buffer::WlBuffer,
    height: i32,
    original: &'a wl_buffer::WlBuffer,
    special: bool,
    target: (i32, i32),
}

fn animate(
    globals: &wayland_client::globals::GlobalList,
    queue: &mut Queue,
    s: &mut State,
    name: &str,
    scene: Scene<'_>,
    hold: Duration,
    mut navigate: impl FnMut(&str, navigation::Arrow) -> Result<Option<navigation::Destination>>,
) -> Result<usize> {
    let Scene {
        bg,
        bg_size,
        overview,
        height,
        original,
        special: mut was_special,
        target,
    } = scene;
    let q = &queue.handle();
    let compositor: WlCompositor = globals.bind(q, 1..=4, ())?;
    let sub: WlSubcompositor = globals.bind(q, 1..=1, ())?;
    let viewporter: WpViewporter = globals.bind(q, 1..=1, ())?;
    let (root, panel) = configure(globals, queue, s, name)?;
    let (w, h) = s.configured.context("missing layer size")?;
    ensure!(w > 0 && h > 0, "invalid output size");

    let background = viewporter.get_viewport(&root, q, ());
    wallpaper::fill(&background, bg_size, (w, h));
    root.attach(Some(&bg), 0, 0);
    root.damage(0, 0, w, h);

    let mut overview = overview;
    let mut original = original.clone();
    let mut height = height;
    let mut frames = 0;
    let mut incoming: Option<(Instant, animation::Timing, f64)> = None;
    let motion = s.motion;
    let mut retained =
        std::collections::HashMap::<String, (WlSurface, WlSubsurface, WpViewport)>::new();
    let mut opening = true;
    let mut column = None;
    let shm: Shm = globals.bind(q, 1..=1, ())?;
    loop {
        let empty = compositor.create_region(q, ());
        #[cfg(test)]
        let alpha = if s.live.active() {
            Some(globals.bind::<tests::Alpha, _, _>(q, 1..=1, ())?)
        } else {
            None
        };
        let child = |buf: &wl_buffer::WlBuffer| {
            let surface = compositor.create_surface(q, ());
            surface.set_input_region(Some(&empty));
            #[cfg(test)]
            if let Some(alpha) = &alpha {
                alpha.get_surface(&surface, q, ()).set_multiplier(0);
            }
            let role = sub.get_subsurface(&surface, &root, q, ());
            let viewport = viewporter.get_viewport(&surface, q, ());
            surface.attach(Some(buf), 0, 0);
            surface.damage(0, 0, i32::MAX, i32::MAX);
            (surface, role, viewport)
        };
        let (base, base_role, base_view) = child(&overview);
        let mut surfaces: [Option<WlSurface>; 3] = Default::default();
        let mut previews = Vec::new();
        let mut rows = s.live.presented();
        let live_rows = !rows.is_empty();
        let mut decorations = [None; 3];
        for row in &rows {
            decorations[row.row] =
                Some(s.settings.highlight_special && row.workspace.starts_with("special:"));
        }
        if rows.is_empty() {
            rows.push(live::Preview {
                row: 1,
                workspace: String::new(),
                buffer: original.clone(),
                ready: true,
            });
        }
        for live::Preview {
            row,
            workspace: key,
            buffer: buf,
            ready,
        } in rows
        {
            let (surface, role, view) = if let Some((surface, role, view)) = retained.remove(&key) {
                if ready {
                    surface.attach(Some(&buf), 0, 0);
                    surface.damage(0, 0, i32::MAX, i32::MAX);
                }
                (surface, role, view)
            } else {
                child(&buf)
            };
            role.place_above(&base);
            surfaces[row] = Some(surface.clone());
            previews.push((key, row, surface, role, view));
        }
        for (_, (surface, role, view)) in retained.drain() {
            view.destroy();
            role.destroy();
            surface.destroy();
        }
        s.live.release_retired();
        empty.destroy();
        let fit = overview_scale((w, h), target, height, s.settings.fraction());
        let strip = height > 3 * ROW as i32;
        let stride =
            (row_top(2, target.1 as usize, strip) - row_top(1, target.1 as usize, strip)) as f64;
        let mut draw = |queue: &mut Queue, s: &mut State, zoom: f64, offset: f64| -> Result<()> {
            let x = axis(w, WIDTH as i32, WIDTH as i32 / 2, target.0, fit, zoom);
            let y = shifted_axis(h, height, 3 * ROW as i32 / 2, target.1, fit, zoom, offset);
            base_view.set_source(x.source, y.source, x.extent, y.extent);
            base_view.set_destination(x.size, y.size);
            base_role.set_position(x.position, y.position);
            base.commit();
            for (_, row, surface, role, view) in &previews {
                // Leave wp_viewport.source unset (the complete buffer).
                view.set_destination(x.current_size, y.current_size);
                role.set_position(x.current_position, row_position(&y, *row, stride));
                surface.commit();
            }
            s.tick = false;
            root.frame(q, ());
            root.commit();
            wait(queue, s, |s| s.tick || s.input.focus_lost)?;
            frames += 1;
            Ok(())
        };

        let start = Instant::now();
        let (shown_zoom, shown_offset) = loop {
            let (zoom, offset, done) = if let Some((since, timing, direction)) = incoming {
                let p = timing.progress(since.elapsed()).max(0.5);
                (1., direction * (1. - p) * stride, p >= 1.)
            } else {
                let p = if opening {
                    motion.open.progress(start.elapsed())
                } else {
                    1.
                };
                (p, 0., p >= 1.)
            };
            draw(queue, s, zoom, offset)?;
            if done || s.input.dismiss {
                break (zoom, offset);
            }
        };
        // The daemon maps its non-keyboard overlay above our committed layer.
        // One connection spans all workspace transitions, including error exits.
        if opening
            && !s.input.dismiss
            && let Some(path) = &s.column_socket
        {
            match crate::ipc::overview_column(path, name) {
                Ok(stream) => column = Some(stream),
                Err(err) => eprintln!(
                    "Overview widgets unavailable ({err:#}). Start a matching Mithshell daemon to enable them."
                ),
            }
        }
        let Some((key, (spaces, current))) = live::stream(
            queue,
            s,
            Some((&root, &surfaces, name)),
            hold,
            &mut navigate,
        )?
        else {
            drop(column.take());
            if !s.input.focus_lost && !motion.close.duration.is_zero() && shown_zoom > 0. {
                let mut images = [None, Some(original), None];
                for preview in s.live.presented() {
                    images[preview.row] = Some(preview.buffer);
                }
                let start = Instant::now();
                loop {
                    // Hyprland 0.57 drops a new viewport size that comes without a buffer.
                    // Captures have ended, so nothing writes into these any more.
                    for (_, row, surface, ..) in &previews {
                        if let Some(image) = &images[*row] {
                            surface.attach(Some(image), 0, 0);
                            surface.damage(0, 0, i32::MAX, i32::MAX);
                        }
                    }
                    let p = motion
                        .close
                        .progress(start.elapsed().div_f64(shown_zoom.max(0.01)));
                    draw(queue, s, shown_zoom * (1. - p), shown_offset * (1. - p))?;
                    if p >= 1. || s.input.focus_lost {
                        break;
                    }
                }
            }
            break;
        };
        // At half a row the two shared workspaces fill the viewport. Switch
        // buffer sets here while the outermost neighbors are fully clipped.
        let direction = match key {
            navigation::Arrow::Up => -1.,
            navigation::Arrow::Down => 1.,
            _ => 0.,
        };
        let timing = if spaces[current].name.starts_with("special:") {
            motion.special_in
        } else if was_special {
            motion.special_out
        } else {
            motion.slide
        };
        if s.input.dismiss {
            break;
        }
        let use_shm = s.live.uses_shm();
        if !s.live.active() {
            s.live.retire_snapshot(original.clone());
        }
        // Prepare only the entering row before motion, never at the crossover.
        start_rows(globals, queue, s, &shm, &spaces, current, use_shm)?;
        let rows = s.live.rows();
        let center = rows[1]
            .as_ref()
            .context("missing center after navigation")?;
        ensure!(
            (center.width as i32, center.height as i32) == target,
            "output changed during navigation"
        );
        was_special = center.special;
        original = center.original.clone().context("missing center buffer")?;
        // The special marker follows its workspace even when all rows stay occupied.
        let next = if live_rows
            && decorations
                == rows.each_ref().map(|r| {
                    r.as_ref()
                        .map(|t| s.settings.highlight_special && t.special)
                }) {
            None
        } else {
            let canvas = compose(&rows, &[], s.settings.highlight_special);
            let (file, next) = buffer(&shm, q, WIDTH as u32, 3 * ROW as u32)?;
            file.write_all_at(&canvas, 0)?;
            Some(next)
        };
        incoming = None;
        if !s.input.dismiss && !strip && direction != 0. && !timing.duration.is_zero() {
            let since = Instant::now();
            loop {
                let p = timing.progress(since.elapsed());
                if p >= 0.5 {
                    break;
                }
                draw(queue, s, 1., -direction * p * stride)?;
                if s.input.dismiss {
                    break;
                }
            }
            incoming = Some((since, timing, direction));
        }
        // The active workspace already changed. Do not swap to a midpoint
        // frame or wait on an occluded output when dismissed mid-slide.
        if s.input.dismiss {
            s.input.finish(name, &mut navigate)?;
            break;
        }
        if let Some(next) = next {
            overview.destroy();
            overview = next;
        }
        height = 3 * ROW as i32;
        for (key, _, surface, role, view) in previews {
            retained.insert(key, (surface, role, view));
        }
        base_view.destroy();
        base_role.destroy();
        base.destroy();
        opening = false;
    }
    panel.destroy();
    root.destroy();
    queue.roundtrip(s)?;
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn center_takes_58_percent_and_both_neighbors_are_visible() {
        for (w, h, tw, th) in [(3840, 2160, 426, 240), (5120, 1440, 640, 180)] {
            let fit = overview_scale((w, h), (tw, th), 792, 0.58);
            let x = axis(w, 704, 352, tw, fit, 1.);
            let y = axis(h, 792, 396, th, fit, 1.);
            for (size, screen) in [(x.current_size, w), (y.current_size, h)] {
                assert!((size as f64 / screen as f64 - 0.58).abs() < 0.002);
            }
            let stride = (row_top(2, th as usize, false) - row_top(1, th as usize, false)) as f64;
            for row in [0, 2] {
                let top = row_position(&y, row, stride);
                let visible = (top + y.current_size).min(h) - top.max(0);
                assert!(visible > h / 6 && visible < h / 5);
            }
        }
    }

    #[test]
    fn slide_translates_full_size_rows_across_both_edges() {
        for (screen, target) in [(2160, 240), (1440, 180)] {
            let fit = 0.58 * screen as f64 / target as f64;
            let stride = (row_top(2, target, false) - row_top(1, target, false)) as f64;
            let at = |step: i32| {
                shifted_axis(
                    screen,
                    792,
                    396,
                    target as i32,
                    fit,
                    1.,
                    stride * step as f64 / 1000.,
                )
            };
            let full = at(0).current_size;
            for step in -500..=500 {
                let axis = at(step);
                assert_eq!(axis.current_size, full);
                for i in 0..2 {
                    assert_eq!(
                        row_position(&axis, i + 1, stride) - row_position(&axis, i, stride),
                        (stride * fit).round() as i32
                    );
                }
            }
            assert!(row_position(&at(0), 0, stride) < 0);
            assert!(row_position(&at(0), 2, stride) + full > screen);
            for i in 0..2 {
                assert!(
                    (row_position(&at(-500), i + 1, stride) - row_position(&at(500), i, stride))
                        .abs()
                        <= 1
                );
            }
        }
    }

    #[test]
    fn fills_output_then_reveals_neighbors() {
        for (screen, panel, center, target) in [
            (3840, 704, 352, 426),
            (5120, 704, 352, 640),
            (2160, 928, 396, 240),
            (1440, 792, 396, 180),
            (720, 928, 396, 240),
        ] {
            let fit = (screen as f64 / panel as f64).min(1.0);
            let start = axis(screen, panel, center, target, fit, 0.0);
            assert_eq!((start.current_position, start.current_size), (0, screen));
            let mut last = screen;
            for frame in 1..=100 {
                let a = axis(screen, panel, center, target, fit, frame as f64 / 100.0);
                assert!(a.size > 0 && a.position >= 0 && a.position + a.size <= screen);
                assert!(a.source >= 0.0 && a.source + a.extent <= panel as f64 + 1e-6);
                assert!(a.current_size <= last && a.current_size > 0);
                last = a.current_size;
            }
            let end = axis(screen, panel, center, target, fit, 1.0);
            assert_eq!(end.current_size, (target as f64 * fit).round() as i32);
            assert!(
                (end.current_position + end.current_size / 2
                    - end.position
                    - (center as f64 * fit).round() as i32)
                    .abs()
                    <= 1
            );
        }
    }
    #[test]
    #[ignore = "uses transparent, input-free Wayland surfaces on a live compositor"]
    fn transparent_zoom() -> Result<()> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let mut s = State::default();
        let q = &queue.handle();
        let shm: Shm = globals.bind(q, 1..=1, ())?;
        let g = globals
            .contents()
            .clone_list()
            .into_iter()
            .find(|g| g.interface == Output::interface().name && g.version >= 4)
            .context("no output")?;
        globals.registry().bind::<Output, _, _>(g.name, 4, q, ());
        queue.roundtrip(&mut s)?;
        let name = s.outputs.first().context("missing output name")?.1.clone();
        // New memfds are zero-filled, so no desktop content is captured or shown.
        let (_, bg) = buffer(&shm, q, 1, 1)?;
        let (_, overview) = buffer(&shm, q, WIDTH as u32, 928)?;
        let (_, original) = buffer(&shm, q, 640, 180)?;
        let frames = animate(
            &globals,
            &mut queue,
            &mut s,
            &name,
            Scene {
                bg,
                bg_size: (1, 1),
                overview,
                height: 928,
                special: false,
                original: &original,
                target: (640, 180),
            },
            Duration::ZERO,
            |_, _| unreachable!(),
        )?;
        eprintln!("{frames} zoom frames");
        assert!(frames > 2);
        Ok(())
    }

    pub(super) use wayland_protocols::wp::alpha_modifier::v1::client::wp_alpha_modifier_v1::WpAlphaModifierV1 as Alpha;
    delegate_noop!(State: ignore Alpha);
    delegate_noop!(State: ignore wayland_protocols::wp::alpha_modifier::v1::client::wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1);
    #[test]
    #[ignore = "requires Hyprland with three empty workspaces and DMA-BUF"]
    fn transparent_live_recycles_buffers() -> Result<()> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let q = &queue.handle();
        let mut s = State::default();
        let shm: Shm = globals.bind(q, 1..=1, ())?;
        let copier: copy::ExtImageCopyCaptureManagerV1 = globals.bind(q, 1..=1, ())?;
        let source: Workspaces = globals.bind(q, 1..=1, ())?;
        let _: manager::ExtWorkspaceManagerV1 = globals.bind(q, 1..=1, ())?;
        let g = globals
            .contents()
            .clone_list()
            .into_iter()
            .find(|g| g.interface == Output::interface().name && g.version >= 4)
            .context("no output")?;
        globals.registry().bind::<Output, _, _>(g.name, 4, q, ());
        queue.roundtrip(&mut s)?;
        let name = s.outputs.first().context("missing output name")?.1.clone();
        let spaces: Vec<Workspace> = query_json("workspaces")?;
        let empty: Vec<_> = spaces
            .iter()
            .filter(|w| w.windows == 0 && w.monitor == name)
            .take(3)
            .collect();
        ensure!(empty.len() == 3, "requires three empty workspaces");
        for (row, w) in empty.iter().enumerate() {
            let (handle, _) = s
                .workspaces
                .iter()
                .find(|(_, n)| *n == w.name)
                .context("missing workspace")?;
            let src = source.create_source(handle, source::CaptureMode::WindowsOnly, q, ());
            s.live.add(row, &w.name, src, &copier, q);
        }
        live::prepare(&globals, &mut queue, &mut s, &shm, false)?;
        let rows = s.live.rows();
        let t = rows[1].as_ref().unwrap();
        let (_, bg) = buffer(&shm, q, 1, 1)?;
        let (_, overview) = buffer(&shm, q, WIDTH as u32, 792)?;
        // Exercise both edge and interior row sets without dispatching to Hyprland.
        use navigation::Arrow;
        let mut index = 1usize;
        let initial = s.live.sessions();
        s.input
            .arrows
            .extend([Arrow::Up, Arrow::Down, Arrow::Down, Arrow::Up]);
        animate(
            &globals,
            &mut queue,
            &mut s,
            &name,
            Scene {
                bg,
                bg_size: (1, 1),
                overview,
                height: 792,
                special: t.special,
                original: t.original.as_ref().unwrap(),
                target: (t.width as i32, t.height as i32),
            },
            Duration::from_millis(650),
            |_, key| {
                index = match key {
                    Arrow::Up => index - 1,
                    Arrow::Down => index + 1,
                    _ => unreachable!(),
                };
                Ok(Some((empty.iter().map(|w| (*w).clone()).collect(), index)))
            },
        )?;
        assert_eq!(index, 1);
        assert!(s.input.arrows.is_empty());
        assert!(s.live.recycled());
        assert!(
            s.live.sessions().contains(&initial[1]),
            "shared center session was replaced"
        );
        Ok(())
    }
}
