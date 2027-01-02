//! macOS: the screen through GStreamer's avfvideosrc, the other device's input as Quartz
//! events. macOS asks the person once for each (Screen Recording, Accessibility). In the place
//! of `portal.rs`.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use linksy_core::ControlMsg;
use linksy_core::protocol::{MouseButton, read_control_frames};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect};
use objc2_core_graphics::{
    CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventType, CGGetActiveDisplayList, CGMainDisplayID, CGMouseButton, CGPreflightPostEventAccess, CGPreflightScreenCaptureAccess,
    CGRequestPostEventAccess, CGRequestScreenCaptureAccess, CGScrollEventUnit,
};

/// A wide screen is sent at most this wide: a Retina one has twice the pixels a phone shows,
/// and hardware decoders stop at 4096.
const WIDEST: usize = 1920;
/// Two clicks within this time and distance are a double click.
const DOUBLE: Duration = Duration::from_millis(500);
const NEAR: f64 = 5.0;

/// Where the viewer's input goes.
pub enum Input {
    /// Test mode: print it (linksyd logs the helper's stderr).
    Log,
    Mac(Box<Control>),
}

impl Input {
    pub async fn apply(&self, msg: &ControlMsg) {
        match self {
            Self::Log => eprintln!("input: {msg:?}"),
            Self::Mac(mac) => {
                if let Err(e) = mac.apply(msg) {
                    eprintln!("linksy-screen: input not applied: {e}");
                }
            }
        }
    }

    /// Nothing stays pressed once the other device is gone.
    pub async fn close(self) {
        if let Self::Mac(mac) = self {
            mac.release();
        }
    }
}

/// The Mac's main screen: the pipeline's source, and where input goes.
pub fn open_capture(args: &crate::Args, _rt: &tokio::runtime::Runtime) -> Result<(String, Option<Input>), String> {
    if args.virtual_size.is_some() {
        return Err("macOS gives programs no second display to make".into());
    }
    if !CGPreflightScreenCaptureAccess() {
        // Shows macOS's question the first time
        CGRequestScreenCaptureAccess();
        return Err("macOS doesn't allow recording the screen yet (System Settings, Privacy & Security, Screen Recording)".into());
    }
    let input = args.control.then(Control::open).transpose()?.map(|c| Input::Mac(Box::new(c)));
    let mode = CGDisplayCopyDisplayMode(CGMainDisplayID());
    let pixels = (CGDisplayMode::pixel_width(mode.as_deref()), CGDisplayMode::pixel_height(mode.as_deref()));
    let (w, h) = sent_size(pixels);
    eprintln!("linksy-screen: macOS, sharing {}x{} at {w}x{h}", pixels.0, pixels.1);
    let source = format!("avfvideosrc capture-screen=true capture-screen-cursor=true do-timestamp=true ! videoscale n-threads=4 add-borders=false ! video/x-raw,width={w},height={h},pixel-aspect-ratio=1/1");
    Ok((source, input))
}

/// A phone as touchpad and keyboard: apply its input until it stops. Nothing is shared.
pub fn input_only(args: &crate::Args, rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let input = if args.test { Input::Log } else { Input::Mac(Box::new(Control::open()?)) };
    let stream = UnixStream::connect(&args.socket).map_err(|e| format!("{}: {e}", args.socket.display()))?;
    read_control_frames(stream, |msg| rt.block_on(input.apply(&msg)));
    // The phone went away: nothing stays pressed here
    rt.block_on(input.close());
    Ok(())
}

/// The size a screen of these pixels is sent at: its shape, at most `WIDEST`, even.
fn sent_size((w, h): (usize, usize)) -> (usize, usize) {
    if w == 0 || h == 0 {
        return (1280, 800);
    }
    let width = w.min(WIDEST);
    ((width & !1).max(2), ((h * width / w) & !1).max(2))
}

/// The other device's pointer and keyboard, on this Mac.
pub struct Control {
    layout: HashMap<char, (u16, bool)>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    buttons: HashSet<u32>,
    /// Keys down, with what they typed, by keysym.
    keys: HashMap<u32, u16>,
    modifiers: u64,
    /// The last click: when, where, its button and how many in a row.
    click: Option<(Instant, CGPoint, u32, i64)>,
    /// Smooth scrolling not yet a whole pixel.
    scrolled: (f64, f64),
}

