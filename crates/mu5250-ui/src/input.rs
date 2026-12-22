//! Decode complete evdev reports before dispatching a single Slint pointer.
use crate::drm::{HEIGHT, WIDTH};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::LogicalPosition;
use std::collections::BTreeMap;
use std::time::Duration;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const KEY_POWER: u16 = 116;
const KEY_WAKEUP: u16 = 143;
const BTN_TOUCH: u16 = 0x14a;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const LONG: Duration = Duration::from_millis(1200);

#[derive(Debug, PartialEq, Eq)]
pub enum Press {
    Short,
    Long,
}

#[derive(Debug)]
pub enum Input {
    Power(Press),
    #[cfg(target_os = "linux")]
    Screen(bool),
    DoubleTap,
    Pointer(WindowEvent),
}

#[derive(Default)]
struct PowerKey {
    down: Option<Duration>,
}

impl PowerKey {
    fn key(&mut self, value: i32, stamp: Duration) -> Option<Press> {
        match value {
            1 => {
                self.down.get_or_insert(stamp);
                None
            }
            0 => {
                let elapsed = stamp.checked_sub(self.down.take()?)?;
                Some(if elapsed >= LONG {
                    Press::Long
                } else {
                    Press::Short
                })
            }
            _ => None, // kernel autorepeat
        }
    }

    fn remaining(&self, now: Duration) -> Option<Duration> {
        Some((self.down? + LONG).saturating_sub(now))
    }

    // Always drain queued releases first. The loop may have stalled for longer
    // than LONG even though the user pressed for only a few milliseconds.
    fn held(&mut self, now: Duration) -> Option<Press> {
        if self.remaining(now)?.is_zero() {
            self.down = None;
            return Some(Press::Long);
        }
        None
    }
}

#[derive(Clone, Copy)]
struct Axis(i32, i32);

impl Axis {
    fn flipped(self, value: i32, size: usize) -> f32 {
        let span = i64::from(self.1) - i64::from(self.0);
        let value = i64::from(value.clamp(self.0, self.1)) - i64::from(self.0);
        let max = (size - 1) as i64;
        (max - value * max / span) as f32
    }
}

#[derive(Default)]
struct Contact {
    id: Option<i32>,
    x: Option<i32>,
    y: Option<i32>,
}

struct Touch {
    mt: bool,
    x: Axis,
    y: Axis,
    slot: i32,
    slots: BTreeMap<i32, Contact>,
    pointer: Option<(i32, i32, LogicalPosition)>,
    wait_for_lift: bool,
    dropped: bool,
}

impl Touch {
    fn new(mt: bool, x: Axis, y: Axis) -> Self {
        Self {
            mt,
            x,
            y,
            slot: 0,
            slots: BTreeMap::new(),
            pointer: None,
            wait_for_lift: false,
            dropped: false,
        }
    }

    fn event(&mut self, kind: u16, code: u16, value: i32, out: &mut Vec<Input>) {
        if self.dropped {
            self.dropped = (kind, code) != (EV_SYN, 0);
            return;
        }
        match (kind, code) {
            (EV_SYN, 0) => self.report(out),
            (EV_SYN, 3) => {
                // SYN_DROPPED: cancel the gesture, discard the partial packet
                self.slots.clear();
                self.slot = 0;
                self.wait_for_lift = false;
                self.dropped = true;
                if self.pointer.take().is_some() {
                    out.push(Input::Pointer(WindowEvent::PointerExited));
                }
            }
            (EV_KEY, KEY_POWER | KEY_WAKEUP) if value == 1 => out.push(Input::DoubleTap),
            (EV_ABS, ABS_MT_SLOT) if self.mt => self.slot = value,
            _ => {
                let point = self.slots.entry(self.slot).or_default();
                match (self.mt, kind, code) {
                    (true, EV_ABS, ABS_MT_TRACKING_ID) => point.id = (value >= 0).then_some(value),
                    (true, EV_ABS, ABS_MT_POSITION_X) | (false, EV_ABS, ABS_X) => {
                        point.x = Some(value)
                    }
                    (true, EV_ABS, ABS_MT_POSITION_Y) | (false, EV_ABS, ABS_Y) => {
                        point.y = Some(value)
                    }
                    (false, EV_KEY, BTN_TOUCH) => point.id = (value > 0).then_some(0),
                    _ => {}
                }
            }
        }
    }

