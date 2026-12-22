//! One poll loop for evdev, signals, IPC and the next frame or sleep deadline.
use crate::{
    controller::Controller,
    drm::{DisplayBackend, DrmDisplay},
    input::{boottime, Devices, Input, Press},
    ipc_client::Client,
    model,
    power::{Event, Hardware, Power, State},
    special, wait_readable, Mode, Options, Screen,
};
use anyhow::Result;
use mu5250_proto::config::ScreenConfig;
use slint::platform::{
    duration_until_next_timer_update, update_timers_and_animations, WindowEvent,
};
use std::{
    cell::RefCell,
    fs::{self, File},
    io::{self, Read},
    os::fd::{AsRawFd, FromRawFd},
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

const FRAME: Duration = Duration::from_nanos(1_000_000_000 / 60);
const STAGE: &str = "/tmp/.mu5250-boot-stage";
const POWER_ON: &str = "/tmp/.mu5250-charger-poweron";
const BATTERY: &str = "/sys/class/power_supply/battery";

fn signals() -> io::Result<File> {
    // SAFETY: the signal set is initialized before use. Block signals before
    // spawning the IPC worker so the main thread can consume them via poll.
    unsafe {
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        for s in [libc::SIGINT, libc::SIGTERM, libc::SIGUSR1] {
            libc::sigaddset(&mut mask, s);
        }
        let err = libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut());
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err));
        }
        let fd = libc::signalfd(-1, &mask, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_fd(fd))
    }
}

fn signal(file: &mut File) -> io::Result<Option<i32>> {
    let mut data = [0u8; std::mem::size_of::<libc::signalfd_siginfo>()];
    match file.read(&mut data) {
        Ok(n) if n == data.len() => Ok(Some(i32::from_ne_bytes(data[..4].try_into().unwrap()))),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e),
        _ => Err(io::Error::other("short signalfd record")),
    }
}

fn splash(
    mut screen: Screen,
    mut display: DrmDisplay,
    mut hardware: Hardware,
    mut signals: File,
) -> Result<()> {
    screen.ui.set_screen(1);
    let start = Instant::now();
    let mut refresh = start;
    let mut first = true;
    loop {
        let now = Instant::now();
        let handoff = match signal(&mut signals)? {
            Some(libc::SIGUSR1) => true,
            Some(_) => return Ok(()),
            None => false,
        };
        if handoff {
            screen.ui.set_progress(100);
            screen.ui.set_stage("Ready".into());
        } else if now >= refresh {
            if let Some((n, label)) = fs::read_to_string(STAGE)
                .ok()
                .and_then(|s| special::stage(&s))
            {
                screen.ui.set_progress(n);
                screen.ui.set_stage(label);
            }
            refresh = now + Duration::from_millis(100);
        }
        screen
            .ui
            .set_phase((start.elapsed().as_secs_f32() / 1.35).fract());
        update_timers_and_animations();
        let clips = screen.draw(first);
        display.present(&screen.frame, &clips)?;
        if handoff {
            return Ok(display.drop_master()?);
        }
        if first {
            hardware.brightness(ScreenConfig::default().brightness_percent)?;
            first = false;
        }
        wait_readable(
            &[signals.as_raw_fd()],
            Some(FRAME.saturating_sub(now.elapsed())),
        )?;
    }
}

