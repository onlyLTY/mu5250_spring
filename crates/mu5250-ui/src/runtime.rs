//! One poll loop for evdev, signals, IPC and the next frame or sleep deadline.
use crate::{
    controller::Controller,
    drm::{DisplayBackend, DrmDisplay, PipelinedDisplay},
    input::{boottime, Devices, Input, Press},
    ipc_client::{Client, Update},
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

// 从绘制起点计时，提交较快时留出 8 ms 收集触控事件、避免空转。配合
// PipelinedDisplay 单槽 TE 硬件背压，8 ms 较 12 ms 为重页绘制与手指拖动
// 留出更充裕的余量，防止错过 16.5 ms 刷新周期；超过 8 ms 直接进入下一轮。
const FRAME_FLOOR: Duration = Duration::from_millis(8);
const STAGE: &str = "/tmp/.mu5250-boot-stage";
const POWER_ON: &str = "/tmp/.mu5250-charger-poweron";
const BATTERY: &str = "/sys/class/power_supply/battery";

fn next_frame_schedule(
    tick: Instant,
    now: Instant,
    presented: bool,
    animating: bool,
) -> (Instant, Option<Duration>) {
    let next_frame = if presented { tick + FRAME_FLOOR } else { tick };
    let wakeup = animating.then(|| next_frame.saturating_duration_since(now));
    (next_frame, wakeup)
}

fn boot_timer(clock: libc::clockid_t) -> io::Result<File> {
    // SAFETY: timerfd_create creates an owned file descriptor on success.
    let fd = unsafe { libc::timerfd_create(clock, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is uniquely owned and was checked above.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn arm(timer: &File, deadline: Option<Duration>) -> io::Result<()> {
    let t = deadline.unwrap_or_default();
    let spec = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: libc::timespec {
            tv_sec: t.as_secs() as _,
            tv_nsec: t.subsec_nanos() as _,
        },
    };
    // SAFETY: valid descriptor, fully initialized spec, no old value requested.
    if unsafe {
        libc::timerfd_settime(
            timer.as_raw_fd(),
            libc::TFD_TIMER_ABSTIME,
            &spec,
            std::ptr::null_mut(),
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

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
    mut display: impl DisplayBackend,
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
            screen.ui.set_stage("已就绪".into());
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
            display.sync()?;
            hardware.brightness(ScreenConfig::default().brightness_percent)?;
            first = false;
        }
        wait_readable(
            &[signals.as_raw_fd()],
            Some(FRAME_FLOOR.saturating_sub(now.elapsed())),
        )?;
    }
}

pub fn run(opts: Options) -> Result<()> {
    // 尽力提高主渲染线程调度优先级，避免在 3.5 ms TE 窗口内被后台进程抢占；失败静默忽略。
    // SAFETY: Linux 上 PRIO_PROCESS + who=0 仅作用于当前线程（NPTL per-TID nice）。
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -10) };
    let mut signals = signals()?;
    let mut screen = Screen::new()?;
    let mut display = PipelinedDisplay::new(DrmDisplay::open()?)?;
    let mut hardware = Hardware::new(Path::new("/sys"));
    if opts.mode == Mode::Bootsplash {
        return splash(screen, display, hardware, signals);
    }
    let mut devices = Devices::scan()?;
    let charger = opts.mode == Mode::Charger;
    let mut timer = boot_timer(libc::CLOCK_BOOTTIME)?;
    // BOOTTIME 计入挂起时间。具备 CAP_WAKE_ALARM 时同时唤醒挂起中的 SoC。
    let mut alarm = boot_timer(libc::CLOCK_BOOTTIME_ALARM).ok();
    let mut fds = vec![signals.as_raw_fd(), timer.as_raw_fd()];
    if let Some(fd) = &alarm {
        fds.push(fd.as_raw_fd());
    }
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
    let mut clock_refresh = start;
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
                if let Update::Event(mu5250_proto::IpcEvent::ScreenControl {
                    power_on: Some(on),
                    ..
                }) = &update
                {
                    inputs.push(Input::Screen(*on));
                }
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
                Some(Input::Screen(on)) => Event::SetPower(on),
                Some(Input::DoubleTap) => Event::DoubleTap,
                // Ignore contacts accompanying DT2W until the restored frame is visible.
                Some(Input::Pointer(ev)) if awake && !restore && !charger => {
                    screen.dispatch_pointer(ev);
                    Event::Activity
                }
                Some(Input::Pointer(_)) => continue,
                None => Event::Tick,
            };
            if let Some(state) = power.update(event, now) {
                arm(&timer, power.deep_deadline())?;
                if let Some(fd) = &alarm {
                    arm(fd, power.deep_deadline())?;
                }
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
                    clock_refresh = Instant::now();
                } else {
                    screen.dispatch_pointer(WindowEvent::PointerExited);
                    screen.ui.set_confirm(-1);
                    screen.ui.set_powerbank_confirm(false);
                    screen.ui.set_apn_picker(false);
                    screen.ui.set_sms_open(-1);
                    screen.ui.set_block_confirm_index(-1);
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
            if let Some(delay) = controller.tick(&screen.ui, tick) {
                schedule(delay);
            }
            if restore || tick >= next_frame {
                if !charger && tick >= clock_refresh {
                    model::update_clock(&screen.ui);
                    clock_refresh = tick + Duration::from_secs(1);
                }
                if charger {
                    if tick >= battery_refresh {
                        let (level, watts) = special::battery(Path::new(BATTERY));
                        model::set_battery(&screen.ui, level, None, watts);
                        screen.ui.set_progress(level.unwrap_or(0).into());
                        battery_refresh = tick + Duration::from_secs(1);
                    }
                    screen
                        .ui
                        .set_phase((start.elapsed().as_secs_f32() / 1.4).fract());
                }
                let clips = screen.draw(restore);
                display.present(&screen.frame, &clips)?;
                if restore {
                    display.sync()?;
                }
                hardware.brightness(screen.ui.get_brightness() as u8)?;
                restore = false;
                let (deadline, wakeup) = next_frame_schedule(
                    tick,
                    Instant::now(),
                    !clips.is_empty(),
                    charger || screen.window.has_active_animations(),
                );
                next_frame = deadline;
                if let Some(delay) = wakeup {
                    schedule(delay);
                }
            } else {
                schedule(next_frame - tick);
            }
            if let Some(timer) = duration_until_next_timer_update() {
                schedule(timer);
            }
        }
        inputs = devices.wait(timeout, &fds)?;
        for fd in std::iter::once(&mut timer).chain(alarm.iter_mut()) {
            match fd.read(&mut [0; 8]) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn boottime_timer_wakes_poll_and_can_be_disarmed() {
        let mut timer = boot_timer(libc::CLOCK_BOOTTIME).unwrap();
        let fds = [timer.as_raw_fd()];
        arm(&timer, Some(boottime() + Duration::from_millis(10))).unwrap();
        assert!(wait_readable(&fds, Some(Duration::from_secs(1))).unwrap()[0]);
        let mut value = [0; 8];
        timer.read_exact(&mut value).unwrap();
        assert_eq!(u64::from_ne_bytes(value), 1);
        arm(&timer, None).unwrap();
        assert!(!wait_readable(&fds, Some(Duration::ZERO)).unwrap()[0]);
    }

    #[test]
    fn te_synced_present_schedules_zero_delay_without_phase_drift() {
        let tick = Instant::now();
        for present_cost in [
            Duration::from_micros(16_515),
            Duration::from_micros(13_500),
            Duration::from_millis(10),
            FRAME_FLOOR,
        ] {
            let (next_frame, wakeup) = next_frame_schedule(tick, tick + present_cost, true, true);
            assert_eq!(next_frame, tick + FRAME_FLOOR);
            assert_eq!(wakeup, Some(Duration::ZERO));
        }
    }

    #[test]
    fn nonblocking_present_keeps_frame_floor_to_avoid_busy_loop() {
        assert_eq!(FRAME_FLOOR, Duration::from_millis(8));
        let tick = Instant::now();
        let (next_frame, wakeup) = next_frame_schedule(tick, tick, true, true);
        assert_eq!(next_frame, tick + FRAME_FLOOR);
        assert_eq!(wakeup, Some(FRAME_FLOOR));

        for elapsed in [Duration::from_millis(3), Duration::from_millis(7)] {
            let (next_frame, wakeup) = next_frame_schedule(tick, tick + elapsed, true, true);
            assert_eq!(next_frame, tick + FRAME_FLOOR);
            assert_eq!(wakeup, Some(FRAME_FLOOR - elapsed));
        }

        let (next_frame, wakeup) = next_frame_schedule(tick, tick, true, false);
        assert_eq!(next_frame, tick + FRAME_FLOOR);
        assert_eq!(wakeup, None);
    }

    #[test]
    fn empty_clips_do_not_delay_subsequent_touch_redraw() {
        let tick = Instant::now();
        let (next_frame, wakeup) =
            next_frame_schedule(tick, tick + Duration::from_micros(200), false, false);
        assert_eq!(next_frame, tick);
        assert_eq!(wakeup, None);

        let touch_tick = tick + Duration::from_millis(1);
        assert!(touch_tick >= next_frame);
    }
}
