//! Slint keeps its previous RGB565 frame in RAM. Only the changed scanlines
//! cross into the (potentially write-combined, padded) KMS mapping.
#[cfg(any(test, target_os = "linux"))]
use slint::platform::software_renderer::Rgb565Pixel;
#[cfg(any(test, target_os = "linux"))]
use std::io;

pub const WIDTH: usize = 320;
pub const HEIGHT: usize = 480;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Clip {
    x1: u16,
    y1: u16,
    x2: u16,
    y2: u16,
}

impl Clip {
    pub const FULL: Self = Self {
        x1: 0,
        y1: 0,
        x2: WIDTH as u16,
        y2: HEIGHT as u16,
    };

    pub fn new(pos: slint::PhysicalPosition, size: slint::PhysicalSize) -> Option<Self> {
        let x1 = pos.x.max(0);
        let y1 = pos.y.max(0);
        let x2 = pos.x.saturating_add_unsigned(size.width).min(WIDTH as i32);
        let y2 = pos
            .y
            .saturating_add_unsigned(size.height)
            .min(HEIGHT as i32);
        (x1 < x2 && y1 < y2).then_some(Self {
            x1: x1 as _,
            y1: y1 as _,
            x2: x2 as _,
            y2: y2 as _,
        })
    }
}

#[cfg(any(test, target_os = "linux"))]
pub trait DisplayBackend {
    fn present(&mut self, frame: &[Rgb565Pixel], clips: &[Clip]) -> io::Result<()>;

    /// Wait until all submitted frames have reached the display.
    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// Keep the QPIC CRTC bound through both sleep stages. s2idle handles
    /// clock teardown once, in the kernel's own suspend callback.
    fn blank_black(&mut self) -> io::Result<()>;

    fn drop_master(&mut self) -> io::Result<()>;
}

/// Only the owner of the synchronous framebuffer can access its mapping.
#[cfg(any(test, target_os = "linux"))]
pub trait Framebuffer {
    /// Pitch is measured in pixels, including any padding.
    fn pixels(&mut self) -> (&mut [Rgb565Pixel], usize);
    fn flush(&mut self, clips: &[Clip]) -> io::Result<()>;

