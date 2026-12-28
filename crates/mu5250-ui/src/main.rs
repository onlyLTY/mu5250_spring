#[cfg(any(test, target_os = "linux"))]
mod controller;
mod drm;
mod graphics;
#[cfg(any(test, target_os = "linux"))]
mod input;
#[cfg(any(test, target_os = "linux"))]
mod ipc_client;
mod model;
#[cfg(any(test, target_os = "linux"))]
mod power;
#[cfg(target_os = "linux")]
mod runtime;
#[cfg(any(test, target_os = "linux"))]
mod special;
#[cfg(test)]
mod tests;
mod wallpaper;

use anyhow::{bail, ensure, Result};
use drm::{Clip, HEIGHT, WIDTH};
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, RenderingRotation, RepaintBufferType, Rgb565Pixel,
};
#[cfg(any(test, target_os = "linux"))]
use slint::platform::WindowEvent;
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint::ComponentHandle;
use std::{
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

slint::include_modules!();

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Main,
    Bootsplash,
    Charger,
    Bench,
}

struct Options {
    mode: Mode,
    socket: PathBuf,
}

fn options(args: impl IntoIterator<Item = String>) -> Result<Options> {
    let mut mode = Mode::Main;
    let mut socket = PathBuf::from(mu5250_proto::ipc::SOCKET_PATH);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let next = match arg.as_str() {
            "--socket" => {
                let Some(path) = args.next() else {
                    bail!("missing --socket path")
                };
                ensure!(
                    !path.is_empty() && !path.starts_with("--"),
                    "invalid socket path"
                );
                socket = path.into();
                continue;
            }
            "--bootsplash" => Mode::Bootsplash,
            "--charger" => Mode::Charger,
            "--bench" => Mode::Bench,
            "--help" | "-h" => {
                println!("mu5250-ui [--socket <path>] [--bootsplash | --charger | --bench]");
                std::process::exit(0);
            }
            _ => bail!("unknown argument: {arg}"),
        };
        ensure!(mode == Mode::Main, "choose one display mode");
        mode = next;
    }
    Ok(Options { mode, socket })
}

struct Display(Rc<MinimalSoftwareWindow>);

impl Platform for Display {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

#[cfg(any(test, target_os = "linux"))]
const GESTURE_LOCK_PX: f32 = 12.0;
#[cfg(any(test, target_os = "linux"))]
const SWIPE_THRESHOLD_PX: f32 = 36.0;
#[cfg(any(test, target_os = "linux"))]
const EDGE_BACK_START_MAX_X: f32 = 36.0;
#[cfg(any(test, target_os = "linux"))]
const EDGE_BACK_THRESHOLD_PX: f32 = 40.0;

#[cfg(any(test, target_os = "linux"))]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum GestureAxis {
    #[default]
    Undecided,
    Horizontal,
    Vertical,
}

#[cfg(any(test, target_os = "linux"))]
#[derive(Default)]
struct SwipeState {
    start: Option<slint::LogicalPosition>,
    axis: GestureAxis,
    swiped: bool,
    cancelled_click: bool,
}

struct Screen {
    window: Rc<MinimalSoftwareWindow>,
    ui: MainWindow,
    frame: Vec<Rgb565Pixel>,
    #[cfg(any(test, target_os = "linux"))]
    swipe: SwipeState,
}

