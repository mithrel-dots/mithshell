//! One persistent image-copy session per picture. Only the compositor touches pixels.
use super::*;
use std::{collections::HashSet, fs::OpenOptions};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1 as params, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1 as DmaBuf,
};
struct LiveCapture;
type Buffer = wl_buffer::WlBuffer;
type Session = session::ExtImageCopyCaptureSessionV1;
type Frame = frame::ExtImageCopyCaptureFrameV1;
const FORMAT: gbm::Format = gbm::Format::Argb8888;

#[derive(Default)]
pub(super) struct Streams {
    pub(super) quiet: bool,
    slots: Vec<Slot>,
    /// Windows that give no picture.
    refused: HashSet<String>,
    busy: HashSet<Buffer>,
    retired: Vec<Buffer>,
    imported: Option<Buffer>,
    device: Option<gbm::Device<File>>,
}

/// The buffer and its size.
pub(super) struct Picture {
    pub buffer: Buffer,
    pub size: (u32, u32),
}

struct Slot {
    workspace: String,
    /// Empty for the whole workspace.
    window: String,
    row: usize,
    session: Session,
    size: (u32, u32),
    device: Option<libc::dev_t>,
    modifiers: Vec<u64>,
    shm: bool,
    done: bool,
    stopped: bool,
    buffers: Vec<Buffer>,
    current: Option<usize>,
    pending: Option<(Frame, usize, Instant)>,
    ready: bool,
    normal: bool,
    next: Instant,
    timings: Vec<Duration>,
}
impl Slot {
    /// The overview goes on without it.
    fn optional(&self) -> bool {
        self.row != 1 || !self.window.is_empty()
    }
    fn picture(&self) -> Option<Picture> {
        self.current.map(|i| Picture {
            buffer: self.buffers[i].clone(),
            size: self.size,
        })
    }
    fn end(&mut self) {
        if let Some((frame, _, _)) = self.pending.take() {
            frame.destroy();
        }
        self.session.destroy();
    }
}
impl Streams {
    pub fn add(
        &mut self,
        row: usize,
        workspace: &str,
        window: &str,
        src: Source,
        copier: &copy::ExtImageCopyCaptureManagerV1,
        q: &Q,
    ) {
        let session = copier.create_session(&src, copy::Options::empty(), q, LiveCapture);
        src.destroy();
        self.slots.push(Slot {
            workspace: workspace.into(),
            window: window.into(),
            row,
            session,
            size: (0, 0),
            device: None,
            modifiers: vec![],
            shm: false,
            done: false,
            stopped: false,
            buffers: vec![],
            current: None,
            pending: None,
            ready: false,
            normal: false,
            next: Instant::now(),
            timings: vec![],
        });
    }
    #[cfg(test)]
    pub fn recycled(&self) -> bool {
        self.slots.iter().all(|slot| slot.timings.len() > 2)
    }
    // Keep sessions, both buffers and any outstanding capture for what is still shown.
    // The outgoing surface retains its last image until it slides off screen.
    pub fn reconcile(&mut self, rows: &[Option<Row>; 3]) {
        self.retain_active(|slot| {
            let shows = |row: &Option<Row>| {
                row.as_ref().is_some_and(|row| {
                    row.workspace == slot.workspace
                        && row.tiles.iter().any(|tile| tile.window == slot.window)
                })
            };
            let row = rows.iter().position(shows);
            slot.row = row.unwrap_or(slot.row);
            row.is_some()
        });
    }
    fn retain_active(&mut self, mut keep: impl FnMut(&mut Slot) -> bool) {
        self.retain(|slot| !slot.stopped && keep(slot));
    }
    fn retain(&mut self, mut keep: impl FnMut(&mut Slot) -> bool) {
        self.slots.retain_mut(|slot| {
            let kept = keep(slot);
            if !kept {
                slot.end();
                for buffer in slot.buffers.drain(..) {
                    self.busy.remove(&buffer);
                    self.retired.push(buffer);
                }
            }
            kept
        });
    }
    /// Give up the pictures of windows that are out of view. Their surfaces must be empty.
    pub fn forget(&mut self, away: impl Fn(&str, &str) -> bool) {
        self.retain(|slot| !away(&slot.workspace, &slot.window));
    }
    // Called after the corresponding subsurfaces have been destroyed.
    pub fn release_retired(&mut self) {
        for buffer in self.retired.drain(..) {
            buffer.destroy();
        }
    }
    fn slot(&self, workspace: &str, window: &str) -> Option<&Slot> {
        self.slots
            .iter()
            .find(|slot| slot.workspace == workspace && slot.window == window)
    }
    pub fn has(&self, workspace: &str, window: &str) -> bool {
        self.refused.contains(window) || self.slot(workspace, window).is_some()
    }
    /// Whether the first picture of a window in the current row is on its way.
    pub fn waiting(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| slot.row == 1 && slot.current.is_none() && !slot.stopped)
    }
    /// Hand out the new pictures. `show` returns whether it attached one.
    pub fn deliver(&mut self, mut show: impl FnMut(&str, &str, Picture) -> bool) -> bool {
        let mut shown = false;
        for slot in &mut self.slots {
            if std::mem::take(&mut slot.ready)
                && let Some(picture) = slot.picture()
            {
                let buffer = picture.buffer.clone();
                if show(&slot.workspace, &slot.window, picture) {
                    self.busy.insert(buffer);
                    shown = true;
                }
            }
        }
        shown
    }
    pub fn picture(&self, workspace: &str, window: &str) -> Option<Picture> {
        self.slot(workspace, window)?.picture()
    }
    /// The compositor reads a buffer from here on, until it releases it.
    pub fn attached(&mut self, buffer: &Buffer) {
        self.busy.insert(buffer.clone());
    }
    #[cfg(test)]
    pub fn sessions(&self) -> Vec<Session> {
        self.slots.iter().map(|s| s.session.clone()).collect()
    }
}

