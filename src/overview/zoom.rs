//! Lay the rows out and animate them. Everything shown is a subsurface of the wallpaper.
use super::{live::Picture, *};
use std::{os::unix::net::UnixStream, sync::mpsc};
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

/// Where a row's own coordinates end up on the output.
#[derive(Clone, Copy, Debug)]
struct Place {
    x: f64,
    y: f64,
    scale: f64,
}

impl Place {
    fn of(self, r: Rect) -> Rect {
        Rect {
            x: self.x + r.x * self.scale,
            y: self.y + r.y * self.scale,
            w: r.w * self.scale,
            h: r.h * self.scale,
        }
    }
}

struct Layout {
    width: f64,
    height: f64,
    /// The size of a workspace.
    fraction: f64,
}

impl Layout {
    fn output(&self) -> (f64, f64) {
        (self.width, self.height)
    }

    /// The width of an outline.
    fn unit(&self) -> f64 {
        self.fraction * (self.width / 640.).max(self.height / 240.)
    }

    /// From one row to the next.
    fn stride(&self) -> f64 {
        self.fraction * self.height * 25. / 24.
    }

    /// The row that is `offset` below the current one.
    fn row(&self, offset: f64) -> Place {
        Place {
            x: self.width * (1. - self.fraction) / 2.,
            y: self.height * (1. - self.fraction) / 2. + offset * self.stride(),
            scale: self.fraction,
        }
    }

    /// Whether any of it shows in a row that is above, below or current.
    fn in_view(&self, r: Rect) -> bool {
        let r = self.row(0.).of(r);
        r.x + r.w > 0. && r.x < self.width
    }