impl Screen {
    fn new() -> Result<Self> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        slint::platform::set_platform(Box::new(Display(window.clone())))?;
        let ui = MainWindow::new()?;
        let theme = wallpaper::apply(&ui, 0);
        ui.set_waveform(wallpaper::WaveformHistory::default().render(theme.accent));
        ui.set_traffic_chart(graphics::render_traffic_chart(&[], theme.accent));
        ui.set_wifi_qr(graphics::render_wifi_qr("MU5250", None));
        ui.set_clock(model::current_clock());
        window.set_size(slint::PhysicalSize::new(WIDTH as _, HEIGHT as _));
        ui.show()?;
        Ok(Self {
            window,
            ui,
            frame: vec![Rgb565Pixel(0); WIDTH * HEIGHT],
            #[cfg(any(test, target_os = "linux"))]
            swipe: SwipeState::default(),
        })
    }

    #[cfg(any(test, target_os = "linux"))]
    fn modal_open(&self) -> bool {
        self.ui.get_confirm() >= 0
            || self.ui.get_powerbank_confirm()
            || self.ui.get_apn_picker()
            || self.ui.get_sms_open() >= 0
            || self.ui.get_block_confirm_index() >= 0
    }

    #[cfg(any(test, target_os = "linux"))]
    fn gesture_allowed(&self) -> bool {
        self.ui.get_screen() == 0 && !self.modal_open()
    }

    #[cfg(any(test, target_os = "linux"))]
    fn try_complete_horizontal_swipe(&self, start: slint::LogicalPosition, dx: f32) -> bool {
        let subpage = self.ui.get_subpage();
        if subpage == 0 && dx.abs() >= SWIPE_THRESHOLD_PX {
            let tab = self.ui.get_tab();
            let next = if dx < 0.0 {
                (tab + 1).min(2)
            } else {
                (tab - 1).max(0)
            };
            self.ui.set_tab(next);
            return true;
        }
        if subpage > 0 && start.x < EDGE_BACK_START_MAX_X && dx >= EDGE_BACK_THRESHOLD_PX {
            self.ui.invoke_go_back();
            return true;
        }
        false
    }

    /// Dispatches pointer events with early axis locking (>12px) to prevent accidental clicks:
    /// 1) Horizontal swipes (>=36px) on main screens (subpage == 0) switch tabs 0..=2.
    /// 2) Left-edge right swipes (start.x < 36px, dx >= 40px) on subpages (subpage > 0) pop back.
    /// 3) Any locked horizontal drag (or vertical drag on non-scrollable Tab 0) cancels the
    ///    underlying click immediately via PointerExited and drops subsequent PointerReleased.
    #[cfg(any(test, target_os = "linux"))]
    fn dispatch_pointer(&mut self, ev: WindowEvent) -> bool {
        match ev {
            WindowEvent::PointerPressed { position, .. } => {
                self.swipe = SwipeState {
                    start: self.gesture_allowed().then_some(position),
                    ..SwipeState::default()
                };
                self.window.dispatch_event(ev);
                false
            }
            WindowEvent::PointerMoved { position } => {
                if self.swipe.swiped {
                    return false;
                }
                if let Some(start) = self.swipe.start {
                    if self.gesture_allowed() {
                        let dx = position.x - start.x;
                        let dy = position.y - start.y;
                        if self.swipe.axis == GestureAxis::Undecided {
                            if dx.abs() >= GESTURE_LOCK_PX && dx.abs() >= dy.abs() * 0.85 {
                                self.swipe.axis = GestureAxis::Horizontal;
                                self.swipe.cancelled_click = true;
                                self.window.dispatch_event(WindowEvent::PointerExited);
                            } else if dy.abs() >= GESTURE_LOCK_PX && dy.abs() > dx.abs() {
                                self.swipe.axis = GestureAxis::Vertical;
                                if self.ui.get_subpage() == 0 && self.ui.get_tab() == 0 {
                                    self.swipe.cancelled_click = true;
                                    self.window.dispatch_event(WindowEvent::PointerExited);
                                }
                            }
                        }
                        if self.swipe.axis == GestureAxis::Horizontal
                            && self.try_complete_horizontal_swipe(start, dx)
                        {
                            self.swipe.swiped = true;
                            self.swipe.start = None;
                            return true;
                        }
                        if self.swipe.cancelled_click {
                            return false;
                        }
                    } else {
                        self.swipe.start = None;
                    }
                }
                self.window.dispatch_event(ev);
                false
            }
            WindowEvent::PointerReleased { position, .. } => {
                let SwipeState {
                    start,
                    axis,
                    swiped,
                    cancelled_click,
                } = std::mem::take(&mut self.swipe);
                if swiped || cancelled_click {
                    return false;
                }
                if axis == GestureAxis::Undecided {
                    if let Some(start) = start {
                        let dx = position.x - start.x;
                        let dy = position.y - start.y;
                        if dx.abs() >= GESTURE_LOCK_PX && dx.abs() >= dy.abs() * 0.85 {
                            self.window.dispatch_event(WindowEvent::PointerExited);
                            if self.gesture_allowed() {
                                return self.try_complete_horizontal_swipe(start, dx);
                            }
                            return false;
                        }
                        if dy.abs() >= GESTURE_LOCK_PX
                            && dy.abs() > dx.abs()
                            && self.gesture_allowed()
                            && self.ui.get_subpage() == 0
                            && self.ui.get_tab() == 0
                        {
                            self.window.dispatch_event(WindowEvent::PointerExited);
                            return false;
                        }
                    }
                }
                self.window.dispatch_event(ev);
                false
            }
            WindowEvent::PointerExited => {
                self.swipe = SwipeState::default();
                self.window.dispatch_event(ev);
                false
            }
            other => {
                self.window.dispatch_event(other);
                false
            }
        }
    }

    fn draw(&mut self, full: bool) -> Vec<Clip> {
        if full {
            self.window.request_redraw();
        }
        let mut clips = vec![];
        self.window.draw_if_needed(|renderer| {
            renderer.set_rendering_rotation(RenderingRotation::Rotate180);
            renderer.set_repaint_buffer_type(if full {
                RepaintBufferType::NewBuffer
            } else {
                RepaintBufferType::ReusedBuffer
            });
            let region = renderer.render(&mut self.frame, WIDTH);
            // Slint's physical region already accounts for rotation.
            clips.extend(region.iter().filter_map(|(pos, size)| Clip::new(pos, size)));
        });
        clips
    }

    /// Bench/preview helper: 0..=2 main tabs, 3 = bootsplash, 4 = charger.
    fn page(&self, index: i32) {
        self.ui.set_subpage(0);
        self.ui.set_subpage_prev(-1);
        if index <= 2 {
            self.ui.set_screen(0);
            self.ui.set_tab(index.clamp(0, 2));
        } else {
            self.ui.set_screen((index - 2).clamp(1, 2));
        }
    }

    fn bench(&mut self) -> Result<()> {
        model::sample(&self.ui);
        let mut samples = Vec::with_capacity(60);
        for i in 0..60 {
            let slot = i / 10;
            if slot < 3 {
                self.page(slot);
            } else if slot == 3 {
                self.ui.set_screen(0);
                self.ui.set_subpage(2);
            } else if slot == 4 {
                self.page(3);
            } else {
                self.page(4);
            }
            self.ui.set_phase((i % 10) as f32 / 10.);
            slint::platform::update_timers_and_animations();
            let start = Instant::now();
            let clips = self.draw(true);
            samples.push(start.elapsed());
            ensure!(clips == [Clip::FULL], "incomplete full frame");
            std::hint::black_box(&self.frame);
        }
        samples.sort_unstable();
        let mean = samples.iter().sum::<Duration>() / 60;
        let ms = |d: Duration| d.as_secs_f64() * 1000.;
        println!(
            "320x480 RGB565, 60 full frames (6 screens): mean {:.3} ms, p95 {:.3} ms, max {:.3} ms, {:.1} fps",
            ms(mean),
            ms(samples[56]),
            ms(samples[59]),
            1. / mean.as_secs_f64()
        );
        Ok(())
    }
}