impl Control {
    /// On the main thread: macOS only tells the keyboard's layout there.
    pub fn open() -> Result<Self, String> {
        if !CGPreflightPostEventAccess() {
            CGRequestPostEventAccess();
            return Err("macOS doesn't allow using the pointer and keyboard yet (System Settings, Privacy & Security, Accessibility)".into());
        }
        Ok(Self { layout: keyboard::layout(), state: Mutex::default() })
    }

    fn apply(&self, msg: &ControlMsg) -> Result<(), String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match *msg {
            ControlMsg::Pointer { x, y } => state.go(within(CGDisplayBounds(CGMainDisplayID()), x, y)),
            ControlMsg::PointerBy { dx, dy } => {
                let at = pointer().ok_or("the pointer isn't anywhere")?;
                state.go(kept_on(&displays(), at, CGPoint::new(at.x + dx, at.y + dy)))
            }
            ControlMsg::Button { button, pressed } => state.button(button, pressed),
            ControlMsg::Scroll { dx, dy, discrete: true } => scroll(CGScrollEventUnit::Line, dx.round() as i32, dy.round() as i32),
            ControlMsg::Scroll { dx, dy, discrete: false } => {
                let (x, y) = (state.scrolled.0 + dx, state.scrolled.1 + dy);
                state.scrolled = (x.fract(), y.fract());
                scroll(CGScrollEventUnit::Pixel, x.trunc() as i32, y.trunc() as i32)
            }
            ControlMsg::Key { keysym, pressed, .. } => state.key(&self.layout, keysym, pressed),
            ControlMsg::Text { ref text } => text.chars().try_for_each(|c| match c {
                '\n' | '\r' => press_and_release(&mut state, &self.layout, 0xff0d),
                '\t' => press_and_release(&mut state, &self.layout, 0xff09),
                '\u{8}' => press_and_release(&mut state, &self.layout, 0xff08),
                c => [true, false].into_iter().try_for_each(|down| typed(c, down, 0)),
            }),
            ControlMsg::TermInput { .. } | ControlMsg::TermResize { .. } | ControlMsg::TermClose => Ok(()),
        }
    }

    /// Let go of everything still down: a release that never came can't leave a key held here.
    fn release(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for keysym in state.keys.keys().copied().collect::<Vec<_>>() {
            let _ = state.key(&self.layout, keysym, false);
        }
        for button in state.buttons.drain().collect::<Vec<_>>() {
            if let Some(at) = pointer() {
                let _ = post(mouse(up_of(button), at, button));
            }
        }
    }
}

fn press_and_release(state: &mut State, layout: &HashMap<char, (u16, bool)>, keysym: u32) -> Result<(), String> {
    state.key(layout, keysym, true)?;
    state.key(layout, keysym, false)
}

const LEFT: u32 = 0;
const RIGHT: u32 = 1;

fn number(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => LEFT,
        MouseButton::Right => RIGHT,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
    }
}

fn up_of(button: u32) -> CGEventType {
    match button {
        LEFT => CGEventType::LeftMouseUp,
        RIGHT => CGEventType::RightMouseUp,
        _ => CGEventType::OtherMouseUp,
    }
}

fn mouse(kind: CGEventType, at: CGPoint, button: u32) -> Option<CFRetained<CGEvent>> {
    let event = CGEvent::new_mouse_event(None, kind, at, CGMouseButton(button));
    CGEvent::set_integer_value_field(event.as_deref(), CGEventField::MouseEventButtonNumber, button.into());
    event
}

fn post(event: Option<CFRetained<CGEvent>>) -> Result<(), String> {
    let event = event.ok_or("macOS made no event")?;
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    Ok(())
}

impl State {
    fn go(&mut self, to: CGPoint) -> Result<(), String> {
        // A move with a button down is a drag, or what it is over doesn't follow
        let (kind, button) = match self.buttons.iter().min() {
            Some(&LEFT) => (CGEventType::LeftMouseDragged, LEFT),
            Some(&RIGHT) => (CGEventType::RightMouseDragged, RIGHT),
            Some(&other) => (CGEventType::OtherMouseDragged, other),
            None => (CGEventType::MouseMoved, LEFT),
        };
        post(mouse(kind, to, button))
    }