    /// The same row while the current one covers the output as the desktop does.
    fn desktop(&self, offset: f64) -> Place {
        Place {
            x: 0.,
            y: offset * self.height * 25. / 24.,
            scale: 1.,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Part {
    /// The backdrop and outline of a row.
    Plate,
    /// A picture, by its window. Empty for the whole workspace.
    Tile(String),
    /// The outline of a special workspace, above windows that reach beyond it.
    Frame,
    /// Around the selected window.
    Marker,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Look {
    /// A captured picture. Its buffer belongs to [`live::Streams`].
    Live,
    /// The icon of a window without a picture.
    Card,
    Frame {
        width: usize,
        height: usize,
        fill: [u8; 4],
        edge: [u8; 4],
        tabs: bool,
    },
}

struct Layer {
    key: (String, Part),
    surface: WlSurface,
    role: WlSubsurface,
    view: WpViewport,
    content: Option<(Picture, Look)>,
    /// The size its content was last shown at, and how much of that.
    size: Option<((i32, i32), (i32, i32))>,
    shown: Rect,
    from: Rect,
    to: Rect,
    home: Rect,
}

impl Layer {
    fn set(&mut self, picture: Picture, look: Look) {
        self.size = None;
        let old = self.content.replace((picture, look));
        if let Some((old, look)) = old
            && look != Look::Live
        {
            old.buffer.destroy();
        }
    }

    /// Whether it handed its buffer to the compositor.
    fn show(&mut self, r: Rect, (width, height): (f64, f64)) -> bool {
        self.shown = r;
        let Some((
            Picture {
                buffer,
                size: (w, h),
            },
            _,
        )) = &self.content
        else {
            return false;
        };
        let round = |n: f64| n.round() as i32;
        // Not from the far edge: a row that only moves must keep its size.
        let size = (round(r.w).max(1), round(r.h).max(1));
        let (at, part) = cut(
            (round(r.x), round(r.y)),
            size,
            (round(width), round(height)),
        );
        let resized = self.size != Some((size, part));
        if resized {
            let source =
                |n: u32, part: i32, size: i32| f64::from(n) * f64::from(part) / f64::from(size);
            self.view.set_source(
                0.,
                0.,
                source(*w, part.0, size.0),
                source(*h, part.1, size.1),
            );
            self.view.set_destination(part.0, part.1);
            // It also keeps the old size when a new one comes without a buffer.
            self.surface.attach(Some(buffer), 0, 0);
            self.surface.damage(0, 0, i32::MAX, i32::MAX);
            self.size = Some((size, part));
        }
        self.role.set_position(at.0, at.1);
        self.surface.commit();
        resized
    }

    /// Show nothing. Needs [`Stage::commit`].
    fn clear(&mut self) {
        self.surface.attach(None, 0, 0);
        self.surface.commit();
        if let Some((picture, look)) = self.content.take()
            && look != Look::Live
        {
            picture.buffer.destroy();
        }
    }

    fn destroy(mut self) {
        self.clear();
        self.view.destroy();
        self.role.destroy();
        self.surface.destroy();
    }
}

pub(super) struct Stage {
    q: Q,
    compositor: WlCompositor,
    sub: WlSubcompositor,
    viewporter: WpViewporter,
    shm: Shm,
    #[cfg(test)]
    alpha: Option<tests::Alpha>,
    root: WlSurface,
    layout: Layout,
    /// Pixels per logical pixel.
    density: f64,
    layers: Vec<Layer>,
    /// Workspaces that slide out.
    leaving: Vec<Layer>,
    frames: usize,
}

fn lerp(a: Rect, b: Rect, t: f64) -> Rect {
    let mix = |a: f64, b: f64| a + (b - a) * t;
    Rect {
        x: mix(a.x, b.x),
        y: mix(a.y, b.y),
        w: mix(a.w, b.w),
        h: mix(a.h, b.h),
    }
}

/// The part of a surface that is on the output, and where. Hyprland 0.57 squeezes a subsurface
/// that reaches beyond the right or bottom edge. Beyond the other two it cuts it off by itself.
fn cut(at: (i32, i32), size: (i32, i32), output: (i32, i32)) -> ((i32, i32), (i32, i32)) {
    let part = (size.0.min(output.0 - at.0), size.1.min(output.1 - at.1));
    if part.0 < 1 || part.1 < 1 {
        return ((-size.0, -size.1), size);
    }
    (at, part)
}

/// Where an outline of [`outline`] goes.
fn around(r: Rect, unit: f64) -> Rect {
    Rect {
        x: r.x - unit,
        y: r.y - unit,
        w: r.w + 16. * unit,
        h: r.h + 2. * unit,
    }
}

fn paint(shm: &Shm, q: &Q, (w, h): (usize, usize), pixels: &[[u8; 4]]) -> Result<Picture> {
    let size = (w as u32, h as u32);
    let (file, buffer) = buffer(shm, q, size.0, size.1)?;
    file.write_all_at(pixels.as_flattened(), 0)?;
    Ok(Picture { buffer, size })
}

fn tile<'a>(layers: &'a mut [Layer], workspace: &str, window: &str) -> Option<&'a mut Layer> {
    layers.iter_mut().find(|layer| {
        layer.key.0 == workspace && matches!(&layer.key.1, Part::Tile(shown) if shown == window)
    })
}

impl Stage {
    fn layer(&self, key: (String, Part), at: Rect) -> Layer {
        let surface = self.compositor.create_surface(&self.q, ());
        let empty = self.compositor.create_region(&self.q, ());
        surface.set_input_region(Some(&empty));
        empty.destroy();
        #[cfg(test)]
        if let Some(alpha) = &self.alpha {
            alpha.get_surface(&surface, &self.q, ()).set_multiplier(0);
        }
        Layer {
            role: self.sub.get_subsurface(&surface, &self.root, &self.q, ()),
            view: self.viewporter.get_viewport(&surface, &self.q, ()),
            key,
            surface,
            content: None,
            size: None,
            shown: at,
            from: at,
            to: at,
            home: at,
        }
    }

    /// In pixels.
    fn card_size(&self, r: Rect) -> (usize, usize) {
        let scale = self.layout.fraction * self.density;
        let side = |n: f64| (n * scale).round().clamp(8., 2048.) as usize;
        (side(r.w), side(r.h))
    }

    /// Give everything in the rows its place. It gets there from where it is now, and new rows
    /// come from the side that the view moves to.
    fn arrange(&mut self, s: &State, direction: f64) -> Result<()> {
        let mut old = std::mem::take(&mut self.layers);
        let slide = direction * self.layout.stride();
        for (offset, row) in [-1., 0., 1.].into_iter().zip(&s.rows) {
            let Some(row) = row else { continue };
            if !row.scrolls() && s.live.picture(&row.workspace, "").is_none() {
                continue;
            }
            let place = self.layout.row(offset);
            let desktop = self.layout.desktop(offset);
            let unit = self.layout.unit() / place.scale;
            let frame = |r: Rect, fill, edge, tabs| {
                let look = Look::Frame {
                    width: (r.w / unit).round().max(1.) as usize,
                    height: (r.h / unit).round().max(1.) as usize,
                    fill,
                    edge,
                    tabs,
                };
                (around(r, unit), look)
            };
            let special = s.settings.highlight_special && row.special();
            let bounds = Rect {
                x: 0.,
                y: 0.,
                w: self.layout.width,
                h: self.layout.height,
            };
            // Premultiplied BGRA.
            let edge = match (special, offset == 0.) {
                (true, true) => [85, 193, 255, 255],
                (true, false) => [58, 137, 190, 200],
                (false, true) => [143, 128, 71, 152],
                (false, false) => [48, 44, 39, 104],
            };
            let above = special && row.scrolls();
            let (rect, look) = frame(bounds, [17, 14, 12, 105], edge, special && !above);
            let mut parts = vec![(Part::Plate, rect, look, "")];
            parts.extend(row.tiles.iter().map(|tile| {
                let look = match s.live.picture(&row.workspace, &tile.window) {
                    Some(_) => Look::Live,
                    None => Look::Card,
                };
                let part = Part::Tile(tile.window.clone());
                (part, tile.rect, look, tile.class.as_str())
            }));
            if above {
                let (rect, look) = frame(bounds, [0; 4], edge, true);
                parts.push((Part::Frame, rect, look, ""));
            }
            let chosen = row.chosen(s.selected.as_deref());
            let chosen = chosen.filter(|_| offset == 0. && row.choices.len() > 1);
            if let Some(chosen) = chosen {
                let (rect, look) = frame(chosen.rect, [0; 4], [240, 215, 119, 255], false);
                parts.push((Part::Marker, rect, look, ""));
            }
            for (part, rect, look, class) in parts {
                let key = (row.workspace.clone(), part);
                let to = place.of(rect);
                let mut layer = match old.iter().position(|l| l.key == key) {
                    Some(i) => old.swap_remove(i),
                    None => self.layer(
                        key,
                        Rect {
                            y: to.y + slide,
                            ..to
                        },
                    ),
                };
                let now = layer.content.as_ref();
                match (look, &layer.key.1) {
                    (Look::Live, Part::Tile(window)) => {
                        if let Some(picture) = s.live.picture(&row.workspace, window)
                            && now.map(|(now, _)| &now.buffer) != Some(&picture.buffer)
                        {
                            layer.set(picture, look);
                        }
                    }
                    _ if now.is_some_and(|(_, now)| *now == look) => {}
                    // Nobody sees it, or its picture is on its way, see [`Visit`].
                    (Look::Card, _) if offset == 0. || !self.layout.in_view(rect) => {}
                    (
                        Look::Frame {
                            width,
                            height,
                            fill,
                            edge,
                            tabs,
                        },
                        _,
                    ) => {
                        let pixels = outline(width, height, fill, edge, tabs);
                        layer.set(
                            paint(&self.shm, &self.q, (width + 16, height + 2), &pixels)?,
                            look,
                        );
                    }
                    _ => {
                        let size = self.card_size(rect);
                        layer.set(paint(&self.shm, &self.q, size, &card(class, size))?, look);
                    }
                }
                layer.from = layer.shown;
                layer.to = to;
                layer.home = desktop.of(rect);
                self.layers.push(layer);
            }
            // The outline moves with its window.
            if let Some(chosen) = chosen
                && let Some(window) = tile(&mut self.layers, &row.workspace, &chosen.window)
            {
                let from = around(window.from, self.layout.unit());
                self.layers.last_mut().unwrap().from = from;
            }
        }
        for pair in self.layers.windows(2) {
            pair[1].role.place_above(&pair[0].surface);
        }
        for mut layer in old {
            if direction == 0. {
                layer.destroy();
                continue;
            }
            layer.from = layer.shown;
            layer.to.y = layer.shown.y - slide;
            layer.home = Rect {
                y: layer.shown.y - 2. * direction * self.layout.height,
                ..layer.shown
            };
            self.leaving.push(layer);
        }
        Ok(())
    }

    fn draw(&mut self, queue: &mut Queue, s: &mut State, t: f64) -> Result<()> {
        s.live.deliver(|workspace, window, picture| {
            if let Some(layer) = tile(&mut self.layers, workspace, window) {
                layer.set(picture, Look::Live);
            }
            false
        });
        for layer in self.layers.iter_mut().chain(&mut self.leaving) {
            if layer.show(lerp(layer.from, layer.to, t), self.layout.output())
                && let Some((picture, Look::Live)) = &layer.content
            {
                s.live.attached(&picture.buffer);
            }
        }
        s.tick = false;
        self.root.frame(&self.q, ());
        self.root.commit();
        wait(queue, s, |s| s.tick || s.input.focus_lost)?;
        self.frames += 1;
        Ok(())
    }

    /// Animate to where [`Self::arrange`] put everything, and fetch the pictures of `visit`
    /// meanwhile. Returns how far it got before a key that closes the overview, or one that
    /// `glide` lets interrupt it.
    fn play(
        &mut self,
        queue: &mut Queue,
        s: &mut State,
        timing: animation::Timing,
        mut visit: Visit,
        glide: bool,
    ) -> Result<f64> {
        let start = Instant::now();
        let still = self.layers.iter().all(|layer| layer.from == layer.to);
        loop {
            let p = if still {
                1.
            } else {
                timing.progress(start.elapsed())
            };
            self.draw(queue, s, p)?;
            let mut busy = visit.step(queue, s)?;
            while p >= 1. && busy && !s.input.dismiss {
                read_events(queue, s, Instant::now() + Duration::from_millis(10))?;
                busy = visit.step(queue, s)?;
            }
            if p >= 1. || s.input.dismiss || glide && !s.input.arrows.is_empty() {
                return Ok(p);
            }
        }
    }

    /// Show the desktop at its real size again.
    fn close(&mut self, queue: &mut Queue, s: &mut State, timing: animation::Timing) -> Result<()> {
        for layer in self.layers.iter_mut().chain(&mut self.leaving) {
            layer.from = layer.shown;
            layer.to = layer.home;
        }
        let start = Instant::now();
        loop {
            let p = timing.progress(start.elapsed());
            self.draw(queue, s, p)?;
            if p >= 1. || s.input.focus_lost {
                return Ok(());
            }
        }
    }

    /// Remove what slid out of view, and give windows an icon that got no picture.
    fn settle(&mut self, s: &mut State) -> Result<()> {
        self.leaving.drain(..).for_each(Layer::destroy);
        let mut away = vec![];
        for row in s.rows.iter().flatten().filter(|row| row.scrolls()) {
            for rows::Tile {
                window,
                class,
                rect,
                ..
            } in &row.tiles
            {
                let seen = self.layout.in_view(*rect);
                let size = self.card_size(*rect);
                let Some(layer) = tile(&mut self.layers, &row.workspace, window) else {
                    continue;
                };
                if !seen {
                    layer.clear();
                    away.push((row.workspace.clone(), window.clone()));
                } else if layer.content.is_none() {
                    layer.set(
                        paint(&self.shm, &self.q, size, &card(class, size))?,
                        Look::Card,
                    );
                    layer.show(layer.shown, self.layout.output());
                }
            }
        }
        self.commit();
        s.live
            .forget(|workspace, window| away.iter().any(|(w, id)| w == workspace && id == window));
        s.live.release_retired();
        Ok(())
    }

    /// Show a new picture where the last one was. Needs [`Self::commit`].
    pub fn present(&mut self, workspace: &str, window: &str, picture: Picture) -> bool {
        let Some(layer) = tile(&mut self.layers, workspace, window) else {
            return false;
        };
        layer.set(picture, Look::Live);
        layer.show(layer.shown, self.layout.output())
    }

    pub fn commit(&self) {
        self.root.commit();
    }
}

/// A frame one pixel wide around a content of `w` by `h`, in premultiplied BGRA. The 15 columns
/// to the right of it have room for the tabs of a special workspace.
fn outline(w: usize, h: usize, fill: [u8; 4], edge: [u8; 4], tabs: bool) -> Vec<[u8; 4]> {
    let (width, height) = (w + 16, h + 2);
    let mut pixels = vec![[0; 4]; width * height];
    for y in 0..height {
        for x in 0..w + 2 {
            let inside = (1..=w).contains(&x) && (1..=h).contains(&y);
            pixels[y * width + x] = if inside { fill } else { edge };
        }
    }
    if tabs {
        let inset = (h / 12).max(6);
        for cy in [1 + inset, (1 + h).saturating_sub(inset)] {
            let cx = w + 9;
            for y in cy.saturating_sub(6)..=(cy + 6).min(height - 1) {
                for x in cx - 6..=cx + 6 {
                    let d = x.abs_diff(cx) + y.abs_diff(cy);
                    if d <= 6 {
                        pixels[y * width + x] = if d <= 2 { [22, 24, 32, 255] } else { edge };
                    }
                }
            }
        }
    }
    pixels
}

/// The icon of an application on a plain background.
fn card(class: &str, (w, h): (usize, usize)) -> Vec<[u8; 4]> {
    let mut pixels = vec![[40, 34, 30, 255]; w * h];
    let side = (w.min(h) / 3).clamp(1, 512);
    let Some(icon) = crate::rune_shell::icons::application(class, side as i32) else {
        return pixels;
    };
    let (left, top) = (
        (w - icon.width() as usize) / 2,
        (h - icon.height() as usize) / 2,
    );
    for (x, y, color) in icon.enumerate_pixels() {
        let [r, g, b, a] = color.0;
        let below = &mut pixels[(top + y as usize) * w + left + x as usize];
        for (below, color) in below.iter_mut().zip([b, g, r]) {
            let mix = u16::from(color) * u16::from(a) + u16::from(*below) * u16::from(255 - a);
            *below = (mix / 255) as u8;
        }
    }
    pixels
}

/// Ask the daemon for the widgets. They close when the connection does.
fn open_column(path: std::path::PathBuf, monitor: String) -> mpsc::Receiver<UnixStream> {
    let (sender, column) = mpsc::channel();
    std::thread::spawn(move || match crate::ipc::overview_column(&path, &monitor) {
        Ok(stream) => drop(sender.send(stream)),
        Err(err) => eprintln!(
            "Overview widgets unavailable ({err:#}). Start a matching Mithshell daemon to enable them."
        ),
    });
    column
}

/// Fetches the pictures of windows that the current row shows beyond the monitor, while the
/// overview animates. Hyprland only has them for windows that touch the monitor, so this scrolls
/// there behind the overview and back again. The focus stays, because Hyprland gives it to no
/// window while the overview has the keyboard.
struct Visit<'a> {
    globals: &'a wayland_client::globals::GlobalList,
    shm: Shm,
    monitor: &'a Monitor,
    here: &'a navigation::Destination,
    /// The windows to go to.
    next: Vec<String>,
    /// While away: one of the windows, and where it belongs.
    home: Option<(String, f64)>,
    since: Instant,
}

impl<'a> Visit<'a> {
    fn new(
        globals: &'a wayland_client::globals::GlobalList,
        stage: &Stage,
        monitor: &'a Monitor,
        here: &'a navigation::Destination,
        s: &State,
    ) -> Self {
        let row = s.rows[1].as_ref().filter(|row| row.scrolls());
        let missing = |row: &Row| {
            let missing = row
                .choices
                .iter()
                .filter(|c| stage.layout.in_view(c.rect) && !s.live.has(&row.workspace, &c.window));
            missing.map(|c| c.window.clone()).collect()
        };
        Self {
            globals,
            shm: stage.shm.clone(),
            monitor,
            here,
            next: row.map(missing).unwrap_or_default(),
            home: None,
            since: Instant::now(),
        }
    }