    fn release_master(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(any(test, target_os = "linux"))]
fn copy_clips(
    frame: &[Rgb565Pixel],
    (target, pitch): (&mut [Rgb565Pixel], usize),
    clips: &[Clip],
) -> io::Result<()> {
    if frame.len() < WIDTH * HEIGHT || pitch < WIDTH || pitch > target.len() / HEIGHT {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    for &Clip { x1, y1, x2, y2 } in clips {
        let (left, right) = (x1 as usize, x2 as usize);
        let (top, bottom) = (y1 as usize, y2 as usize);
        if left >= right || right > WIDTH || top >= bottom || bottom > HEIGHT {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if pitch == WIDTH && left == 0 && right == WIDTH {
            let rows = top * WIDTH..bottom * WIDTH;
            target[rows.clone()].copy_from_slice(&frame[rows]);
        } else {
            for y in top..bottom {
                target[y * pitch + left..y * pitch + right]
                    .copy_from_slice(&frame[y * WIDTH + left..y * WIDTH + right]);
            }
        }
    }
    Ok(())
}

#[cfg(any(test, target_os = "linux"))]
impl<B: Framebuffer> DisplayBackend for B {
    fn present(&mut self, frame: &[Rgb565Pixel], clips: &[Clip]) -> io::Result<()> {
        if clips.is_empty() {
            return Ok(());
        }
        copy_clips(frame, self.pixels(), clips)?;
        self.flush(clips)
    }

    fn blank_black(&mut self) -> io::Result<()> {
        self.pixels().0.fill(Rgb565Pixel(0));
        self.flush(&[Clip::FULL])
    }

    fn drop_master(&mut self) -> io::Result<()> {
        self.release_master()
    }
}

#[cfg(any(test, target_os = "linux"))]
pub use pipeline::PipelinedDisplay;

#[cfg(any(test, target_os = "linux"))]
mod pipeline {
    use super::*;
    use std::marker::PhantomData;
    use std::sync::{Arc, Condvar, Mutex, MutexGuard};
    use std::thread::{self, JoinHandle};

    #[derive(Clone, Copy)]
    enum ControlCmd {
        BlankBlack,
        DropMaster,
        Shutdown,
    }

    #[derive(Default)]
    struct State {
        staging: Vec<Rgb565Pixel>,
        pending_clips: Vec<Clip>,
        busy: bool,
        cmd: Option<ControlCmd>,
        cmd_result: Option<io::Result<()>>,
        async_error: Option<io::Error>,
        exited: bool,
    }

    impl State {
        fn check_error(&mut self) -> io::Result<()> {
            self.async_error.take().map_or(Ok(()), Err)
        }
    }

    type Shared = (Mutex<State>, Condvar);

    // Wake the producer even if the backend panics during an unlocked flush.
    struct Worker(Arc<Shared>);

    impl Drop for Worker {
        fn drop(&mut self) {
            let (mutex, wake) = &*self.0;
            mutex.lock().unwrap_or_else(|e| e.into_inner()).exited = true;
            wake.notify_all();
        }
    }

    impl Worker {
        fn run(&self, mut backend: impl Framebuffer) {
            #[cfg(target_os = "linux")]
            {
                // SAFETY: sched_param is a plain C struct; musl adds extra sporadic-server fields.
                let mut param: libc::sched_param = unsafe { std::mem::zeroed() };
                param.sched_priority = 1;
                // SAFETY: pthread_self() targets the current drm-present thread and param is initialized.
                let rc = unsafe {
                    libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param)
                };
                if rc != 0 {
                    // SAFETY: Linux PRIO_PROCESS with who=0 adjusts only the calling thread's nice value.
                    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -15) };
                }
            }
            let (mutex, wake) = &*self.0;
            let mut clips = Vec::new();
            let mut state = mutex.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                state = wake
                    .wait_while(state, |s| s.pending_clips.is_empty() && s.cmd.is_none())
                    .unwrap_or_else(|e| e.into_inner());
                match state.cmd {
                    Some(ControlCmd::Shutdown) => return,
                    Some(ControlCmd::BlankBlack) => {
                        state.pending_clips.clear();
                        wake.notify_all();
                    }
                    _ if !state.pending_clips.is_empty() => {
                        // Swap back the empty Vec so both threads can reuse their allocations.
                        std::mem::swap(&mut clips, &mut state.pending_clips);
                        let copied = copy_clips(&state.staging, backend.pixels(), &clips);
                        state.busy = true;
                        wake.notify_all();
                        drop(state);

                        let result = copied.and_then(|()| backend.flush(&clips));
                        clips.clear();
                        state = mutex.lock().unwrap_or_else(|e| e.into_inner());
                        state.busy = false;
                        if let Err(err) = result {
                            state.async_error.get_or_insert(err);
                        }
                        wake.notify_all();
                        continue;
                    }
                    Some(ControlCmd::DropMaster) => {}
                    None => unreachable!(),
                }

                let cmd = state.cmd.take().unwrap();
                drop(state);
                let result = match cmd {
                    ControlCmd::BlankBlack => backend.blank_black(),
                    ControlCmd::DropMaster => backend.drop_master(),
                    ControlCmd::Shutdown => unreachable!(),
                };
                state = mutex.lock().unwrap_or_else(|e| e.into_inner());
                state.cmd_result = Some(result);
                wake.notify_all();
            }
        }
    }

    /// One queued frame can be prepared while the framebuffer is busy with DMA.
    pub struct PipelinedDisplay<B: DisplayBackend + Send + 'static> {
        shared: Arc<Shared>,
        worker: Option<JoinHandle<()>>,
        backend: PhantomData<B>,
    }

    impl<B: DisplayBackend + Send + 'static> PipelinedDisplay<B> {
        pub fn new(backend: B) -> io::Result<Self>
        where
            B: Framebuffer,
        {
            let state = State {
                staging: vec![Rgb565Pixel(0); WIDTH * HEIGHT],
                ..State::default()
            };
            let shared = Arc::new((Mutex::new(state), Condvar::new()));
            let worker = Worker(shared.clone());
            let handle = thread::Builder::new()
                .name("drm-present".into())
                .spawn(move || worker.run(backend))?;
            Ok(Self {
                shared,
                worker: Some(handle),
                backend: PhantomData,
            })
        }

        fn wait_while(
            &self,
            condition: impl Fn(&mut State) -> bool,
        ) -> io::Result<MutexGuard<'_, State>> {
            let (mutex, wake) = &*self.shared;
            let state = mutex.lock().unwrap_or_else(|e| e.into_inner());
            let state = wake
                .wait_while(state, |s| !s.exited && condition(s))
                .unwrap_or_else(|e| e.into_inner());
            if state.exited {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "drm-present exited",
                ));
            }
            Ok(state)
        }

        fn control(&mut self, cmd: ControlCmd) -> io::Result<()> {
            // Only the producer issues commands, synchronously, so a single reply suffices.
            let mut state = self.wait_while(|s| {
                if matches!(cmd, ControlCmd::BlankBlack) {
                    s.pending_clips.clear();
                }
                s.busy || !s.pending_clips.is_empty()
            })?;
            state.cmd = Some(cmd);
            self.shared.1.notify_all();
            drop(state);

            let mut state = self.wait_while(|s| s.cmd_result.is_none())?;
            let result = state.cmd_result.take().unwrap();
            state.check_error().and(result)
        }
    }

    impl<B: DisplayBackend + Send + 'static> DisplayBackend for PipelinedDisplay<B> {
        fn present(&mut self, frame: &[Rgb565Pixel], clips: &[Clip]) -> io::Result<()> {
            let mut state =
                self.wait_while(|s| !clips.is_empty() && !s.pending_clips.is_empty())?;
            state.check_error()?;
            if !clips.is_empty() {
                copy_clips(frame, (&mut state.staging, WIDTH), clips)?;
                state.pending_clips.extend_from_slice(clips);
                self.shared.1.notify_all();
            }
            Ok(())
        }

        fn sync(&mut self) -> io::Result<()> {
            self.wait_while(|s| s.busy || !s.pending_clips.is_empty())?
                .check_error()
        }

        fn blank_black(&mut self) -> io::Result<()> {
            self.control(ControlCmd::BlankBlack)
        }

        fn drop_master(&mut self) -> io::Result<()> {
            self.control(ControlCmd::DropMaster)
        }
    }

    impl<B: DisplayBackend + Send + 'static> Drop for PipelinedDisplay<B> {
        fn drop(&mut self) {
            let (mutex, wake) = &*self.shared;
            mutex.lock().unwrap_or_else(|e| e.into_inner()).cmd = Some(ControlCmd::Shutdown);
            wake.notify_all();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use crate::drm::{
            Clip, DisplayBackend, Framebuffer, PipelinedDisplay, Rgb565Pixel, HEIGHT, WIDTH,
        };
        use std::io;
        use std::sync::{Arc, Mutex};
        use std::thread;
        use std::time::{Duration, Instant};

        const PITCH: usize = WIDTH + 8;
        const DMA: Duration = Duration::from_millis(20);
        const DRAW: Duration = Duration::from_millis(10);

        enum Event {
            Frame(Instant, Instant, Vec<Clip>, Vec<Rgb565Pixel>),
            Black,
            Release,
            Dropped,
        }

        type Log = Arc<Mutex<Vec<Event>>>;

        enum Behavior {
            Flush,
            Fail,
            Panic,
        }

        struct SlowDisplay {
            pixels: Vec<Rgb565Pixel>,
            log: Log,
            behavior: Behavior,
        }

        impl SlowDisplay {
            fn start(behavior: Behavior) -> (PipelinedDisplay<Self>, Log) {
                let log = Log::default();
                let backend = Self {
                    pixels: vec![Rgb565Pixel(1); PITCH * HEIGHT],
                    log: log.clone(),
                    behavior,
                };
                (PipelinedDisplay::new(backend).unwrap(), log)
            }
        }

        impl Framebuffer for SlowDisplay {
            fn pixels(&mut self) -> (&mut [Rgb565Pixel], usize) {
                (&mut self.pixels, PITCH)
            }

            fn flush(&mut self, clips: &[Clip]) -> io::Result<()> {
                assert_eq!(thread::current().name(), Some("drm-present"));
                if matches!(self.behavior, Behavior::Panic) {
                    panic!("simulated worker panic");
                }
                let start = Instant::now();
                thread::sleep(DMA);
                if matches!(self.behavior, Behavior::Fail) {
                    return Err(io::Error::other("simulated flush failure"));
                }
                let event = if clips == [Clip::FULL] && self.pixels.iter().all(|p| p.0 == 0) {
                    Event::Black
                } else {
                    Event::Frame(start, Instant::now(), clips.to_vec(), self.pixels.clone())
                };
                self.log.lock().unwrap().push(event);
                Ok(())
            }

            fn release_master(&mut self) -> io::Result<()> {
                self.log.lock().unwrap().push(Event::Release);
                Ok(())
            }
        }

        impl Drop for SlowDisplay {
            fn drop(&mut self) {
                self.log
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(Event::Dropped);
            }
        }

        fn submit(display: &mut impl DisplayBackend, n: u16) {
            display
                .present(&vec![Rgb565Pixel(n); WIDTH * HEIGHT], &[Clip::FULL])
                .unwrap();
        }

        #[test]
        fn drawing_overlaps_dma_and_preserves_order_clips_and_padding() {
            let (mut display, log) = SlowDisplay::start(Behavior::Flush);
            let mut frame = vec![Rgb565Pixel(0); WIDTH * HEIGHT];
            let mut draws = Vec::new();
            let start = Instant::now();
            for n in 2..=6 {
                let begin = Instant::now();
                thread::sleep(DRAW);
                frame.fill(Rgb565Pixel(n));
                let clips = [
                    Clip {
                        x1: 0,
                        x2: 1,
                        y1: 0,
                        y2: 1,
                    },
                    Clip {
                        x1: WIDTH as u16 - n,
                        y1: n,
                        x2: WIDTH as u16,
                        y2: n + 2,
                    },
                ];
                draws.push((begin, Instant::now(), clips));
                display.present(&frame, &clips).unwrap();
            }
            display.sync().unwrap();
            let elapsed = start.elapsed();
            let events = log.lock().unwrap();
            assert_eq!(events.len(), 5);
            let mut expected = vec![Rgb565Pixel(1); PITCH * HEIGHT];
            let mut overlaps = 0;
            for (i, event) in events.iter().enumerate() {
                let Event::Frame(begin, end, clips, pixels) = event else {
                    panic!("missing frame {i}")
                };
                if draws.iter().any(|(a, b, _)| a < end && b > begin) {
                    overlaps += 1;
                }
                assert_eq!(clips, &draws[i].2);
                let n = i + 2;
                let color = Rgb565Pixel(n as u16);
                expected[0] = color;
                for y in n..n + 2 {
                    expected[y * PITCH + WIDTH - n..y * PITCH + WIDTH].fill(color);
                }
                assert!(pixels == &expected, "incorrect pixels in frame {i}");
            }
            assert!(overlaps >= 2);
            assert!(
                elapsed < 5 * (DRAW + DMA) - DRAW,
                "five frames took {elapsed:?}"
            );
        }

        #[test]
        fn sync_waits_for_flush() {
            let (mut display, log) = SlowDisplay::start(Behavior::Flush);
            submit(&mut display, 2);
            display.sync().unwrap();
            assert!(matches!(log.lock().unwrap().as_slice(), [Event::Frame(..)]));
        }

        #[test]
        fn blank_discards_queued_frame_and_finishes_black() {
            let (mut display, log) = SlowDisplay::start(Behavior::Flush);
            submit(&mut display, 2);
            submit(&mut display, 3);
            display.blank_black().unwrap();
            assert!(matches!(log.lock().unwrap().last(), Some(Event::Black)));
            display.sync().unwrap();
            assert!(matches!(log.lock().unwrap().as_slice(),
                [Event::Frame(_, _, _, first), Event::Black] if first[0].0 == 2));
        }

        #[test]
        fn release_waits_for_last_queued_frame() {
            let (mut display, log) = SlowDisplay::start(Behavior::Flush);
            submit(&mut display, 2);
            submit(&mut display, 3);
            display.drop_master().unwrap();
            assert!(matches!(log.lock().unwrap().as_slice(),
                [Event::Frame(..), Event::Frame(_, _, _, last), Event::Release] if last[0].0 == 3));
        }

        #[test]
        fn flush_error_is_reported_once_by_sync_or_next_present() {
            let (mut display, _) = SlowDisplay::start(Behavior::Fail);
            submit(&mut display, 2);
            assert_eq!(
                display.sync().unwrap_err().to_string(),
                "simulated flush failure"
            );
            display.sync().unwrap();
            for clips in [&[][..], &[Clip::FULL][..]] {
                submit(&mut display, 3);
                drop(
                    display
                        .wait_while(|s| s.busy || !s.pending_clips.is_empty())
                        .unwrap(),
                );
                let err = display.present(&[], clips).unwrap_err();
                assert_eq!(err.to_string(), "simulated flush failure");
                display.sync().unwrap();
            }
        }

        #[test]
        fn worker_panic_wakes_waiters() {
            let (mut display, _) = SlowDisplay::start(Behavior::Panic);
            submit(&mut display, 2);
            assert_eq!(
                display.sync().unwrap_err().kind(),
                io::ErrorKind::BrokenPipe
            );
        }

        #[test]
        fn drop_joins_worker_and_releases_backend() {
            let (mut display, log) = SlowDisplay::start(Behavior::Flush);
            submit(&mut display, 2);
            submit(&mut display, 3);
            drop(display);
            assert!(matches!(
                log.lock().unwrap().as_slice(),
                [Event::Frame(..), Event::Dropped]
            ));
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::DrmDisplay;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::mem::size_of;
    use std::os::fd::AsRawFd;
    use std::ptr::NonNull;
    use std::time::Duration;

    // Linux drm_mode.h uses __u64 for user addresses, including on arm64.
    macro_rules! uapi {
        ($name:ident, $bytes:literal, $($field:ident: $ty:ty),* $(,)?) => {
            #[repr(C)]
            #[derive(Default, Copy, Clone)]
            struct $name { $($field: $ty),* }
            const _: () = assert!(size_of::<$name>() == $bytes);
        }
    }

    uapi!(CardRes, 64,
        fb_id_ptr:u64, crtc_id_ptr:u64, connector_id_ptr:u64, encoder_id_ptr:u64,
        count_fbs:u32, count_crtcs:u32, count_connectors:u32, count_encoders:u32,
        min_width:u32, max_width:u32, min_height:u32, max_height:u32);
    uapi!(ModeInfo, 68, clock:u32, hdisplay:u16, hsync_start:u16, hsync_end:u16,
        htotal:u16, hskew:u16, vdisplay:u16, vsync_start:u16, vsync_end:u16,
        vtotal:u16, vscan:u16, vrefresh:u32, flags:u32, kind:u32, name:[u8;32]);
    uapi!(GetConnector, 80, encoders_ptr:u64, modes_ptr:u64, props_ptr:u64,
        prop_values_ptr:u64, count_modes:u32, count_props:u32, count_encoders:u32,
        encoder_id:u32, connector_id:u32, connector_type:u32, connector_type_id:u32,
        connection:u32, mm_width:u32, mm_height:u32, subpixel:u32, pad:u32);
    uapi!(GetEncoder, 20, encoder_id:u32, encoder_type:u32, crtc_id:u32,
        possible_crtcs:u32, possible_clones:u32);
    uapi!(Crtc, 104, set_connectors_ptr:u64, count_connectors:u32, crtc_id:u32,
        fb_id:u32, x:u32, y:u32, gamma_size:u32, mode_valid:u32, mode:ModeInfo);
    uapi!(CreateDumb, 32, height:u32, width:u32, bpp:u32, flags:u32, handle:u32,
        pitch:u32, size:u64);
    uapi!(MapDumb, 16, handle:u32, pad:u32, offset:u64);
    uapi!(FbCmd, 28, fb_id:u32, width:u32, height:u32, pitch:u32, bpp:u32,
        depth:u32, handle:u32);
    uapi!(FbDirtyCmd, 24, fb_id:u32, flags:u32, color:u32, num_clips:u32, clips_ptr:u64);
    const _: () = assert!(size_of::<Clip>() == 8 && size_of::<Rgb565Pixel>() == 2);

    fn ioctl<T>(card: &File, nr: u8, arg: &mut T) -> io::Result<()> {
        // _IO('d', nr) for master control, _IOWR('d', nr, T) for mode commands.
        let mut req = 0x6400 | u32::from(nr);
        if size_of::<T>() != 0 {
            req |= 0xc000_0000 | ((size_of::<T>() as u32) << 16);
        }
        loop {
            // SAFETY: private callers use the matching C layout and retain
            // every pointed-to array until the synchronous ioctl returns.
            if unsafe { libc::ioctl(card.as_raw_fd(), req as _, arg as *mut T) } >= 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    struct Output {
        connector: u32,
        crtc: u32,
        mode: ModeInfo,
    }

    impl Output {
        fn fallback() -> Self {
            let w = WIDTH as u16;
            let h = HEIGHT as u16;
            let mut mode = ModeInfo {
                clock: 1,
                hdisplay: w,
                hsync_start: w,
                hsync_end: w,
                htotal: w,
                vdisplay: h,
                vsync_start: h,
                vsync_end: h,
                vtotal: h,
                vrefresh: 1,
                kind: 0x48,
                ..Default::default()
            };
            mode.name[..7].copy_from_slice(b"320x480");
            Self {
                connector: 31,
                crtc: 34,
                mode,
            }
        }

        fn probe(card: &File) -> Option<Self> {
            let mut res = CardRes::default();
            ioctl(card, 0xa0, &mut res).ok()?;
            let mut crtcs = vec![0u32; res.count_crtcs as usize];
            let mut ids = vec![0u32; res.count_connectors as usize];
            res.crtc_id_ptr = crtcs.as_mut_ptr() as u64;
            res.connector_id_ptr = ids.as_mut_ptr() as u64;
            // The kernel copies an array only if its count is sufficient.
            res.count_fbs = 0;
            res.count_encoders = 0;
            ioctl(card, 0xa0, &mut res).ok()?;
            let crtcs = crtcs.get(..res.count_crtcs as usize)?;
            ids.get(..res.count_connectors as usize)?
                .iter()
                .find_map(|&id| Self::connector(card, id, crtcs))
        }

        fn connector(card: &File, connector_id: u32, crtcs: &[u32]) -> Option<Self> {
            let mut conn = GetConnector {
                connector_id,
                ..Default::default()
            };
            ioctl(card, 0xa7, &mut conn).ok()?;
            if conn.connection != 1 || conn.count_modes == 0 {
                return None;
            }
            let mut encoders = vec![0u32; conn.count_encoders as usize];
            let mut modes = vec![ModeInfo::default(); conn.count_modes as usize];
            conn.encoders_ptr = encoders.as_mut_ptr() as u64;
            conn.modes_ptr = modes.as_mut_ptr() as u64;
            conn.count_props = 0;
            ioctl(card, 0xa7, &mut conn).ok()?;
            if conn.connection != 1 {
                return None;
            }
            let mode = *modes
                .get(..conn.count_modes as usize)?
                .iter()
                .find(|m| m.hdisplay as usize == WIDTH && m.vdisplay as usize == HEIGHT)?;
            let encoders = encoders.get(..conn.count_encoders as usize)?;
            let crtc = std::iter::once(conn.encoder_id)
                .chain(encoders.iter().copied())
                .filter(|&id| id != 0)
                .find_map(|encoder_id| {
                    let mut enc = GetEncoder {
                        encoder_id,
                        ..Default::default()
                    };
                    ioctl(card, 0xa6, &mut enc).ok()?;
                    if enc.crtc_id != 0 {
                        return Some(enc.crtc_id);
                    }
                    crtcs
                        .iter()
                        .take(32)
                        .enumerate()
                        .find_map(|(i, &id)| (enc.possible_crtcs & (1 << i) != 0).then_some(id))
                })
                .or_else(|| crtcs.first().copied())?;
            Some(Self {
                connector: connector_id,
                crtc,
                mode,
            })
        }
    }

    pub struct DrmDisplay {
        card: File,
        output: Output,
        fb_id: u32,
        mapping: NonNull<Rgb565Pixel>,
        bytes: usize,
        pitch: usize,
        active: bool,
    }

    // SAFETY: DrmDisplay exclusively owns the card fd and mapping. Ownership
    // moves once to the presentation thread, with no cross-thread access to either.
    unsafe impl Send for DrmDisplay {}

    impl DrmDisplay {
        pub fn open() -> io::Result<Self> {
            let card = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/dri/card0")?;
            let _ = ioctl(&card, 0x1e, &mut ());
            let output = Output::probe(&card).unwrap_or_else(Output::fallback);
            let mut dumb = CreateDumb {
                width: WIDTH as _,
                height: HEIGHT as _,
                bpp: 16,
                ..Default::default()
            };
            ioctl(&card, 0xb2, &mut dumb)?;
            if dumb.pitch < (WIDTH * 2) as u32
                || !dumb.pitch.is_multiple_of(2)
                || dumb.size < dumb.pitch as u64 * HEIGHT as u64
                || dumb.size > isize::MAX as u64
            {
                return Err(io::Error::other("invalid DRM RGB565 pitch or size"));
            }
            let mut fb = FbCmd {
                width: WIDTH as _,
                height: HEIGHT as _,
                pitch: dumb.pitch,
                bpp: 16,
                depth: 16,
                handle: dumb.handle,
                fb_id: 0,
            };
            ioctl(&card, 0xae, &mut fb)?;
            let mut map = MapDumb {
                handle: dumb.handle,
                ..Default::default()
            };
            ioctl(&card, 0xb3, &mut map)?;
            let bytes = dumb.size as usize;
            // SAFETY: MAP_DUMB supplied this device offset and CREATE_DUMB the size.
            let addr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    bytes,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    card.as_raw_fd(),
                    map.offset as _,
                )
            };
            if addr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            let mapping =
                NonNull::new(addr.cast()).ok_or_else(|| io::Error::other("null DRM mapping"))?;
            Ok(Self {
                card,
                output,
                fb_id: fb.fb_id,
                mapping,
                bytes,
                pitch: dumb.pitch as usize / 2,
                active: false,
            })
        }

        // Bind only once, after the first complete frame has been copied.
        fn activate(&mut self) -> io::Result<()> {
            for attempt in 0..15 {
                let mut set = Crtc {
                    set_connectors_ptr: (&self.output.connector as *const u32) as u64,
                    count_connectors: 1,
                    crtc_id: self.output.crtc,
                    fb_id: self.fb_id,
                    mode_valid: 1,
                    mode: self.output.mode,
                    ..Default::default()
                };
                let result = ioctl(&self.card, 0x1e, &mut ())
                    .and_then(|_| ioctl(&self.card, 0xa2, &mut set));
                match result {
                    Err(e)
                        if attempt < 14
                            && matches!(e.raw_os_error(), Some(libc::EACCES | libc::EBUSY)) =>
                    {
                        std::thread::sleep(Duration::from_millis(25))
                    }
                    other => return other,
                }
            }
            unreachable!()
        }
    }

    impl Framebuffer for DrmDisplay {
        fn pixels(&mut self) -> (&mut [Rgb565Pixel], usize) {
            // SAFETY: page-aligned mapping lives as long as self, exclusively
            // borrowed for this call. RGB565 accepts every 16-bit pattern.
            let pixels =
                unsafe { std::slice::from_raw_parts_mut(self.mapping.as_ptr(), self.bytes / 2) };
            (pixels, self.pitch)
        }

        fn flush(&mut self, clips: &[Clip]) -> io::Result<()> {
            if !self.active {
                self.activate()?;
                self.active = true;
            }
            let mut dirty = FbDirtyCmd {
                fb_id: self.fb_id,
                num_clips: clips.len() as _,
                clips_ptr: clips.as_ptr() as u64,
                ..Default::default()
            };
            ioctl(&self.card, 0xb1, &mut dirty)
        }

        fn release_master(&mut self) -> io::Result<()> {
            ioctl(&self.card, 0x1f, &mut ())?;
            // Closing the fd while QPIC still scans our FB unprepares the panel.
            // Observe the replacement directly, allowing 3 s for a failed boot.
            for _ in 0..120 {
                let mut cur = Crtc {
                    crtc_id: self.output.crtc,
                    ..Default::default()
                };
                if ioctl(&self.card, 0xa1, &mut cur).is_ok()
                    && cur.fb_id != 0
                    && cur.fb_id != self.fb_id
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(())
        }
    }

    impl Drop for DrmDisplay {
        fn drop(&mut self) {
            // SAFETY: the mapping is owned by this object and unmapped once.
            unsafe {
                libc::munmap(self.mapping.as_ptr().cast(), self.bytes);
            }
            // Closing card releases the framebuffer and GEM handle.
        }
    }
}

#[cfg(test)]
pub struct MemoryDisplay {
    frame: Vec<Rgb565Pixel>,
    pub flushes: usize,
}

#[cfg(test)]
impl MemoryDisplay {
    pub fn new() -> Self {
        Self {
            frame: vec![Rgb565Pixel(1); (WIDTH + 8) * HEIGHT],
            flushes: 0,
        }
    }

    pub fn pixels(&mut self) -> (&mut [Rgb565Pixel], usize) {
        (&mut self.frame, WIDTH + 8)
    }
}

#[cfg(test)]
impl Framebuffer for MemoryDisplay {
    fn pixels(&mut self) -> (&mut [Rgb565Pixel], usize) {
        self.pixels()
    }

    fn flush(&mut self, _: &[Clip]) -> io::Result<()> {
        self.flushes += 1;
        Ok(())
    }
}

#[test]
fn clipped_dirty_rect_respects_pitch_and_exclusive_end() {
    let mut display = MemoryDisplay::new();
    let frame = vec![Rgb565Pixel(123); WIDTH * HEIGHT];
    let clip = Clip::new(
        slint::PhysicalPosition::new(318, 2),
        slint::PhysicalSize::new(10, 2),
    )
    .unwrap();
    display.present(&frame, &[clip]).unwrap();
    assert_eq!(display.frame.iter().filter(|p| p.0 == 123).count(), 4);
    assert_eq!(display.frame[3 * (WIDTH + 8) + 319].0, 123);
    assert_eq!(display.frame[3 * (WIDTH + 8) + 320].0, 1);
    display.drop_master().unwrap();
}