impl Dispatch<Session, LiveCapture> for State {
    fn event(
        s: &mut Self,
        object: &Session,
        e: session::Event,
        _: &LiveCapture,
        _: &Connection,
        _: &Q,
    ) {
        let Some(slot) = s.live.slots.iter_mut().find(|slot| slot.session == *object) else {
            return;
        };
        match e {
            session::Event::Stopped if slot.optional() => {
                slot.stopped = true;
                s.stale = settled();
            }
            session::Event::Stopped => s.error = Some("live capture stopped".into()),
            // The window has a new size.
            _ if slot.done && !slot.window.is_empty() => {
                slot.stopped = true;
                s.stale = settled();
            }
            _ if slot.done => s.error = Some("capture constraints changed, reopen overview".into()),
            session::Event::BufferSize { width, height } => slot.size = (width, height),
            session::Event::DmabufDevice { device } => {
                slot.device = device.try_into().ok().map(libc::dev_t::from_ne_bytes)
            }
            session::Event::DmabufFormat { format, modifiers } if format == FORMAT as u32 => {
                let (modifiers, _) = modifiers.as_chunks();
                slot.modifiers
                    .extend(modifiers.iter().copied().map(u64::from_ne_bytes));
            }
            session::Event::ShmFormat { format } => {
                slot.shm |= format == WEnum::Value(wl_shm::Format::Argb8888)
            }
            session::Event::Done => slot.done = true,
            _ => (),
        }
    }
}
impl Dispatch<Frame, LiveCapture> for State {
    fn event(
        s: &mut Self,
        object: &Frame,
        e: frame::Event,
        _: &LiveCapture,
        _: &Connection,
        _: &Q,
    ) {
        let Some(slot) = s.live.slots.iter_mut().find(|slot| {
            slot.pending
                .as_ref()
                .is_some_and(|(frame, _, _)| frame == object)
        }) else {
            return;
        };
        match e {
            frame::Event::Transform { transform } => {
                slot.normal = transform == WEnum::Value(wl_output::Transform::Normal)
            }
            frame::Event::Ready if slot.normal => {
                let Some((frame, index, start)) = slot.pending.take() else {
                    return;
                };
                frame.destroy();
                slot.current = Some(index);
                if !s.live.quiet {
                    slot.timings.push(start.elapsed());
                }
                slot.ready = true;
            }
            frame::Event::Ready => s.error = Some("unsupported live transform".into()),
            frame::Event::Failed { reason }
                if !slot.window.is_empty()
                    || slot.optional() && reason == WEnum::Value(frame::FailureReason::Stopped) =>
            {
                slot.stopped = true;
                if reason == WEnum::Value(frame::FailureReason::Unknown) {
                    s.live.refused.insert(slot.window.clone());
                }
                s.stale = settled();
            }
            frame::Event::Failed { reason } => {
                s.error = Some(format!("row {} capture failed: {reason:?}", slot.row))
            }
            _ => (),
        }
    }
}
impl Dispatch<Buffer, ()> for State {
    fn event(s: &mut Self, b: &Buffer, _: wl_buffer::Event, _: &(), _: &Connection, _: &Q) {
        s.live.busy.remove(b);
    }
}
delegate_noop!(State: ignore DmaBuf);
impl Dispatch<params::ZwpLinuxBufferParamsV1, ()> for State {
    wayland_client::event_created_child!(State,params::ZwpLinuxBufferParamsV1,[params::EVT_CREATED_OPCODE=>(Buffer,()),]);
    fn event(
        s: &mut Self,
        _: &params::ZwpLinuxBufferParamsV1,
        e: params::Event,
        _: &(),
        _: &Connection,
        _: &Q,
    ) {
        match e {
            params::Event::Created { buffer } => s.live.imported = Some(buffer),
            params::Event::Failed => s.error = Some("compositor rejected DMA-BUF".into()),
            _ => (),
        }
    }
}