    fn button(&mut self, button: MouseButton, pressed: bool) -> Result<(), String> {
        let at = pointer().ok_or("the pointer isn't anywhere")?;
        let n = number(button);
        if pressed {
            self.buttons.insert(n);
            self.click = Some((Instant::now(), at, n, clicks(self.click, Instant::now(), at, n)));
        } else {
            self.buttons.remove(&n);
        }
        let kind = match (n, pressed) {
            (_, false) => up_of(n),
            (LEFT, _) => CGEventType::LeftMouseDown,
            (RIGHT, _) => CGEventType::RightMouseDown,
            _ => CGEventType::OtherMouseDown,
        };
        let event = mouse(kind, at, n);
        // macOS leaves counting clicks to whoever makes them
        CGEvent::set_integer_value_field(event.as_deref(), CGEventField::MouseEventClickState, self.click.map_or(1, |c| c.3));
        CGEvent::set_flags(event.as_deref(), CGEventFlags(self.modifiers));
        post(event)
    }

    fn key(&mut self, layout: &HashMap<char, (u16, bool)>, keysym: u32, pressed: bool) -> Result<(), String> {
        let (code, extra) = match (self.keys.get(&keysym), keyboard::named(keysym), keyboard::character(keysym)) {
            // Let go of as it was pressed, whatever Shift did meanwhile
            (Some(&code), named, _) if !pressed => (code, named.map_or(0, |(_, flags)| flags)),
            (_, Some(named), _) => named,
            (_, None, Some(c)) => match layout.get(&c) {
                Some(&(code, shifted)) => (code, if shifted { keyboard::SHIFT } else { 0 }),
                // Nowhere on this Mac's keyboard: typed as it is
                None => return typed(c, pressed, self.modifiers),
            },
            (_, None, None) => return Err(format!("no key for keysym {keysym:#x}")),
        };
        if let Some(modifier) = keyboard::modifier(keysym) {
            if pressed { self.modifiers |= modifier } else { self.modifiers &= !modifier };
        }
        if pressed { self.keys.insert(keysym, code) } else { self.keys.remove(&keysym) };
        let event = CGEvent::new_keyboard_event(None, code, pressed);
        CGEvent::set_flags(event.as_deref(), CGEventFlags(self.modifiers | extra));
        post(event)
    }
}

/// How many clicks in a row this one makes.
fn clicks(last: Option<(Instant, CGPoint, u32, i64)>, now: Instant, at: CGPoint, button: u32) -> i64 {
    match last {
        Some((then, was, b, n)) if b == button && now.duration_since(then) < DOUBLE && (was.x - at.x).abs() < NEAR && (was.y - at.y).abs() < NEAR => n + 1,
        _ => 1,
    }
}

/// A character typed as itself, whatever the keyboard.
fn typed(c: char, pressed: bool, modifiers: u64) -> Result<(), String> {
    let event = CGEvent::new_keyboard_event(None, 0, pressed);
    let mut units = [0u16; 2];
    let text = c.encode_utf16(&mut units);
    // SAFETY: `text` has the length given
    unsafe { CGEvent::keyboard_set_unicode_string(event.as_deref(), text.len() as _, text.as_ptr()) };
    CGEvent::set_flags(event.as_deref(), CGEventFlags(modifiers));
    post(event)
}

/// Down and right are positive in Linksy's messages, up and left in Quartz's.
fn scroll(unit: CGScrollEventUnit, dx: i32, dy: i32) -> Result<(), String> {
    if (dx, dy) == (0, 0) {
        return Ok(());
    }
    post(CGEvent::new_scroll_wheel_event2(None, unit, 2, -dy, -dx, 0))
}

fn pointer() -> Option<CGPoint> {
    let event = CGEvent::new(None)?;
    Some(CGEvent::location(Some(&event)))
}

fn displays() -> Vec<CGRect> {
    let (mut ids, mut count) = ([0u32; 16], 0);
    // SAFETY: writes at most as many ids as there is room for
    unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    ids.iter().take(count as usize).map(|id| CGDisplayBounds(*id)).collect()
}