    fn report(&mut self, out: &mut Vec<Input>) {
        let button = PointerEventButton::Left;
        if self.wait_for_lift {
            self.wait_for_lift = self.slots.values().any(|p| p.id.is_some());
            return;
        }
        if let Some((slot, id, position)) = self.pointer {
            if self.slots[&slot].id != Some(id) {
                self.pointer = None;
                out.push(Input::Pointer(WindowEvent::PointerReleased {
                    position,
                    button,
                }));
                // A second finger already down must not become a new tap
                // (in particular when the first release opened a dialog).
                if self.slots.iter().any(|(&s, p)| s != slot && p.id.is_some()) {
                    self.wait_for_lift = true;
                    return;
                }
            }
        }
        let Some((slot, id, x, y)) = self.slots.iter().find_map(|(&slot, p)| {
            if self.pointer.is_some_and(|(current, ..)| current != slot) {
                return None;
            }
            Some((slot, p.id?, p.x?, p.y?))
        }) else {
            return;
        };
        let position = LogicalPosition::new(self.x.flipped(x, WIDTH), self.y.flipped(y, HEIGHT));
        let event = match self.pointer {
            None => WindowEvent::PointerPressed { position, button },
            Some((_, _, old)) if old != position => WindowEvent::PointerMoved { position },
            _ => return,
        };
        self.pointer = Some((slot, id, position));
        out.push(Input::Pointer(event));
    }
}