fn device(id: libc::dev_t, quiet: bool) -> Result<gbm::Device<File>> {
    // Resolve both primary and render dev_t values via their common DRM device.
    let path = format!(
        "/sys/dev/char/{}:{}/device/drm",
        libc::major(id),
        libc::minor(id)
    );
    let node = std::fs::read_dir(path)?
        .flatten()
        .map(|e| e.file_name())
        .find(|n| n.as_encoded_bytes().starts_with(b"renderD"))
        .context("no DRM render node")?;
    let path = std::path::Path::new("/dev/dri").join(node);
    if !quiet {
        println!("allocator={}", path.display());
    }
    Ok(gbm::Device::new(
        OpenOptions::new().read(true).write(true).open(path)?,
    )?)
}

fn allocate(dma: &DmaBuf, queue: &mut Queue, s: &mut State, i: usize) -> Result<Buffer> {
    let slot = &s.live.slots[i];
    let (w, h) = slot.size;
    ensure!(!slot.modifiers.is_empty(), "no DMA-BUF ARGB8888 modifiers");
    let bo = s
        .live
        .device
        .as_ref()
        .unwrap()
        .create_buffer_object_with_modifiers2::<()>(
            w,
            h,
            FORMAT,
            slot.modifiers.iter().copied().map(gbm::Modifier::from),
            gbm::BufferObjectFlags::RENDERING,
        )
        .context("GBM allocation")?;
    let modifier = u64::from(bo.modifier());
    ensure!(
        slot.modifiers.contains(&modifier) && (1..=4).contains(&bo.plane_count()),
        "invalid GBM layout"
    );
    let params = dma.create_params(&queue.handle(), ());
    for plane in 0..bo.plane_count() as i32 {
        let fd = bo.fd_for_plane(plane)?;
        params.add(
            fd.as_fd(),
            plane as u32,
            bo.offset(plane),
            bo.stride_for_plane(plane),
            (modifier >> 32) as u32,
            modifier as u32,
        );
    }
    params.create(w as i32, h as i32, FORMAT as u32, params::Flags::empty());
    wait(queue, s, |s| s.live.imported.is_some())?;
    params.destroy();
    Ok(s.live.imported.take().unwrap())
}

