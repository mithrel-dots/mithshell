//! One persistent image-copy session per row. Only the compositor touches pixels.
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
    busy: HashSet<Buffer>,
    retired: Vec<Buffer>,
    imported: Option<Buffer>,
    device: Option<gbm::Device<File>>,
}

pub(super) struct Preview {
    pub row: usize,
    pub workspace: String,
    pub buffer: Buffer,
    pub ready: bool,
}

struct Slot {
    workspace: String,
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
impl Streams {
    pub fn add(
        &mut self,
        row: usize,
        workspace: &str,
        src: Source,
        copier: &copy::ExtImageCopyCaptureManagerV1,
        q: &Q,
    ) {
        let session = copier.create_session(&src, copy::Options::empty(), q, LiveCapture);
        src.destroy();
        self.slots.push(Slot {
            workspace: workspace.into(),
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
    // Keep sessions, both buffers and any outstanding capture for shared rows.
    // The outgoing surface retains its last image until it slides off screen.
    pub fn reconcile(&mut self, spaces: &[Workspace], current: usize) {
        self.retain_active(|slot| {
            if let Some(i) = spaces
                .iter()
                .position(|w| w.name == slot.workspace)
                .filter(|i| i.abs_diff(current) <= 1)
            {
                slot.row = i + 1 - current;
                return true;
            }
            false
        });
    }
    fn retain_active(&mut self, mut keep: impl FnMut(&mut Slot) -> bool) {
        self.slots.retain_mut(|slot| {
            if !slot.stopped && keep(slot) {
                return true;
            }
            if let Some((frame, _, _)) = slot.pending.take() {
                frame.destroy();
            }
            slot.session.destroy();
            for buffer in slot.buffers.drain(..) {
                self.busy.remove(&buffer);
                self.retired.push(buffer);
            }
            false
        });
    }
    // Called after the corresponding subsurfaces have been destroyed.
    pub fn release_retired(&mut self) {
        for buffer in self.retired.drain(..) {
            buffer.destroy();
        }
    }
    pub fn retire_snapshot(&mut self, buffer: Buffer) {
        self.retired.push(buffer);
    }
    pub fn has_row(&self, row: usize) -> bool {
        self.slots.iter().any(|s| s.row == row)
    }
    pub fn uses_shm(&self) -> bool {
        self.device.is_none()
    }
    pub fn active(&self) -> bool {
        !self.slots.is_empty()
    }
    pub fn presented(&mut self) -> Vec<Preview> {
        self.slots
            .iter_mut()
            .map(|slot| {
                let buffer = slot.buffers[slot.current.unwrap()].clone();
                let ready = std::mem::take(&mut slot.ready);
                if ready {
                    self.busy.insert(buffer.clone());
                }
                Preview {
                    row: slot.row,
                    workspace: slot.workspace.clone(),
                    buffer,
                    ready,
                }
            })
            .collect()
    }
    #[cfg(test)]
    pub fn sessions(&self) -> Vec<Session> {
        self.slots.iter().map(|s| s.session.clone()).collect()
    }
    pub fn rows(&self) -> [Option<Thumbnail>; 3] {
        let mut rows: [Option<Thumbnail>; 3] = Default::default();
        for slot in &self.slots {
            let (w, h) = slot.size;
            let width = 640.min((w * 240 / h).max(1));
            let height = (h * width / w).clamp(1, 240);
            rows[slot.row] = Some(Thumbnail {
                special: slot.workspace.starts_with("special:"),
                original: Some(slot.buffers[slot.current.unwrap()].clone()),
                width: width as usize,
                height: height as usize,
                pixels: vec![],
            });
        }
        rows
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
            session::Event::Stopped if slot.row != 1 => slot.stopped = true,
            session::Event::Stopped => s.error = Some("live capture stopped".into()),
            _ if slot.done => s.error = Some("capture constraints changed, reopen overview".into()),
            session::Event::BufferSize { width, height } => slot.size = (width, height),
            session::Event::DmabufDevice { device } => {
                slot.device = device.try_into().ok().map(libc::dev_t::from_ne_bytes)
            }
            session::Event::DmabufFormat { format, modifiers } if format == FORMAT as u32 => {
                slot.modifiers.extend(
                    modifiers
                        .chunks_exact(8)
                        .map(|v| u64::from_ne_bytes(v.try_into().unwrap())),
                );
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
            frame::Event::Failed {
                reason: WEnum::Value(frame::FailureReason::Stopped),
            } if slot.row != 1 => slot.stopped = true,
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
    use_shm: bool,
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
    let q = &queue.handle();
    let dma = if use_shm {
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
    wait(queue, s, |s| {
        s.live
            .slots
            .iter()
            .all(|slot| slot.current.is_some() || slot.stopped)
    })?;
    s.live.retain_active(|_| true);
    if !s.live.quiet {
        println!(
            "backend={} buffers={:.1}MiB first_batch={:.1?}",
            if use_shm { "shm" } else { "dmabuf" },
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
        if slot.pending.is_some() || slot.ready || Instant::now() < slot.next {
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

pub(super) fn stream(
    queue: &mut Queue,
    s: &mut State,
    output: Option<(&WlSurface, &[Option<WlSurface>; 3], &str)>,
    duration: Duration,
    mut navigate: impl FnMut(&str, navigation::Arrow) -> Result<Option<navigation::Destination>>,
) -> Result<Option<(navigation::Arrow, navigation::Destination)>> {
    let mut refresh = None;
    let start = Instant::now();
    let q = &queue.handle();
    for slot in &mut s.live.slots {
        slot.timings.clear();
        // An in-flight capture can finish while the geometry is animating.
        // Consume it in the presentation loop before requesting another one.
        if output.is_none() {
            slot.ready = false;
        }
        slot.next = start;
    }
    let mut expires = start + duration;
    while Instant::now() < expires && !s.input.dismiss {
        queue.dispatch_pending(s)?;
        if let Some(err) = s.error.take() {
            bail!("{err}")
        }
        if s.input.dismiss {
            break;
        }
        if let Some((_, _, name)) = output {
            while let Some(key) = s.input.arrows.pop_front() {
                expires = Instant::now() + duration;
                if let Some(target) = navigate(name, key)? {
                    if s.live.active()
                        && matches!(key, navigation::Arrow::Left | navigation::Arrow::Right)
                    {
                        continue;
                    }
                    refresh = Some((key, target));
                    break;
                }
            }
            if refresh.is_some() {
                break;
            }
        }
        let mut changed = false;
        if let Some((_, surfaces, _)) = output {
            for slot in s.live.slots.iter().filter(|slot| slot.stopped) {
                if let Some(surface) = &surfaces[slot.row] {
                    surface.attach(None, 0, 0);
                    surface.commit();
                    changed = true;
                }
            }
        }
        s.live.retain_active(|_| true);
        for slot in &mut s.live.slots {
            if !std::mem::take(&mut slot.ready) {
                continue;
            }
            if let Some((_, surfaces, _)) = output {
                let surface = surfaces[slot.row].as_ref().context("missing row surface")?;
                let buf = &slot.buffers[slot.current.unwrap()];
                s.live.busy.insert(buf.clone());
                surface.attach(Some(buf), 0, 0);
                surface.damage(0, 0, i32::MAX, i32::MAX);
                surface.commit();
                changed = true;
            }
        }
        if changed && let Some((root, _, _)) = output {
            root.commit()
        }
        let before_submit = Instant::now();
        submit(&mut s.live, q, false);
        let deadline = s
            .live
            .slots
            .iter()
            .filter(|slot| slot.pending.is_none() && slot.next > before_submit)
            .map(|slot| slot.next)
            .min()
            .unwrap_or(expires)
            .min(expires);
        read_events(queue, s, deadline)?;
    }
    if s.input.dismiss
        && let Some((_, _, name)) = output
    {
        s.input.finish(name, &mut navigate)?;
    }
    if refresh.is_some() {
        return Ok(refresh);
    }
    let elapsed = start.elapsed().as_secs_f64();
    for slot in &mut s.live.slots {
        if let Some((frame, _, _)) = slot.pending.take() {
            frame.destroy()
        }
        slot.session.destroy();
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
    Ok(refresh)
}