#[cfg(target_os = "linux")]
pub use linux::Devices;

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::fs::{self, File};
    use std::io;
    use std::mem::{size_of, MaybeUninit};
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::fs::OpenOptionsExt;

    pub struct Devices(Vec<Device>);
    struct Device {
        fd: File,
        decoder: Decoder,
    }
    enum Decoder {
        Power(PowerKey, libc::clockid_t),
        Touch(Touch),
    }

    fn probe<T>(file: &File, nr: u16, arg: &mut T) -> bool {
        let request = 0x8000_4500 | ((size_of::<T>() as u32) << 16) | u32::from(nr);
        // SAFETY: EVIOCGBIT/EVIOCGABS receive a writable buffer of the encoded size.
        unsafe { libc::ioctl(file.as_raw_fd(), request as _, arg as *mut T) >= 0 }
    }

    fn axis(file: &File, code: u16, size: usize) -> Axis {
        // SAFETY: input_absinfo consists of six signed integers.
        let mut info: libc::input_absinfo = unsafe { std::mem::zeroed() };
        if probe(file, 0x40 + code, &mut info) && info.maximum > info.minimum {
            Axis(info.minimum, info.maximum)
        } else {
            Axis(0, (size - 1) as i32)
        }
    }

    fn classify(file: &File) -> Option<Decoder> {
        let mut events = 0u64;
        if !probe(file, 0x20, &mut events) {
            return None;
        }
        if events & (1 << EV_ABS) != 0 {
            let mut bits = 0u64;
            if !probe(file, 0x20 + EV_ABS, &mut bits) {
                return None;
            }
            for (mt, x, y) in [
                (true, ABS_MT_POSITION_X, ABS_MT_POSITION_Y),
                (false, ABS_X, ABS_Y),
            ] {
                if bits & (1 << x) != 0 && bits & (1 << y) != 0 {
                    return Some(Decoder::Touch(Touch::new(
                        mt,
                        axis(file, x, WIDTH),
                        axis(file, y, HEIGHT),
                    )));
                }
            }
        } else if events & (1 << EV_KEY) != 0 {
            let mut keys = [0u64; 2];
            if probe(file, 0x20 + EV_KEY, &mut keys) && keys[1] & (1 << (KEY_POWER - 64)) != 0 {
                let clock = libc::CLOCK_BOOTTIME;
                // SAFETY: EVIOCSCLOCKID takes a pointer to a signed 32-bit clock id.
                let ok = unsafe { libc::ioctl(file.as_raw_fd(), 0x4004_45a0_u32 as _, &clock) };
                return Some(Decoder::Power(
                    PowerKey::default(),
                    if ok == 0 { clock } else { libc::CLOCK_REALTIME },
                ));
            }
        }
        None
    }

    fn now(clock: libc::clockid_t) -> Duration {
        let mut t = MaybeUninit::uninit();
        // SAFETY: clock_gettime fills the entire timespec on success.
        unsafe {
            if libc::clock_gettime(clock, t.as_mut_ptr()) != 0 {
                return Duration::ZERO;
            }
            let t = t.assume_init();
            Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
        }
    }

    pub fn boottime() -> Duration {
        now(libc::CLOCK_BOOTTIME)
    }

    impl Device {
        fn drain(&mut self, out: &mut Vec<Input>) -> io::Result<()> {
            loop {
                let mut raw = MaybeUninit::<libc::input_event>::uninit();
                let len = size_of::<libc::input_event>();
                // SAFETY: read is bounded by the size of the output object.
                let n = unsafe { libc::read(self.fd.as_raw_fd(), raw.as_mut_ptr().cast(), len) };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    match err.kind() {
                        io::ErrorKind::Interrupted => continue,
                        io::ErrorKind::WouldBlock => break,
                        _ => return Err(err),
                    }
                }
                if n as usize != len {
                    return Err(io::Error::other("short evdev event"));
                }
                // SAFETY: a complete input_event was read, all fields are integers.
                let ev = unsafe { raw.assume_init() };
                match &mut self.decoder {
                    Decoder::Power(key, _) if ev.type_ == EV_KEY && ev.code == KEY_POWER => {
                        let t = Duration::new(ev.time.tv_sec as _, ev.time.tv_usec as u32 * 1000);
                        if let Some(p) = key.key(ev.value, t) {
                            out.push(Input::Power(p));
                        }
                    }
                    Decoder::Power(..) => {}
                    Decoder::Touch(touch) => touch.event(ev.type_, ev.code, ev.value, out),
                }
            }
            if let Decoder::Power(key, clock) = &mut self.decoder {
                if let Some(p) = key.held(now(*clock)) {
                    out.push(Input::Power(p));
                }
            }
            Ok(())
        }
    }

    impl Devices {
        pub fn scan() -> io::Result<Self> {
            let mut devices = vec![];
            for node in fs::read_dir("/dev/input")?.flatten() {
                if !node.file_name().as_encoded_bytes().starts_with(b"event") {
                    continue;
                }
                let Ok(fd) = File::options()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(node.path())
                else {
                    continue;
                };
                if let Some(decoder) = classify(&fd) {
                    devices.push(Device { fd, decoder });
                }
            }
            if !devices
                .iter()
                .any(|d| matches!(d.decoder, Decoder::Power(..)))
            {
                return Err(io::Error::other("no evdev power key"));
            }
            Ok(Self(devices))
        }

        pub fn wait(
            &mut self,
            mut timeout: Option<Duration>,
            extra: &[RawFd],
        ) -> io::Result<Vec<Input>> {
            let mut fds = Vec::with_capacity(self.0.len() + 1);
            for dev in &self.0 {
                if let Decoder::Power(key, clock) = &dev.decoder {
                    if let Some(delay) = key.remaining(now(*clock)) {
                        timeout = Some(timeout.unwrap_or(Duration::MAX).min(delay));
                    }
                }
                fds.push(dev.fd.as_raw_fd());
            }
            fds.extend_from_slice(extra);
            crate::wait_readable(&fds, timeout)?;
            let mut out = vec![];
            for dev in &mut self.0 {
                dev.drain(&mut out)?;
            }
            Ok(out)
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::boottime;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotated_scaled_and_clamped() {
        let x = Axis(0, 319);
        let y = Axis(0, 479);
        assert_eq!((x.flipped(0, 320), y.flipped(0, 480)), (319., 479.));
        assert_eq!((x.flipped(319, 320), y.flipped(479, 480)), (0., 0.));
        assert_eq!((x.flipped(-99, 320), y.flipped(999, 480)), (319., 0.));
        assert_eq!(Axis(-200, 438).flipped(0, 320), 219.);
        assert_eq!(Axis(i32::MIN, i32::MAX).flipped(i32::MAX, 480), 0.);
    }

    #[test]
    fn queued_keys_use_kernel_time_and_hold_is_emitted_once() {
        let mut key = PowerKey::default();
        let t = Duration::from_micros(1_987_000);
        assert_eq!(key.key(1, t), None);
        assert_eq!(key.key(2, t + Duration::from_secs(1)), None);
        assert_eq!(
            key.key(0, t + LONG - Duration::from_micros(1)),
            Some(Press::Short)
        );
        assert_eq!(key.held(t + LONG), None);
        key.key(1, t);
        assert!(matches!(
            key.key(0, t + LONG).map(Input::Power),
            Some(Input::Power(Press::Long))
        ));
        key.key(1, t);
        assert_eq!(key.held(t + LONG), Some(Press::Long));
        assert_eq!(key.held(t + LONG), None);
        assert_eq!(key.key(0, t + LONG), None);
    }

    #[test]
    fn mt_reports_preserve_slot_tracking_id_and_last_position() {
        let mut touch = Touch::new(true, Axis(0, 319), Axis(0, 479));
        let mut out = vec![];
        for (code, v) in [
            (ABS_MT_SLOT, 2),
            (ABS_MT_TRACKING_ID, 10),
            (ABS_MT_POSITION_X, 20),
            (ABS_MT_POSITION_Y, 50),
        ] {
            touch.event(EV_ABS, code, v, &mut out);
        }
        assert!(out.is_empty());
        touch.event(EV_SYN, 0, 0, &mut out);
        assert!(
            matches!(&out[..],[Input::Pointer(WindowEvent::PointerPressed {position,..})] if *position==LogicalPosition::new(299.,429.))
        );
        out.clear();
        for (code, v) in [
            (ABS_MT_SLOT, 0),
            (ABS_MT_TRACKING_ID, 22),
            (ABS_MT_POSITION_X, 3),
            (ABS_MT_POSITION_Y, 4),
        ] {
            touch.event(EV_ABS, code, v, &mut out);
        }
        touch.event(EV_SYN, 0, 0, &mut out);
        assert!(out.is_empty());
        touch.event(EV_ABS, ABS_MT_TRACKING_ID, -1, &mut out);
        touch.event(EV_ABS, ABS_MT_SLOT, 2, &mut out);
        touch.event(EV_ABS, ABS_MT_POSITION_X, 70, &mut out);
        touch.event(EV_SYN, 0, 0, &mut out);
        touch.event(EV_ABS, ABS_MT_TRACKING_ID, -1, &mut out);
        touch.event(EV_SYN, 0, 0, &mut out);
        assert!(
            matches!(&out[..],[Input::Pointer(WindowEvent::PointerMoved {position:a}),Input::Pointer(WindowEvent::PointerReleased {position:b,..})] if a==b && *b==LogicalPosition::new(249.,429.))
        );
    }

    #[test]
    fn remaining_finger_cannot_confirm_a_dialog() {
        let mut touch = Touch::new(true, Axis(0, 319), Axis(0, 479));
        let mut out = vec![];
        for slot in [0, 1] {
            touch.event(EV_ABS, ABS_MT_SLOT, slot, &mut out);
            touch.event(EV_ABS, ABS_MT_TRACKING_ID, slot + 10, &mut out);
            touch.event(EV_ABS, ABS_MT_POSITION_X, 20, &mut out);
            touch.event(EV_ABS, ABS_MT_POSITION_Y, 40, &mut out);
            touch.event(EV_SYN, 0, 0, &mut out);
        }
        for slot in [0, 1] {
            touch.event(EV_ABS, ABS_MT_SLOT, slot, &mut out);
            touch.event(EV_ABS, ABS_MT_TRACKING_ID, -1, &mut out);
            touch.event(EV_SYN, 0, 0, &mut out);
        }
        assert!(matches!(
            &out[..],
            [
                Input::Pointer(WindowEvent::PointerPressed { .. }),
                Input::Pointer(WindowEvent::PointerReleased { .. })
            ]
        ));
    }

    #[test]
    fn single_touch_and_gesture_keys_stay_distinct() {
        let mut touch = Touch::new(false, Axis(0, 319), Axis(0, 479));
        let mut out = vec![];
        for (kind, code, value) in [
            (EV_KEY, KEY_POWER, 1),
            (EV_KEY, KEY_WAKEUP, 1),
            (EV_KEY, BTN_TOUCH, 1),
            (EV_ABS, ABS_X, 40),
            (EV_ABS, ABS_Y, 50),
            (EV_SYN, 0, 0),
            (EV_KEY, BTN_TOUCH, 0),
            (EV_SYN, 0, 0),
        ] {
            touch.event(kind, code, value, &mut out);
        }
        assert!(matches!(
            &out[..],
            [
                Input::DoubleTap,
                Input::DoubleTap,
                Input::Pointer(WindowEvent::PointerPressed { .. }),
                Input::Pointer(WindowEvent::PointerReleased { .. })
            ]
        ));
    }
}