pub(super) fn prepare(
    globals: &wayland_client::globals::GlobalList,
    queue: &mut Queue,
    s: &mut State,
    shm: &Shm,
    patient: bool,
) -> Result<()> {
    if s.live.slots.iter().all(|slot| slot.current.is_some()) {
        return Ok(());
    }
    let start = Instant::now();
    wait(queue, s, |s| {
        s.live.slots.iter().all(|slot| slot.done || slot.stopped)
    })?;
    // Prune between allocation phases only. Wayland dispatch during import
    // must not change the indices used by the allocation loop.
    s.live.retain_active(|_| true);
    if s.live.slots.is_empty() {
        return Ok(());
    }
    let q = &queue.handle();
    let dma = if s.use_shm {
        None
    } else {
        let id = s.live.slots[0]
            .device
            .context("DMA-BUF capture unavailable")?;
        ensure!(
            s.live.slots.iter().all(|slot| slot.device == Some(id)),
            "different capture devices"
        );
        if s.live.device.is_none() {
            s.live.device = Some(device(id, s.live.quiet)?);
        }
        Some(globals.bind::<DmaBuf, _, _>(q, 3..=4, ())?)
    };
    let mut bytes = 0u64;
    for i in 0..s.live.slots.len() {
        let (w, h) = s.live.slots[i].size;
        ensure!(
            w > 0 && h > 0 && w <= 16384 && h <= 16384 && w * h <= 32 * 1024 * 1024,
            "unsupported capture size"
        );
        bytes += w as u64 * h as u64 * 8;
        if !s.live.slots[i].buffers.is_empty() {
            continue;
        }
        for _ in 0..2 {
            let buf = if let Some(dma) = &dma {
                allocate(dma, queue, s, i)?
            } else {
                ensure!(s.live.slots[i].shm, "ARGB8888 shared memory unavailable");
                buffer(shm, q, w, h)?.1
            };
            s.live.slots[i].buffers.push(buf);
        }
    }
    if let Some(manager) = dma {
        manager.destroy()
    }
    s.live.retain_active(|_| true);
    submit(&mut s.live, q, true);
    let taken = |slot: &Slot| slot.current.is_some() || slot.stopped;
    wait(queue, s, |s| {
        let mut slots = s.live.slots.iter();
        slots.all(|slot| !slot.window.is_empty() || taken(slot))
    })?;
    // A single window can be late or never give a picture. Its icon stands in until then.
    if patient {
        wait_for(queue, s, Duration::from_millis(100), |s| {
            s.live.slots.iter().all(taken)
        })?;
    }
    s.live.retain_active(|_| true);
    if !s.live.quiet {
        println!(
            "backend={} buffers={:.1}MiB first_batch={:.1?}",
            if s.use_shm { "shm" } else { "dmabuf" },
            bytes as f64 / 1048576.0,
            start.elapsed()
        );
    }
    Ok(())
}

fn submit(live: &mut Streams, q: &Q, initial: bool) {
    for slot in &mut live.slots {
        if initial && slot.current.is_some() {
            continue;
        }
        if slot.stopped || slot.pending.is_some() || slot.ready || Instant::now() < slot.next {
            continue;
        }
        let index = if slot.current == Some(0) { 1 } else { 0 };
        let buf = &slot.buffers[index];
        if live.busy.contains(buf) {
            continue;
        }
        let frame = slot.session.create_frame(q, LiveCapture);
        frame.attach_buffer(buf);
        frame.damage_buffer(0, 0, slot.size.0 as i32, slot.size.1 as i32);
        frame.capture();
        let now = Instant::now();
        slot.normal = false;
        slot.pending = Some((frame, index, now));
        slot.next = now + Duration::from_secs_f64(1.0 / if slot.row == 1 { 60.0 } else { 15.0 });
    }
}