/// A place on a screen from 0 to 1 each way, never on its far edge (which is the next one's).
fn within(screen: CGRect, x: f64, y: f64) -> CGPoint {
    let along = |from: f64, length: f64, part: f64| from + (part.clamp(0.0, 1.0) * length).min(length - 1.0);
    CGPoint::new(along(screen.origin.x, screen.size.width, x), along(screen.origin.y, screen.size.height, y))
}

/// `to`, or where the screens end on the way there.
fn kept_on(screens: &[CGRect], from: CGPoint, to: CGPoint) -> CGPoint {
    let on = |s: &&CGRect, p: CGPoint| p.x >= s.origin.x && p.x < s.origin.x + s.size.width && p.y >= s.origin.y && p.y < s.origin.y + s.size.height;
    if screens.iter().any(|s| on(&s, to)) {
        return to;
    }
    match screens.iter().find(|s| on(s, from)).or(screens.first()) {
        Some(s) => within(*s, (to.x - s.origin.x) / s.size.width, (to.y - s.origin.y) / s.size.height),
        None => to,
    }
}

/// X11's keysyms, which Linksy's messages speak, as this Mac's keys.
mod keyboard {
    use super::*;

    pub const SHIFT: u64 = 0x2_0000;
    const CONTROL: u64 = 0x4_0000;
    const OPTION: u64 = 0x8_0000;
    const COMMAND: u64 = 0x10_0000;
    const CAPS: u64 = 0x1_0000;
    /// What macOS marks arrows and the keys of its Fn layer with.
    const FN: u64 = 0x80_0000;
    const ARROW: u64 = 0x20_0000 | FN;

    /// A key with a name: its key code, and the flags it comes with.
    pub fn named(keysym: u32) -> Option<(u16, u64)> {
        const F: [u16; 12] = [122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111];
        Some(match keysym {
            0x20 => (49, 0),
            0xff0d => (36, 0),
            0xff8d => (76, 0),
            0xff09 | 0xfe20 => (48, 0),
            0xff08 => (51, 0),
            0xff1b => (53, 0),
            0xffff => (117, FN),
            0xff50 => (115, FN),
            0xff57 => (119, FN),
            0xff55 => (116, FN),
            0xff56 => (121, FN),
            0xff51 => (123, ARROW),
            0xff53 => (124, ARROW),
            0xff54 => (125, ARROW),
            0xff52 => (126, ARROW),
            0xffbe..=0xffc9 => (F[(keysym - 0xffbe) as usize], FN),
            0xffe1 => (56, 0),
            0xffe2 => (60, 0),
            0xffe3 => (59, 0),
            0xffe4 => (62, 0),
            0xffe5 => (57, 0),
            0xffe9 => (58, 0),
            0xffea | 0xfe03 => (61, 0),
            0xffe7 | 0xffeb => (55, 0),
            0xffe8 | 0xffec => (54, 0),
            _ => return None,
        })
    }

    pub fn modifier(keysym: u32) -> Option<u64> {
        Some(match keysym {
            0xffe1 | 0xffe2 => SHIFT,
            0xffe3 | 0xffe4 => CONTROL,
            0xffe5 => CAPS,
            0xffe9 | 0xffea | 0xfe03 => OPTION,
            0xffe7 | 0xffe8 | 0xffeb | 0xffec => COMMAND,
            _ => return None,
        })
    }