    /// Go on if the last pictures are there. Returns whether it has more to do.
    fn step(&mut self, queue: &mut Queue, s: &mut State) -> Result<bool> {
        if s.live.waiting() && self.since.elapsed() < Duration::from_millis(100) {
            return Ok(true);
        }
        while let Some(window) = self.next.pop() {
            if let Err(err) = hold_still(s, self.monitor, self.here) {
                log::warn!("cannot fetch every window's picture: {err:#}");
                self.next.clear();
                break;
            }
            let row = s.rows[1].iter().flat_map(|row| &row.choices);
            let Some(Rect { x, w, .. }) = row.clone().find(|c| c.window == window).map(|c| c.rect)
            else {
                continue;
            };
            // An edge of it on the monitor is enough. Hyprland stops a tape at its start, which
            // this never reaches.
            let edge = if x < 0. { -w } else { self.monitor.size().0 };
            let by = edge - x + if x < 0. { 40. } else { -40. };
            navigation::scroll(&self.monitor.name, by)?;
            self.home.get_or_insert((window, x));
            self.since = Instant::now();
            start_rows(
                self.globals,
                queue,
                s,
                &self.shm,
                self.monitor,
                self.here,
                false,
            )?;
            return Ok(true);
        }
        if self.home.is_some() {
            self.leave()?;
            read_rows(s, self.monitor, self.here)?;
        }
        Ok(false)
    }