/// Why the overview has to be laid out again.
pub(super) enum Step {
    /// To another workspace: above for -1, below for 1.
    Moved(f64, navigation::Destination),
    Selected,
    /// Windows came, went or changed size.
    Changed,
}

/// Show new pictures as they arrive, until a key or a change needs a new layout. Without a stage
/// it only measures the captures for `duration`.
pub(super) fn stream(
    queue: &mut Queue,
    s: &mut State,
    mut stage: Option<(&mut zoom::Stage, &str)>,
    duration: Duration,
    mut navigate: impl FnMut(&str, navigation::Arrow) -> Result<Option<navigation::Destination>>,
) -> Result<Option<Step>> {
    use navigation::Arrow;
    let start = Instant::now();
    let q = &queue.handle();
    for slot in &mut s.live.slots {
        slot.timings.clear();
        // An in-flight capture can finish while the geometry is animating.
        // Consume it in the presentation loop before requesting another one.
        if stage.is_none() {
            slot.ready = false;
        }
        slot.next = start;
    }
    loop {
        let expires = *s.expires.get_or_insert(start + duration);
        if Instant::now() >= expires || s.input.dismiss {
            break;
        }
        queue.dispatch_pending(s)?;
        if let Some(err) = s.error.take() {
            bail!("{err}")
        }
        if s.input.dismiss {
            break;
        }
        if let Some((stage, name)) = &mut stage {
            while let Some(key) = s.input.arrows.pop_front() {
                s.expires = Some(Instant::now() + duration);
                let step = match key {
                    Arrow::Left | Arrow::Right => s.select(key).then_some(Step::Selected),
                    Arrow::Up => navigate(name, key)?.map(|to| Step::Moved(-1., to)),
                    Arrow::Down => navigate(name, key)?.map(|to| Step::Moved(1., to)),
                };
                if step.is_some() {
                    return Ok(step);
                }
            }
            if s.stale.is_some_and(|at| Instant::now() >= at) {
                return Ok(Some(Step::Changed));
            }
            if s.live
                .deliver(|w, window, picture| stage.present(w, window, picture))
            {
                stage.commit();
            }
        } else {
            s.live.retain_active(|_| true);
            for slot in &mut s.live.slots {
                slot.ready = false;
            }
        }
        let before_submit = Instant::now();
        submit(&mut s.live, q, false);
        let deadline = s
            .live
            .slots
            .iter()
            .filter(|slot| slot.pending.is_none() && !slot.stopped && slot.next > before_submit)
            .map(|slot| slot.next)
            .chain(s.stale.filter(|_| stage.is_some()))
            .fold(expires, Instant::min);
        read_events(queue, s, deadline)?;
    }
    if let Some((_, name)) = stage {
        // Preserve key order even if Enter arrives during a slide.
        while let Some(key) = s.input.arrows.pop_front() {
            if matches!(key, Arrow::Left | Arrow::Right) {
                s.select(key);
            } else if navigate(name, key)?.is_some() {
                // Nothing on screen shows the new workspace.
                s.rows = Default::default();
            }
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    for slot in &mut s.live.slots {
        slot.end();
        if s.live.quiet {
            continue;
        }
        slot.timings.sort_unstable();
        let n = slot.timings.len();
        print!(
            "row={} {}x{} frames={n} fps={:.1}",
            slot.row,
            slot.size.0,
            slot.size.1,
            n as f64 / elapsed
        );
        if n > 0 {
            print!(
                " p50={:.2?} p95={:.2?}",
                slot.timings[n / 2],
                slot.timings[(n - 1) * 95 / 100]
            );
        }
        println!();
    }
    queue.flush()?;
    Ok(None)
}
