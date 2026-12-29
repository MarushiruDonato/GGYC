//! 仅在本机勾选键鼠控制、系统已授权、真实桌面首帧已提交时允许操作。
//! 所有按下状态属于这次会话，切换显示器和断连时都要释放。
use super::{Display, session_active};
use std::{
    collections::BTreeSet,
    ffi::c_int,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use stream_host::{InputInjector, InputTarget};
use stream_proto::{InputEvent, MouseButton, input::mac_keycode_to_hid};

unsafe extern "C" {
    fn gg_input_access(request: c_int) -> c_int;
    fn gg_post_key(code: u16, down: c_int, repeat: c_int, modifiers: u8);
    fn gg_post_unicode(chars: *const u16, len: usize);
    fn gg_post_mouse(x: f64, y: f64, button: c_int, action: c_int, clicks: c_int, modifiers: u8);
    fn gg_post_scroll(x: f64, y: f64, dx: i32, dy: i32, modifiers: u8);
}

pub fn input_access() -> bool {
    unsafe { gg_input_access(0) != 0 }
}
pub fn request_input_access() -> bool {
    unsafe { gg_input_access(1) != 0 }
}

fn keycode(hid: u16) -> Option<u16> {
    (0..=0x7f).find(|&code| mac_keycode_to_hid(code) == Some(hid))
}

// 与 SCStreamConfiguration.destinationRect 相同。CGEvent 接受全局逻辑点坐标，
// 包括位于主屏左侧/上方的负坐标。黑边上的点击不能落到相邻屏幕。
fn point(d: Display, target: InputTarget, x: u16, y: u16) -> Option<(f64, f64)> {
    let (w, h) = (f64::from(d.points_w), f64::from(d.points_h));
    let (vw, vh) = (
        f64::from(target.video_width),
        f64::from(target.video_height),
    );
    if w <= 0. || h <= 0. || vw == 0. || vh == 0. {
        return None;
    }
    let scale = (vw / w).min(vh / h);
    let axis = |u: u16, points: f64, video: f64| {
        let size = (points * scale / 2.).round() * 2.;
        let p = f64::from(u) / 65535. * (video - 1.) - (video - size) / 2.;
        // Guard against rounding at either edge of the picture.
        (size > 1. && p >= -0.5 && p < size - 0.5)
            .then(|| (p / (size - 1.)).clamp(0., 1.) * (points - 1.))
    };
    Some((
        f64::from(d.x) + axis(x, w, vw)?,
        f64::from(d.y) + axis(y, h, vh)?,
    ))
}

#[derive(Default)]
struct Pressed {
    keys: BTreeSet<u16>,
    buttons: [bool; 5],
    last_click: Option<(MouseButton, (f64, f64), Instant, i32)>,
    pos: Option<(f64, f64)>,
    in_picture: bool,
    scroll: (i32, i32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Event {
    Key(u16, bool, bool),
    Unicode(char),
    Pointer(f64, f64, i32, i32, i32),
    Wheel(f64, f64, i32, i32),
}

fn post(event: Event, mods: u8) {
    unsafe {
        match event {
            Event::Key(code, down, repeat) => gg_post_key(code, down.into(), repeat.into(), mods),
            Event::Unicode(ch) => {
                let mut buf = [0u16; 2];
                let slice = ch.encode_utf16(&mut buf);
                gg_post_unicode(slice.as_ptr(), slice.len());
            }
            Event::Pointer(x, y, button, action, clicks) => {
                gg_post_mouse(x, y, button, action, clicks, mods)
            }
            Event::Wheel(x, y, dx, dy) => gg_post_scroll(x, y, dx, dy, mods),
        }
    }
}

impl Pressed {
    fn modifiers(&self) -> u8 {
        self.keys
            .range(0xe0..=0xe7)
            .fold(0u8, |m, &hid| m | (1 << (hid - 0xe0)))
    }

    fn translate(&mut self, ev: InputEvent, d: Display, target: InputTarget) -> Option<Event> {
        match ev {
            InputEvent::MouseMove { x, y } => {
                self.pos = match point(d, target, x, y) {
                    Some(p) => Some(p),
                    None => {
                        self.in_picture = false;
                        return None;
                    }
                };
                self.in_picture = true;
                let (x, y) = self.pos?;
                let drag = self
                    .buttons
                    .iter()
                    .position(|b| *b)
                    .map_or(-1, |i| i as i32);
                Some(Event::Pointer(x, y, drag, 0, 0))
            }
            InputEvent::MouseMoveRel { .. } => None,
            InputEvent::MouseButton { button, down } => {
                let (x, y) = self.pos?;
                let idx = button as usize;
                if (down && !self.in_picture) || self.buttons[idx] == down {
                    return None;
                }
                self.buttons[idx] = down;
                if down {
                    let clicks = match self.last_click {
                        Some((btn, (px, py), time, n))
                            if btn == button
                                && (px - x).abs() < 4.
                                && (py - y).abs() < 4.
                                && time.elapsed() < Duration::from_millis(500) =>
                        {
                            (n + 1).min(3)
                        }
                        _ => 1,
                    };
                    self.last_click = Some((button, (x, y), Instant::now(), clicks));
                }
                Some(Event::Pointer(
                    x,
                    y,
                    idx as i32,
                    if down { 1 } else { 2 },
                    self.last_click.map_or(1, |last| last.3),
                ))
            }
            InputEvent::Wheel { dx, dy } => {
                let (x, y) = self.pos?;
                if !self.in_picture {
                    return None;
                }
                // 每格 120 单位，折合 40 像素；触摸板的不足一像素部分留到下一次。
                self.scroll.0 += i32::from(dx);
                self.scroll.1 += i32::from(dy);
                let (dx, dy) = (self.scroll.0 / 3, self.scroll.1 / 3);
                self.scroll = (self.scroll.0 % 3, self.scroll.1 % 3);
                (dx != 0 || dy != 0).then_some(Event::Wheel(x, y, dx, dy))
            }
            InputEvent::Key { hid, down } => {
                let code = keycode(hid)?;
                if !down && !self.keys.remove(&hid) {
                    return None;
                }
                let repeat = down && !self.keys.insert(hid);
                Some(Event::Key(code, down, repeat))
            }
            InputEvent::Text(ch) => (ch != '\0').then_some(Event::Unicode(ch)),
            InputEvent::ReleaseAll => None,
        }
    }

    fn release(&mut self, mut send: impl FnMut(Event, u8)) {
        if let Some((x, y)) = self.pos {
            for (idx, held) in self.buttons.iter().enumerate() {
                if *held {
                    send(Event::Pointer(x, y, idx as i32, 2, 1), self.modifiers());
                }
            }
        }
        // 非修饰键的 HID 码更小，先松开普通键，再松开修饰键。
        while let Some(hid) = self.keys.pop_first() {
            if let Some(code) = keycode(hid) {
                send(Event::Key(code, false, false), self.modifiers());
            }
        }
        *self = Self::default();
    }
}

/// 桌面状态和权限都要问系统，鼠标移动一秒上百次，隔一会儿问一次就够；撤销权限后最多迟这么久。
const ACCESS_TTL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Default)]
struct Access(Option<(Instant, bool)>);

impl Access {
    fn check(&mut self, now: Instant, probe: impl FnOnce() -> bool) -> bool {
        match self.0 {
            Some((at, allowed)) if now.duration_since(at) < ACCESS_TTL => allowed,
            _ => {
                let allowed = probe();
                self.0 = Some((now, allowed));
                allowed
            }
        }
    }
}

#[derive(Default)]
struct State {
    screen: Option<(Display, InputTarget)>,
    pressed: Pressed,
    access: Access,
    sent_input: bool,
}

impl State {
    fn dispatch(
        &mut self,
        event: InputEvent,
        target: InputTarget,
        can_control: impl FnOnce() -> bool,
        mut send: impl FnMut(Event, u8),
    ) {
        let Some((display, active)) = self.screen else {
            return;
        };
        if active != target || event == InputEvent::ReleaseAll || !can_control() {
            self.pressed.release(send);
            return;
        }
        if let Some(out) = self.pressed.translate(event, display, target) {
            send(out, self.pressed.modifiers());
            if !self.sent_input {
                self.sent_input = true;
                diag::log!("mac-host: first remote input posted to macOS");
            }
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Input(Arc<Mutex<State>>);

impl Input {
    pub(super) fn activate(&self, display: Display, target: InputTarget) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).screen = Some((display, target));
    }

    pub(super) fn stop(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.screen = None;
        state.pressed.release(post);
    }
}

impl InputInjector for Input {
    fn supports_unicode_input(&self) -> bool {
        true
    }

    fn inject(&mut self, event: InputEvent, target: InputTarget) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut access = state.access;
        let allowed = || access.check(Instant::now(), || session_active() && input_access());
        state.dispatch(event, target, allowed, post);
        state.access = access;
    }

    fn release_all(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pressed
            .release(post);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TARGET: InputTarget = InputTarget {
        monitor_index: 1,
        video_width: 1920,
        video_height: 1080,
    };
    fn retina() -> Display {
        Display {
            id: 7,
            width: 3840,
            height: 2160,
            x: -1920,
            y: -200,
            points_w: 1920,
            points_h: 1080,
        }
    }

    #[test]
    fn retina_maps_to_logical_points_on_left_display() {
        assert_eq!(point(retina(), TARGET, 0, 0), Some((-1920., -200.)));
        assert_eq!(point(retina(), TARGET, 65535, 65535), Some((-1., 879.)));
        let (x, y) = point(retina(), TARGET, 32768, 32768).unwrap();
        assert!((x + 960.).abs() < 1. && (y - 340.).abs() < 1.);
    }

    #[test]
    fn letterbox_and_pillarbox_ignore_clicks_but_allow_releases() {
        let d = Display {
            points_w: 1440,
            points_h: 900,
            ..retina()
        };
        assert!(point(d, TARGET, 0, 32768).is_none());
        assert!(point(d, TARGET, 65535, 32768).is_none());
        let wide = Display {
            points_w: 3440,
            points_h: 1440,
            ..retina()
        };
        assert!(point(wide, TARGET, 32768, 0).is_none());
        assert!(point(wide, TARGET, 32768, 65535).is_none());
        let mut p = Pressed::default();
        let click = |down| InputEvent::MouseButton {
            button: MouseButton::Left,
            down,
        };
        let motion = |x| InputEvent::MouseMove { x, y: 32000 };
        assert!(p.translate(click(true), d, TARGET).is_none());
        p.translate(motion(32000), d, TARGET).unwrap();
        p.translate(click(true), d, TARGET).unwrap();
        assert!(matches!(
            p.translate(motion(31000), d, TARGET),
            Some(Event::Pointer(_, _, 0, 0, _))
        ));
        assert!(p.translate(motion(0), d, TARGET).is_none());
        assert!(p.translate(click(false), d, TARGET).is_some());
        assert!(p.translate(click(true), d, TARGET).is_none());
    }

    #[test]
    fn key_translation_does_not_post_events_and_releases_only_held_keys() {
        for code in 0..=0x7f {
            if let Some(hid) = mac_keycode_to_hid(code) {
                assert_eq!(keycode(hid), Some(code));
            }
        }
        assert_eq!(keycode(0xffff), None);
        let mut p = Pressed::default();
        assert_eq!(p.translate(InputEvent::Text('字'), retina(), TARGET), Some(Event::Unicode('字')));
        assert_eq!(p.translate(InputEvent::Text('😀'), retina(), TARGET), Some(Event::Unicode('😀')));
        assert_eq!(p.translate(InputEvent::Text('\0'), retina(), TARGET), None);
        let mut buf = [0u16; 2];
        assert_eq!('😀'.encode_utf16(&mut buf).len(), 2);
        let mut press = |hid| p.translate(InputEvent::Key { hid, down: true }, retina(), TARGET);
        assert_eq!(press(0xe3), Some(Event::Key(0x37, true, false)));
        assert_eq!(press(4), Some(Event::Key(0, true, false)));
        assert_eq!(press(4), Some(Event::Key(0, true, true)));
        assert_eq!(p.modifiers(), 8);
        let mut events = vec![];
        p.release(|ev, mods| events.push((ev, mods)));
        assert_eq!(
            events,
            vec![
                (Event::Key(0, false, false), 8),
                (Event::Key(0x37, false, false), 0)
            ]
        );
        p.release(|_, _| panic!("duplicate release"));
    }

    #[test]
    fn windows_wire_events_require_permission_and_release_on_revocation() {
        // 直接用主控端的五字节线格式。把输出收进内存，不能触发实际桌面输入。
        let mut state = State::default();
        let target = InputTarget {
            monitor_index: -1,
            ..TARGET
        };
        let mut sent = Vec::new();
        let mut record = |event, mods| sent.push((event, mods));
        let decode = |bytes| InputEvent::decode(&bytes).unwrap();
        let win = decode([4, 0, 0xe3, 1, 0]);
        let key = decode([4, 0, 4, 1, 0]);
        let movement = decode([1, 0, 0, 0, 0]);
        let left = decode([2, 0, 1, 0, 0]);
        let wheel = decode([3, 0, 0, 0, 120]);
        state.dispatch(key, target, || true, &mut record);
        state.screen = Some((retina(), target));
        state.dispatch(key, target, || false, &mut record);
        state.dispatch(movement, TARGET, || true, &mut record);
        assert!(!state.sent_input);
        state.dispatch(InputEvent::Text('中'), target, || false, &mut record);
        assert!(!state.sent_input);
        for ev in [movement, left, wheel, win, key, InputEvent::Text('中')] {
            state.dispatch(ev, target, || true, &mut record);
        }
        state.dispatch(movement, target, || false, &mut record);
        state.dispatch(key, target, || false, &mut record);
        assert_eq!(
            sent,
            vec![
                (Event::Pointer(-1920., -200., -1, 0, 0), 0),
                (Event::Pointer(-1920., -200., 0, 1, 1), 0),
                (Event::Wheel(-1920., -200., 0, 40), 0),
                (Event::Key(0x37, true, false), 8),
                (Event::Key(0, true, false), 8),
                (Event::Unicode('中'), 8),
                (Event::Pointer(-1920., -200., 0, 2, 1), 8),
                (Event::Key(0, false, false), 8),
                (Event::Key(0x37, false, false), 0),
            ]
        );
    }

    #[test]
    fn control_access_is_rechecked_soon_but_not_for_every_event() {
        let mut access = Access::default();
        let start = Instant::now();
        let mut probes = 0;
        let mut at = |ms, allowed| {
            access.check(start + Duration::from_millis(ms), || {
                probes += 1;
                allowed
            })
        };
        for ms in 0..250 {
            assert!(at(ms, true));
        }
        // 权限撤销后很快生效
        assert!(!at(250, false));
        assert!(!at(251, false));
        assert_eq!(probes, 2);
    }

    #[test]
    fn input_before_first_frame_and_after_stop_is_ignored() {
        let mut input = Input::default();
        let key = InputEvent::Key { hid: 4, down: true };
        input.inject(key, TARGET);
        assert!(input.0.lock().unwrap().pressed.keys.is_empty());
        input.activate(retina(), TARGET);
        input.stop();
        input.inject(key, TARGET);
        assert!(input.0.lock().unwrap().pressed.keys.is_empty());
    }
}