    /// The character a keysym types.
    pub fn character(keysym: u32) -> Option<char> {
        match keysym {
            0x20..=0x7e | 0xa0..=0xff => char::from_u32(keysym),
            // The number pad
            0xffaa..=0xffb9 => char::from_u32(keysym - 0xff80),
            0x20ac => Some('€'),
            0x0100_0000..=0x0110_ffff => char::from_u32(keysym - 0x0100_0000),
            _ => None,
        }
    }

    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C" {
        static kTISPropertyUnicodeKeyLayoutData: *const c_void;
        fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *const c_void;
        fn TISGetInputSourceProperty(source: *const c_void, key: *const c_void) -> *const c_void;
        fn LMGetKbdType() -> u8;
        fn UCKeyTranslate(layout: *const c_void, code: u16, action: u16, modifiers: u32, keyboard: u32, options: u32, dead: *mut u32, room: usize, length: *mut usize, text: *mut u16) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDataGetBytePtr(data: *const c_void) -> *const c_void;
        fn CFRelease(object: *const c_void);
    }

    /// The characters this Mac's keyboard types by themselves or with Shift, and where: its
    /// layout decides, so Command-C is C's key on an AZERTY keyboard too.
    pub fn layout() -> HashMap<char, (u16, bool)> {
        const DOWN: u16 = 0;
        const NO_DEAD_KEYS: u32 = 1;
        const SHIFTED: u32 = 2;
        let mut found = HashMap::new();
        // SAFETY: on the main thread, as this asks for; the layout is the source's, which is
        // released after its last use; UCKeyTranslate writes at most the room it is given
        unsafe {
            let source = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
            if source.is_null() {
                return found;
            }
            let data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
            if !data.is_null() {
                let (layout, kind) = (CFDataGetBytePtr(data), LMGetKbdType().into());
                for (modifiers, shifted) in [(0, false), (SHIFTED, true)] {
                    // 0x33 and up: the keys with names, and the number pad
                    for code in (0..0x33).filter(|c| !matches!(c, 0x24 | 0x30)) {
                        let (mut dead, mut length, mut text) = (0, 0, [0u16; 4]);
                        let status = UCKeyTranslate(layout, code, DOWN, modifiers, kind, NO_DEAD_KEYS, &mut dead, text.len(), &mut length, text.as_mut_ptr());
                        let typed = String::from_utf16(&text[..length.min(text.len())]).unwrap_or_default();
                        let mut chars = typed.chars();
                        if let (0, Some(c), None) = (status, chars.next(), chars.next())
                            && !c.is_control()
                        {
                            found.entry(c).or_insert((code, shifted));
                        }
                    }
                }
            }
            CFRelease(source);
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_foundation::CGSize;

    fn screen(x: f64, width: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, 0.0), CGSize::new(width, 900.0))
    }

    #[test]
    fn a_retina_screen_is_sent_at_a_size_phones_decode() {
        assert_eq!(sent_size((2940, 1912)), (1920, 1248));
        assert_eq!(sent_size((1440, 900)), (1440, 900));
        assert_eq!(sent_size((1367, 767)), (1366, 766));
        assert_eq!(sent_size((0, 0)), (1280, 800));
    }

    #[test]
    fn the_pointer_stays_on_the_screens() {
        let screens = [screen(0.0, 1440.0), screen(1440.0, 1000.0)];
        let at = |p: CGPoint| (p.x, p.y);
        assert_eq!(at(within(screens[1], 0.5, 1.0)), (1940.0, 899.0));
        // Across to the next screen, and no further than its edge
        assert_eq!(at(kept_on(&screens, CGPoint::new(1439.0, 10.0), CGPoint::new(1450.0, 10.0))), (1450.0, 10.0));
        assert_eq!(at(kept_on(&screens, CGPoint::new(2000.0, 10.0), CGPoint::new(9000.0, -5.0))), (2439.0, 0.0));
    }

    #[test]
    fn two_quick_clicks_in_one_place_are_a_double_click() {
        let (start, at) = (Instant::now(), CGPoint::new(10.0, 10.0));
        let last = Some((start, at, LEFT, 1));
        assert_eq!(clicks(None, start, at, LEFT), 1);
        assert_eq!(clicks(last, start + Duration::from_millis(200), CGPoint::new(12.0, 10.0), LEFT), 2);
        assert_eq!(clicks(last, start + Duration::from_secs(1), at, LEFT), 1);
        assert_eq!(clicks(last, start, CGPoint::new(90.0, 10.0), LEFT), 1);
        assert_eq!(clicks(last, start, at, RIGHT), 1);
    }

    #[test]
    fn keysyms_are_this_macs_keys() {
        assert_eq!(keyboard::named(0xff0d), Some((36, 0)));
        assert_eq!(keyboard::named(0xffc9).map(|k| k.0), Some(111), "F12");
        assert_eq!(keyboard::character(0xe9), Some('é'));
        assert_eq!(keyboard::character(0xffb7), Some('7'));
        assert_eq!(keyboard::character(0x0100_0000 + '👋' as u32), Some('👋'));
        assert_eq!(keyboard::character(0xffe1), None);
    }
}