    fn leave(&mut self) -> Result<()> {
        let Some((window, x)) = self.home.take() else {
            return Ok(());
        };
        let clients: Vec<Client> = query_json("clients")?;
        let Some(now) = clients.iter().find(|c| c.stable == window) else {
            return Ok(());
        };
        let by = x - self.monitor.place(now).x;
        navigation::scroll(&self.monitor.name, by)
    }
}

impl Drop for Visit<'_> {
    fn drop(&mut self) {
        if let Err(err) = self.leave() {
            log::warn!("cannot scroll back: {err:#}");
        }
    }
}

pub(super) fn display(
    globals: &wayland_client::globals::GlobalList,
    queue: &mut Queue,
    s: &mut State,
    m: &Monitor,
    mut here: navigation::Destination,
    hold: Duration,
    mut navigate: impl FnMut(&str, navigation::Arrow) -> Result<Option<navigation::Destination>>,
) -> Result<usize> {
    let q = queue.handle();
    let shm: Shm = globals.bind(&q, 1..=1, ())?;
    let (background, background_size) = wallpaper::background(&m.name, &shm, &q)?;
    let (root, panel) = configure(globals, queue, s, &m.name)?;
    let (w, h) = s.configured.context("missing layer size")?;
    ensure!(w > 0 && h > 0, "invalid output size");
    let viewporter: WpViewporter = globals.bind(&q, 1..=1, ())?;
    wallpaper::fill(
        &viewporter.get_viewport(&root, &q, ()),
        background_size,
        (w, h),
    );
    root.attach(Some(&background), 0, 0);
    root.damage(0, 0, w, h);
    let mut stage = Stage {
        compositor: globals.bind(&q, 1..=4, ())?,
        sub: globals.bind(&q, 1..=1, ())?,
        viewporter,
        shm,
        #[cfg(test)]
        alpha: Some(globals.bind(&q, 1..=1, ())?),
        root,
        layout: Layout {
            width: w.into(),
            height: h.into(),
            fraction: s.settings.fraction(),
        },
        density: m.scale,
        layers: vec![],
        leaving: vec![],
        frames: 0,
        q,
    };
    let motion = s.motion;
    stage.arrange(s, 0.)?;
    for layer in &mut stage.layers {
        layer.from = layer.home;
    }
    stage.draw(queue, s, motion.open.progress(Duration::ZERO))?;
    // The daemon maps the widgets above our layer, which is on screen now.
    let column = s
        .column_socket
        .clone()
        .map(|path| open_column(path, m.name.clone()));
    let visit = Visit::new(globals, &stage, m, &here, s);
    let opened = stage.play(queue, s, motion.open, visit, false)?;
    if opened >= 1. {
        stage.settle(s)?;
    }

    while let Some(step) = live::stream(queue, s, Some((&mut stage, &m.name)), hold, &mut navigate)?
    {
        let mut direction = 0.;
        let mut timing = motion.slide;
        let glide = matches!(step, live::Step::Selected);
        match step {
            live::Step::Selected => {
                if !m.focused {
                    navigation::focus_monitor(&m.name)?;
                }
                if let Err(err) = hold_still(s, m, &here) {
                    log::warn!("cannot scroll to the selected window: {err:#}");
                }
                let by = s.rows[1].as_ref().map_or(0., |row| {
                    row.shift_to(s.selected.as_deref(), stage.layout.width)
                });
                if by != 0. && !s.still.is_empty() {
                    navigation::scroll(&m.name, by)?;
                    start_rows(globals, queue, s, &stage.shm, m, &here, false)?;
                }
            }
            live::Step::Changed => {
                here = navigation::here(&m.name)?;
                let before = s.rows[1].take();
                start_rows(globals, queue, s, &stage.shm, m, &here, true)?;
                // Hyprland has scrolled to a new window already.
                if let (Some(before), Some(row)) = (before, &s.rows[1]) {
                    let new =
                        |c: &&rows::Choice| before.choices.iter().all(|b| b.window != c.window);
                    if let Some(new) = row.choices.iter().find(new)
                        && before.workspace == row.workspace
                    {
                        s.selected = Some(new.window.clone());
                    }
                }
            }
            live::Step::Moved(to, destination) => {
                here = destination;
                direction = to;
                s.selected = None;
                let left_special = s.rows[1].as_ref().is_some_and(Row::special);
                // Only an entering row needs a first picture before it moves.
                start_rows(globals, queue, s, &stage.shm, m, &here, true)?;
                if s.rows[1].as_ref().is_some_and(Row::special) {
                    timing = motion.special_in;
                } else if left_special {
                    timing = motion.special_out;
                }
            }
        }
        stage.arrange(s, direction)?;
        let visit = Visit::new(globals, &stage, m, &here, s);
        if stage.play(queue, s, timing, visit, glide)? >= 1. {
            stage.settle(s)?;
        }
    }

    drop(column);
    if s.rows[1].is_some() && !s.input.focus_lost {
        // Closing the focused window behind the overview leaves none with the focus.
        let active: serde_json::Value = query_json("activewindow")?;
        let choice = match &s.rows[1] {
            Some(row) if active["address"].is_null() => row.chosen(s.selected.as_deref()),
            _ => s.choice(),
        };
        if let Some(address) = choice.map(|c| c.address.clone()) {
            // Go to the selected window behind the overview, so that it closes to where the
            // window ends up. Hyprland moves the focus only without another keyboard owner.
            s.input.released = true;
            panel.set_keyboard_interactivity(layer::KeyboardInteractivity::None);
            stage.commit();
            queue.roundtrip(s)?;
            navigation::focus(&address)?;
        }
        // An interrupted visit has just scrolled back as well.
        read_rows(s, m, &here)?;
        stage.arrange(s, 0.)?;
        let mut timing = motion.close;
        timing.duration = timing.duration.mul_f64(opened);
        if !timing.duration.is_zero() {
            stage.close(queue, s, timing)?;
        }
    }
    let frames = stage.frames;
    panel.destroy();
    stage.root.destroy();
    queue.roundtrip(s)?;
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(width: f64, height: f64) -> Layout {
        Layout {
            width,
            height,
            fraction: 0.58,
        }
    }

    const OUTPUTS: [(f64, f64); 3] = [(3840., 2160.), (5120., 1440.), (4096., 1152.)];

    #[test]
    fn center_takes_58_percent_and_both_neighbors_are_visible() {
        for (w, h) in OUTPUTS {
            let layout = layout(w, h);
            let [above, center, below] = [-1., 0., 1.].map(|row| layout.row(row));
            assert_eq!(center.scale, 0.58);
            assert!((center.x - w * 0.21).abs() < 1e-6 && (center.y - h * 0.21).abs() < 1e-6);
            for visible in [above.y + h * 0.58, h - below.y] {
                assert!(visible > h / 6. && visible < h / 5.);
            }
        }
    }

    #[test]
    fn a_row_reaches_beyond_the_workspace_to_the_edges_of_the_output() {
        for (w, h) in OUTPUTS {
            let layout = layout(w, h);
            let window = |x: f64| Rect {
                x,
                y: 0.,
                w: 0.95 * w,
                h,
            };
            for (x, seen) in [
                (-1.9, false),
                (-1.0, true),
                (0., true),
                (1., true),
                (1.4, false),
            ] {
                assert_eq!(layout.in_view(window(x * w)), seen, "{x}");
            }
        }
    }

    #[test]
    fn nothing_reaches_beyond_the_right_or_bottom_edge() {
        let output = (3840, 2160);
        for (at, size, expected) in [
            ((-900, 100), (2000, 1000), ((-900, 100), (2000, 1000))),
            ((3000, 1700), (2000, 1000), ((3000, 1700), (840, 460))),
            ((3840, 100), (2000, 1000), ((-2000, -1000), (2000, 1000))),
            ((100, 2500), (2000, 1000), ((-2000, -1000), (2000, 1000))),
        ] {
            assert_eq!(cut(at, size, output), expected);
        }
    }

    #[test]
    fn rows_slide_as_one_and_never_overlap_while_zooming() {
        for (w, h) in OUTPUTS {
            let layout = layout(w, h);
            let whole = Rect { x: 0., y: 0., w, h };
            for row in [-2., -1., 0., 1.] {
                let (from, to) = (layout.row(row), layout.row(row + 1.));
                assert!((to.y - from.y - layout.stride()).abs() < 1e-6);
                assert_eq!(from.scale, to.scale);
            }
            assert_eq!(layout.desktop(0.).of(whole), whole);
            for t in (0..=100).map(|t| f64::from(t) / 100.) {
                let [above, center, below] = [-1., 0., 1.].map(|row| {
                    let (from, to) = (layout.desktop(row), layout.row(row));
                    lerp(from.of(whole), to.of(whole), t)
                });
                assert!(above.y + above.h < center.y);
                assert!(center.y + center.h < below.y);
            }
        }
    }

    #[test]
    fn tabs_mark_a_special_workspace_only() {
        for (w, h) in [(426, 240), (568, 56), (40, 5)] {
            let marked = outline(w, h, [1; 4], [2; 4], true);
            let plain = outline(w, h, [1; 4], [2; 4], false);
            let beside = |pixels: &[[u8; 4]]| {
                let mut rows = pixels.chunks(w + 16);
                rows.any(|row| row[w + 2..].iter().any(|p| *p != [0; 4]))
            };
            assert!(beside(&marked) && !beside(&plain));
            assert_eq!((plain[0], plain[w + 17]), ([2; 4], [1; 4]));
        }
    }

    pub(super) use wayland_protocols::wp::alpha_modifier::v1::client::wp_alpha_modifier_v1::WpAlphaModifierV1 as Alpha;
    delegate_noop!(State: ignore Alpha);
    delegate_noop!(State: ignore wayland_protocols::wp::alpha_modifier::v1::client::wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1);
    fn first_output(queue: &mut Queue, s: &mut State) -> Result<Monitor> {
        queue.roundtrip(s)?;
        let name = &s.outputs.first().context("missing output name")?.1;
        let monitors: Vec<Monitor> = query_json("monitors")?;
        let monitor = monitors.into_iter().find(|m| m.name == *name);
        monitor.context("no output")
    }

    #[test]
    #[ignore = "requires Hyprland with three empty workspaces and DMA-BUF"]
    fn transparent_live_recycles_buffers() -> Result<()> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let q = &queue.handle();
        let mut s = State::default();
        let shm: Shm = globals.bind(q, 1..=1, ())?;
        let _: manager::ExtWorkspaceManagerV1 = globals.bind(q, 1..=1, ())?;
        let g = globals
            .contents()
            .clone_list()
            .into_iter()
            .find(|g| g.interface == Output::interface().name && g.version >= 4)
            .context("no output")?;
        globals.registry().bind::<Output, _, _>(g.name, 4, q, ());
        let m = first_output(&mut queue, &mut s)?;
        let mut empty: Vec<navigation::Space> = query_json("workspaces")?;
        empty.retain(|w| w.workspace.windows == 0 && w.workspace.monitor == m.name);
        empty.truncate(3);
        ensure!(empty.len() == 3, "requires three empty workspaces");
        let here = (empty.clone(), 1);
        start_rows(&globals, &mut queue, &mut s, &shm, &m, &here, true)?;
        // Exercise both edge and interior row sets without dispatching to Hyprland.
        use navigation::Arrow;
        let mut index = 1usize;
        let initial = s.live.sessions();
        s.input
            .arrows
            .extend([Arrow::Up, Arrow::Down, Arrow::Down, Arrow::Up]);
        let frames = display(
            &globals,
            &mut queue,
            &mut s,
            &m,
            here,
            Duration::from_millis(650),
            |_, key| {
                index = match key {
                    Arrow::Up => index - 1,
                    Arrow::Down => index + 1,
                    _ => unreachable!(),
                };
                Ok(Some((empty.clone(), index)))
            },
        )?;
        assert!(frames > 2);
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