#[cfg(any(test, target_os = "linux"))]
fn wait_readable(
    fds: &[std::os::fd::RawFd],
    delay: Option<Duration>,
) -> std::io::Result<Vec<bool>> {
    let mut polls: Vec<_> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // SAFETY: the vector provides one initialized pollfd per descriptor.
    // ppoll accepts a sub-millisecond timeout for the 16.67 ms frame clock.
    #[cfg(target_os = "linux")]
    let n = {
        let timeout = delay.map(|d| libc::timespec {
            tv_sec: d.as_secs() as _,
            tv_nsec: d.subsec_nanos() as _,
        });
        unsafe {
            libc::ppoll(
                polls.as_mut_ptr(),
                polls.len() as _,
                timeout
                    .as_ref()
                    .map_or(std::ptr::null(), std::ptr::from_ref),
                std::ptr::null(),
            )
        }
    };
    #[cfg(not(target_os = "linux"))]
    let timeout = delay.map_or(-1, |d| {
        d.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
    });
    #[cfg(not(target_os = "linux"))]
    let n = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as _, timeout) };
    if n < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    Ok(polls.iter().map(|p| p.revents != 0).collect())
}

fn main() -> Result<()> {
    let opts = options(std::env::args().skip(1))?;
    if opts.mode == Mode::Bench {
        return Screen::new()?.bench();
    }
    #[cfg(target_os = "linux")]
    {
        runtime::run(opts)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut screen = Screen::new()?;
        match opts.mode {
            Mode::Bootsplash => screen.page(3),
            Mode::Charger => screen.page(4),
            _ => {}
        }
        ensure!(!screen.draw(true).is_empty(), "empty frame");
        println!(
            "mu5250-ui: {:?} 320x480 offline preview (Linux DRM required for live UI, socket {})",
            opts.mode,
            opts.socket.display()
        );
        Ok(())
    }
}