pub fn run(opts: Options) -> Result<()> {
    let mut signals = signals()?;
    let mut screen = Screen::new()?;
    let mut display = DrmDisplay::open()?;
    let mut hardware = Hardware::new(Path::new("/sys"));
    if opts.mode == Mode::Bootsplash {
        return splash(screen, display, hardware, signals);
    }
    let mut devices = Devices::scan()?;
    let charger = opts.mode == Mode::Charger;
    let mut fds = vec![signals.as_raw_fd()];
    let client = if charger {
        screen.ui.set_screen(2);
        None
    } else {
        let client = Client::connect(opts.socket)?;
        fds.push(client.fd());
        Some(client)
    };
    let actions = Rc::new(RefCell::new(Vec::new()));
    let callbacks = actions.clone();
    screen
        .ui
        .on_action(move |a, n| callbacks.borrow_mut().push((a, n)));
    let settings = ScreenConfig::default();
    screen.ui.set_brightness(settings.brightness_percent.into());
    screen.ui.set_timeout(settings.timeout_secs as i32);
    let mut controller = Controller::default();
    let mut power = Power::new(boottime(), settings.timeout_secs);
    hardware.enter(State::Awake, &mut display)?;
    let start = Instant::now();
    let mut battery_refresh = start;
    let mut next_frame = start;
    let mut restore = true;
    let mut inputs = vec![];
    loop {
        if let Some(libc::SIGINT | libc::SIGTERM) = signal(&mut signals)? {
            return Ok(());
        }
        let now = boottime();
        if let Some(client) = &client {
            for update in client.drain() {
                for req in controller.update(&screen.ui, update) {
                    client.request(req)?;
                }
            }
        }
        for input in inputs.drain(..).map(Some).chain([None]) {
            let awake = power.state == State::Awake;
            let event = match input {
                Some(Input::Power(Press::Long)) if charger => {
                    fs::write(POWER_ON, b"1\n")?;
                    return Ok(());
                }
                Some(Input::Power(Press::Long)) if awake => {
                    screen.ui.set_confirm(2);
                    Event::Activity
                }
                Some(Input::Power(_)) => Event::Power,
                Some(Input::DoubleTap) => Event::DoubleTap,
                // Ignore contacts accompanying DT2W until the restored frame is visible.
                Some(Input::Pointer(ev)) if awake && !restore && !charger => {
                    screen.window.dispatch_event(ev);
                    Event::Activity
                }
                Some(Input::Pointer(_)) => continue,
                None => Event::Tick,
            };
            if let Some(state) = power.update(event, now) {
                hardware.enter(state, &mut display)?;
                restore = state == State::Awake;
                if let Some(client) = &client {
                    if state != State::DeepSleep {
                        for req in controller.sleep(&screen.ui, !restore) {
                            client.request(req)?;
                        }
                    }
                }
                if restore {
                    battery_refresh = Instant::now();
                } else {
                    screen.window.dispatch_event(WindowEvent::PointerExited);
                    screen.ui.set_confirm(-1);
                }
            }
        }
        if let Some(client) = &client {
            for (a, n) in actions.borrow_mut().drain(..) {
                if let Some(req) = controller.action(&screen.ui, a, n) {
                    client.request(req)?;
                }
            }
            power.timeout_secs = screen.ui.get_timeout() as u32;
        }
        let awake = power.state == State::Awake;
        let mut timeout = power.remaining(boottime());
        let mut schedule = |delay| timeout = Some(timeout.unwrap_or(Duration::MAX).min(delay));
        if awake {
            update_timers_and_animations();
            let tick = Instant::now();
            if let Some(end) = controller.toast_expiry {
                if tick >= end {
                    screen.ui.set_toast("".into());
                    controller.toast_expiry = None;
                } else {
                    schedule(end - tick);
                }
            }
            if restore || tick >= next_frame {
                if charger {
                    if tick >= battery_refresh {
                        let (level, watts) = special::battery(Path::new(BATTERY));
                        model::set_battery(&screen.ui, level, watts);
                        screen.ui.set_progress(level.unwrap_or(0).into());
                        battery_refresh = tick + Duration::from_secs(1);
                    }
                    screen
                        .ui
                        .set_phase((start.elapsed().as_secs_f32() / 1.4).fract());
                }
                let clips = screen.draw(restore);
                display.present(&screen.frame, &clips)?;
                hardware.brightness(screen.ui.get_brightness() as u8)?;
                restore = false;
                next_frame = tick + FRAME;
                if charger || screen.window.has_active_animations() {
                    schedule(next_frame.saturating_duration_since(Instant::now()));
                }
            } else {
                schedule(next_frame - tick);
            }
            if let Some(timer) = duration_until_next_timer_update() {
                schedule(timer);
            }
        }
        inputs = devices.wait(timeout, &fds)?;
    }
}
