//! Hyprland, Sway and other wlroots desktops, whose portals share the screen but can't drive
//! it: the viewer's pointer and keyboard through the compositor's virtual pointer
//! (wlr-virtual-pointer) and virtual keyboard (virtual-keyboard-unstable-v1), as wayvnc
//! does. Both belong to the session; nothing outside it can type with them.

use std::collections::HashMap;
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd};
use std::sync::Mutex;
use std::time::Instant;

use linksy_core::ControlMsg;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

#[allow(dead_code, non_camel_case_types, non_upper_case_globals, non_snake_case, unused_imports, unused_unsafe, unused_variables, clippy::all)]
mod keyboard {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/virtual-keyboard-unstable-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("protocols/virtual-keyboard-unstable-v1.xml");
}

use keyboard::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use keyboard::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;

/// Where an output is on the desktop, as the compositor says.
#[derive(Default, Debug, Clone, PartialEq)]
struct Place {
    name: Option<String>,
    position: Option<(i32, i32)>,
    logical: Option<(i32, i32)>,
    /// Its current mode, in pixels.
    mode: Option<(i32, i32)>,
}

#[derive(Default)]
struct State {
    places: Vec<Place>,
    outputs: Vec<WlOutput>,
}

/// This desktop's virtual pointer and keyboard, when it has both.
pub struct Desktop {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    seat: WlSeat,
    pointers: ZwlrVirtualPointerManagerV1,
    keyboards: ZwpVirtualKeyboardManagerV1,
}

/// The shared screen, to find its output: by name (a headless output Linksy made), or where
/// the portal says the stream is, and its size.
#[derive(Default)]
pub struct Want {
    pub name: Option<String>,
    pub position: Option<(i32, i32)>,
    pub size: Option<(i32, i32)>,
}

/// Hyprland, Sway, river, labwc, Wayfire: the desktop's virtual input. None on GNOME and KDE
/// (their RemoteDesktop portal drives the screen there) and outside Wayland.
pub fn desktop() -> Option<Desktop> {
    let conn = crate::outputs::connect().ok()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn).ok()?;
    let qh = queue.handle();
    let pointers = globals.bind::<ZwlrVirtualPointerManagerV1, _, _>(&qh, 1..=2, ()).ok()?;
    let keyboards = globals.bind::<ZwpVirtualKeyboardManagerV1, _, _>(&qh, 1..=1, ()).ok()?;
    let seat = globals.bind::<WlSeat, _, _>(&qh, 1..=1, ()).ok()?;
    let xdg = globals.bind::<ZxdgOutputManagerV1, _, _>(&qh, 2..=3, ()).ok();
    let mut state = State::default();
    for global in globals.contents().clone_list().into_iter().filter(|g| g.interface == WlOutput::interface().name) {
        let i = state.outputs.len();
        let output: WlOutput = globals.registry().bind(global.name, global.version.min(4), &qh, i);
        if let Some(xdg) = &xdg {
            xdg.get_xdg_output(&output, &qh, i);
        }
        state.outputs.push(output);
        state.places.push(Place::default());
    }
    queue.roundtrip(&mut state).ok()?;
    Some(Desktop { conn, queue, state, seat, pointers, keyboards })
}

/// The output `want` is: by name, else the one at its position, else the one its size,
/// else the only one. None: the pointer spans the whole desktop.
fn pick(places: &[Place], want: &Want) -> Option<usize> {
    if let Some(name) = &want.name {
        return places.iter().position(|p| p.name.as_ref() == Some(name));
    }
    let sized = |p: &Place| want.size.is_some_and(|s| p.logical == Some(s) || p.mode == Some(s));
    let only = |found: Vec<usize>| (found.len() == 1).then(|| found[0]);
    only((0..places.len()).filter(|&i| want.position.is_some() && places[i].position == want.position).collect())
        .or_else(|| only((0..places.len()).filter(|&i| sized(&places[i])).collect()))
        .or_else(|| (places.len() == 1).then_some(0))
}

/// Absolute positions, as a share of this.
const EXTENT: u32 = 0xffff;

/// The keyboard is a US one, each key with the evdev code it has on a real keyboard, for
/// apps and compositors read the code too: Chromium drops a key whose code no keyboard has,
/// and Hyprland looks for a shortcut at the code in the person's own layout
/// (linksy-desktop#126).
///
/// The keys that type, a row at a time: the first one's code, what they type alone and
/// with Shift. What a US keyboard doesn't type takes their third and fourth levels (AltGr).
const ROWS: [(u32, &str, &str); 4] = [(2, "1234567890-=", "!@#$%^&*()_+"), (16, "qwertyuiop[]", "QWERTYUIOP{}"), (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"), (43, "\\zxcvbnm,./", "|ZXCVBNM<>?")];

/// The other keys, with one level: space, the controls, F1 to F12 and the modifiers, each
/// keysym with its code.
const NAMED: [(u32, u32); 39] = [
    (0xff1b, 1), (0xff08, 14), (0xff09, 15), (0xff0d, 28), (0xffe3, 29), (0xffe1, 42), (0xffe2, 54), (0xffe9, 56), (0x20, 57), (0xffe5, 58),
    (0xffbe, 59), (0xffbf, 60), (0xffc0, 61), (0xffc1, 62), (0xffc2, 63), (0xffc3, 64), (0xffc4, 65), (0xffc5, 66), (0xffc6, 67), (0xffc7, 68),
    (0xfe03, 84), (0xffc8, 87), (0xffc9, 88), (0xffe4, 97), (0xff61, 99), (0xffea, 100), (0xff50, 102), (0xff52, 103), (0xff55, 104),
    (0xff51, 105), (0xff53, 106), (0xff57, 107), (0xff54, 108), (0xff56, 109), (0xff63, 110), (0xffff, 111), (0xffeb, 125), (0xffec, 126), (0xff67, 127),
];

const SHIFT: u32 = 1 << 0;
const ALTGR: u32 = 1 << 7;
/// Control, Alt or Super: held, what follows is a shortcut and not text.
const SHORTCUT: u32 = 1 << 2 | 1 << 3 | 1 << 6;

/// The codes of the keys that type, in the order of `ROWS`.
fn typing() -> Vec<u32> {
    ROWS.iter().flat_map(|&(first, alone, _)| first..first + alone.len() as u32).collect()
}

/// The modifier a keysym holds, as its bit (Shift, Lock, Control, Mod1 for Alt, Mod4 for
/// Super, Mod5 for AltGr).
fn modifier(keysym: u32) -> Option<(u32, &'static str)> {
    match keysym {
        0xffe1 | 0xffe2 => Some((1 << 0, "Shift")),
        0xffe5 => Some((1 << 1, "Lock")),
        0xffe3 | 0xffe4 => Some((1 << 2, "Control")),
        0xffe7..=0xffea => Some((1 << 3, "Mod1")),
        0xffeb | 0xffec => Some((1 << 6, "Mod4")),
        0xfe03 => Some((1 << 7, "Mod5")),
        _ => None,
    }
}

/// The XKB keymap of that keyboard, with `extra` (see `Keys`) on its spare levels.
fn keymap(extra: &[u32]) -> String {
    let mut codes = String::new();
    let mut symbols = String::new();
    let typing = typing();
    let keys = ROWS.iter().flat_map(|&(_, alone, shifted)| alone.chars().zip(shifted.chars()));
    for (i, (&code, (alone, shifted))) in typing.iter().zip(keys).enumerate() {
        let spare = |level: usize| extra.get(level * typing.len() + i).map_or("NoSymbol".into(), |sym| format!("{sym:#x}"));
        codes += &format!("<K{code}> = {};\n", code + 8);
        symbols += &format!("key <K{code}> {{ type = \"LINKSY\", [ {:#x}, {:#x}, {}, {} ] }};\n", alone as u32, shifted as u32, spare(0), spare(1));
    }
    for &(sym, code) in &NAMED {
        codes += &format!("<K{code}> = {};\n", code + 8);
        symbols += &format!("key <K{code}> {{ [ {sym:#x} ] }};\n");
        if let Some((_, name)) = modifier(sym) {
            symbols += &format!("modifier_map {name} {{ <K{code}> }};\n");
        }
    }
    let levels = "type \"LINKSY\" { modifiers = Shift+Mod5; map[Shift] = Level2; map[Mod5] = Level3; map[Shift+Mod5] = Level4; level_name[Level1] = \"Base\"; level_name[Level2] = \"Shift\"; level_name[Level3] = \"AltGr\"; level_name[Level4] = \"Shift AltGr\"; };";
    format!(
        "xkb_keymap {{\nxkb_keycodes \"linksy\" {{\nminimum = 8;\nmaximum = 255;\n{codes}}};\nxkb_types \"linksy\" {{\ninclude \"complete\"\n{levels}\n}};\nxkb_compatibility \"linksy\" {{ include \"complete\" }};\nxkb_symbols \"linksy\" {{\n{symbols}}};\n}};\n"
    )
}

/// What the virtual keyboard is sent.
#[derive(Debug, PartialEq)]
enum Sent {
    /// The keymap again: `extra` changed.
    Keymap,
    Modifiers(u32),
    Key(u32, bool),
}

#[derive(Default)]
struct Keys {
    /// What a US keyboard doesn't type, in the order it came: `extra[i]` is on the key
    /// `typing()[i % 47]`, on its third level, and on its fourth from 47 up.
    extra: Vec<u32>,
    /// The place the next one takes once every place is taken.
    next: usize,
    /// Codes down, each with the modifier it holds: released when the session ends.
    held: HashMap<u32, u32>,
    /// The modifiers the compositor was last told.
    told: u32,
}

impl Keys {
    /// Where a keysym is: its key's code, and its level on a key that types.
    fn find(&self, keysym: u32) -> Option<(u32, Option<usize>)> {
        if let Some(&(_, code)) = NAMED.iter().find(|&&(sym, _)| sym == keysym) {
            return Some((code, None));
        }
        let typing = typing();
        let ascii = char::from_u32(keysym).filter(char::is_ascii_graphic);
        let row = |c: char| ROWS.iter().find_map(|&(first, alone, shifted)| alone.find(c).map(|i| (first + i as u32, Some(0))).or_else(|| shifted.find(c).map(|i| (first + i as u32, Some(1)))));
        ascii.and_then(row).or_else(|| self.extra.iter().position(|&sym| sym == keysym).map(|i| (typing[i % typing.len()], Some(2 + i / typing.len()))))
    }

    /// A place on the spare levels for a keysym that has none: a free one, else the one
    /// taken longest ago whose key isn't down.
    fn place(&mut self, keysym: u32) -> Option<()> {
        let typing = typing();
        let places = 2 * typing.len();
        if self.extra.len() < places {
            self.extra.push(keysym);
            return Some(());
        }
        let i = (0..places).map(|n| (self.next + n) % places).find(|i| !self.held.contains_key(&typing[i % typing.len()]))?;
        self.extra[i] = keysym;
        self.next = (i + 1) % places;
        Some(())
    }

    fn tell(&mut self, modifiers: u32, sends: &mut Vec<Sent>) {
        if modifiers != self.told {
            self.told = modifiers;
            sends.push(Sent::Modifiers(modifiers));
        }
    }

    /// What to send for a keysym going down or up. A key that types is pressed with the
    /// Shift and AltGr its level needs, whatever is held, and they go back when a key is let go.
    fn key(&mut self, keysym: u32, pressed: bool) -> Vec<Sent> {
        // Meta is on Alt's key, and Shift+Tab's own keysym on Tab's
        let keysym = match keysym {
            0xffe7 => 0xffe9,
            0xffe8 => 0xffea,
            0xfe20 => 0xff09,
            other => other,
        };
        let mut sends = Vec::new();
        if pressed && self.find(keysym).is_none() && self.place(keysym).is_some() {
            sends.push(Sent::Keymap);
            // A compositor may start a new keymap with no modifier down
            self.told = u32::MAX;
        }
        let Some((code, level)) = self.find(keysym) else { return sends };
        let down = |held: &HashMap<u32, u32>| held.values().fold(0, |all, bit| all | bit);
        if pressed {
            let held = down(&self.held);
            let modifiers = match level {
                None => held,
                // A lowercase letter with Shift held is the capital, as on any keyboard, and a
                // shortcut keeps its Shift on every key: Ctrl+Shift+1 is not Ctrl+1
                Some(0) if (0x61..=0x7a).contains(&keysym) || held & SHORTCUT != 0 => held & !ALTGR,
                Some(level) => held & !(SHIFT | ALTGR) | if level % 2 == 1 { SHIFT } else { 0 } | if level >= 2 { ALTGR } else { 0 },
            };
            self.tell(modifiers, &mut sends);
            sends.push(Sent::Key(code, true));
            self.held.insert(code, modifier(keysym).map_or(0, |(bit, _)| bit));
        } else {
            sends.push(Sent::Key(code, false));
            self.held.remove(&code);
        }
        if !pressed || modifier(keysym).is_some() {
            self.tell(down(&self.held), &mut sends);
        }
        sends
    }
}

/// The viewer's pointer and keyboard, on this desktop.
pub struct Control {
    conn: Connection,
    pointer: ZwlrVirtualPointerV1,
    keyboard: ZwpVirtualKeyboardV1,
    keys: Mutex<Keys>,
    start: Instant,
}

impl Desktop {
    /// Input for the screen `want` is: absolute positions land on its output.
    pub fn control(self, want: &Want) -> Result<Control, String> {
        let Desktop { conn, mut queue, mut state, seat, pointers, keyboards } = self;
        let qh = queue.handle();
        let found = pick(&state.places, want);
        let output = found.filter(|_| pointers.version() >= 2).map(|i| state.outputs[i].clone());
        let looked = want.name.is_some() || want.position.is_some() || want.size.is_some();
        match found.and_then(|i| state.places[i].name.clone()) {
            Some(name) => eprintln!("linksy-screen: the viewer's pointer and keyboard drive {name} (virtual input)"),
            None if looked => eprintln!("linksy-screen: the viewer's pointer and keyboard drive this desktop (virtual input); the shared screen's output wasn't found, so taps span every screen"),
            None => eprintln!("linksy-screen: the viewer's pointer and keyboard drive this desktop (virtual input)"),
        }
        let pointer = match &output {
            Some(o) => pointers.create_virtual_pointer_with_output(Some(&seat), Some(o), &qh, ()),
            None => pointers.create_virtual_pointer(Some(&seat), &qh, ()),
        };
        let keyboard = keyboards.create_virtual_keyboard(&seat, &qh, ());
        let control = Control { conn, pointer, keyboard, keys: Mutex::new(Keys::default()), start: Instant::now() };
        control.upload(&[])?;
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;
        // Events (outputs changing, an error) are read on their own, so they never pile up
        std::thread::spawn(move || while queue.blocking_dispatch(&mut state).is_ok() {});
        Ok(control)
    }
}

impl Control {
    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    pub fn apply(&self, msg: &ControlMsg) -> Result<(), String> {
        let (p, t) = (&self.pointer, self.time());
        match *msg {
            ControlMsg::Pointer { x, y } => {
                let at = |v: f64| ((v.clamp(0.0, 1.0) * EXTENT as f64) as u32).min(EXTENT - 1);
                p.motion_absolute(t, at(x), at(y), EXTENT, EXTENT);
                p.frame();
            }
            ControlMsg::PointerBy { dx, dy } => {
                p.motion(t, dx, dy);
                p.frame();
            }
            ControlMsg::Button { button, pressed } => {
                p.button(t, button.evdev() as u32, if pressed { ButtonState::Pressed } else { ButtonState::Released });
                p.frame();
            }
            ControlMsg::Scroll { dx, dy, discrete: true } => {
                p.axis_source(AxisSource::Wheel);
                for (axis, steps) in [(Axis::VerticalScroll, dy.round() as i32), (Axis::HorizontalScroll, dx.round() as i32)] {
                    if steps != 0 {
                        p.axis_discrete(t, axis, steps as f64 * 15.0, steps);
                    }
                }
                p.frame();
            }
            ControlMsg::Scroll { dx, dy, discrete: false } => {
                p.axis_source(AxisSource::Continuous);
                for (axis, value) in [(Axis::VerticalScroll, dy), (Axis::HorizontalScroll, dx)] {
                    if value != 0.0 {
                        p.axis(t, axis, value);
                    }
                }
                p.frame();
            }
            ControlMsg::Key { keysym, pressed, .. } => self.key(keysym, pressed)?,
            ControlMsg::Text { ref text } => {
                for keysym in text.chars().map(crate::portal::keysym) {
                    self.key(keysym, true)?;
                    self.key(keysym, false)?;
                }
            }
            ControlMsg::TermInput { .. } | ControlMsg::TermResize { .. } | ControlMsg::TermClose => {}
        }
        self.conn.flush().map_err(|e| e.to_string())
    }

    fn key(&self, keysym: u32, pressed: bool) -> Result<(), String> {
        let mut keys = self.keys.lock().unwrap();
        for send in keys.key(keysym, pressed) {
            match send {
                Sent::Keymap => self.upload(&keys.extra)?,
                Sent::Modifiers(modifiers) => self.keyboard.modifiers(modifiers, 0, 0, 0),
                Sent::Key(code, down) => self.keyboard.key(self.time(), code, down as u32),
            }
        }
        Ok(())
    }

    /// Give the compositor the keymap, with `extra` on its spare levels.
    fn upload(&self, extra: &[u32]) -> Result<(), String> {
        let text = keymap(extra);
        // SAFETY: a new file of our own, owned by `file` from here
        let mut file = unsafe {
            let fd = libc::memfd_create(c"linksy-keymap".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            std::fs::File::from_raw_fd(fd)
        };
        file.write_all(text.as_bytes()).and_then(|_| file.write_all(&[0])).map_err(|e| e.to_string())?;
        // Format 1: XKB, as text
        self.keyboard.keymap(1, file.as_fd(), text.len() as u32 + 1);
        Ok(())
    }

    /// Release what's still down: a release that never came can't leave a key held here.
    pub fn release_keys(&self) {
        let mut keys = self.keys.lock().unwrap();
        for (code, _) in std::mem::take(&mut keys.held) {
            self.keyboard.key(self.time(), code, 0);
        }
        self.keyboard.modifiers(0, 0, 0, 0);
        keys.told = 0;
        let _ = self.conn.flush();
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.pointer.destroy();
        self.keyboard.destroy();
        let _ = self.conn.flush();
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &WlRegistry, _: wayland_client::protocol::wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlOutput, usize> for State {
    fn event(state: &mut Self, _: &WlOutput, event: wl_output::Event, &i: &usize, _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_output::Event::Mode { flags: WEnum::Value(flags), width, height, .. } if flags.contains(wl_output::Mode::Current) => state.places[i].mode = Some((width, height)),
            wl_output::Event::Name { name } => state.places[i].name = Some(name),
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for State {
    fn event(state: &mut Self, _: &ZxdgOutputV1, event: zxdg_output_v1::Event, &i: &usize, _: &Connection, _: &QueueHandle<Self>) {
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => state.places[i].position = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => state.places[i].logical = Some((width, height)),
            zxdg_output_v1::Event::Name { name } => {
                state.places[i].name.get_or_insert(name);
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ZxdgOutputManagerV1);
delegate_noop!(State: ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ZwlrVirtualPointerV1);
delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);

#[cfg(test)]
mod tests {
    use std::ffi::{CString, c_char, c_int, c_void};

    use super::*;

    fn place(name: &str, position: (i32, i32), logical: (i32, i32), mode: (i32, i32)) -> Place {
        Place { name: Some(name.into()), position: Some(position), logical: Some(logical), mode: Some(mode) }
    }

    #[test]
    fn finds_the_shared_output() {
        let two = [place("DP-1", (0, 0), (1920, 1080), (1920, 1080)), place("HDMI-A-1", (1920, 0), (1280, 720), (2560, 1440))];
        let want = |name: Option<&str>, position, size| Want { name: name.map(Into::into), position, size };
        // A headless output by its name
        assert_eq!(pick(&two, &want(Some("HDMI-A-1"), None, None)), Some(1));
        assert_eq!(pick(&two, &want(Some("HEADLESS-1"), None, None)), None);
        // Where the portal says the stream is
        assert_eq!(pick(&two, &want(None, Some((1920, 0)), Some((1920, 1080)))), Some(1));
        // Only its size, in pixels or on the desktop
        assert_eq!(pick(&two, &want(None, None, Some((2560, 1440)))), Some(1));
        assert_eq!(pick(&two, &want(None, None, Some((1920, 1080)))), Some(0));
        // Two the same: neither, unless one is where the stream is
        let twins = [place("DP-1", (0, 0), (1920, 1080), (1920, 1080)), place("DP-2", (1920, 0), (1920, 1080), (1920, 1080))];
        assert_eq!(pick(&twins, &want(None, None, Some((1920, 1080)))), None);
        assert_eq!(pick(&twins, &want(None, Some((0, 0)), Some((1920, 1080)))), Some(0));
        // One output: that one
        assert_eq!(pick(&twins[..1], &Want::default()), Some(0));
    }

    #[test]
    fn keymap_is_a_us_keyboard() {
        let map = keymap(&[0xf1, 0x10020ac]);
        assert!(map.contains("<K31> = 39;") && map.contains("<K63> = 71;"));
        assert!(map.contains("key <K31> { type = \"LINKSY\", [ 0x73, 0x53, NoSymbol, NoSymbol ] };"));
        assert!(map.contains("key <K2> { type = \"LINKSY\", [ 0x31, 0x21, 0xf1, NoSymbol ] };"));
        assert!(map.contains("key <K3> { type = \"LINKSY\", [ 0x32, 0x40, 0x10020ac, NoSymbol ] };"));
        assert!(map.contains("key <K63> { [ 0xffc2 ] };"));
        assert!(map.contains("modifier_map Shift { <K42> };"));
        // No two keys on one code
        let mut codes: Vec<u32> = typing().into_iter().chain(NAMED.iter().map(|&(_, code)| code)).collect();
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), typing().len() + NAMED.len());
    }

    fn typed(keys: &mut Keys, text: &str) -> Vec<Sent> {
        text.chars().map(crate::portal::keysym).flat_map(|keysym| [keys.key(keysym, true), keys.key(keysym, false)]).flatten().collect()
    }

    #[test]
    fn types_on_the_keys_a_us_keyboard_has() {
        use Sent::*;
        let mut keys = Keys::default();
        // linksy-desktop#126: s was on the code of no key, and F5 on the power key's
        assert_eq!(typed(&mut keys, "s"), [Key(31, true), Key(31, false)]);
        assert_eq!(keys.key(0xffc2, true), [Key(63, true)]);
        assert_eq!(keys.key(0xffc2, false), [Key(63, false)]);
        assert_eq!(typed(&mut keys, "S?"), [Modifiers(SHIFT), Key(31, true), Key(31, false), Modifiers(0), Modifiers(SHIFT), Key(53, true), Key(53, false), Modifiers(0)]);
        // What a US keyboard doesn't type: a spare level, the same one next time
        assert_eq!(typed(&mut keys, "ñ"), [Keymap, Modifiers(ALTGR), Key(2, true), Key(2, false), Modifiers(0)]);
        assert_eq!(typed(&mut keys, "¿ñ")[..4], [Keymap, Modifiers(ALTGR), Key(3, true), Key(3, false)]);
        assert_eq!(typed(&mut keys, "ñ"), [Modifiers(ALTGR), Key(2, true), Key(2, false), Modifiers(0)]);
    }

    #[test]
    fn held_modifiers_stay_but_for_the_level() {
        use Sent::*;
        let mut keys = Keys::default();
        assert_eq!(keys.key(0xffe3, true), [Key(29, true), Modifiers(4)]);
        assert_eq!(typed(&mut keys, "c"), [Key(46, true), Key(46, false)]);
        assert_eq!(typed(&mut keys, "C"), [Modifiers(4 | SHIFT), Key(46, true), Key(46, false), Modifiers(4)]);
        assert_eq!(keys.key(0xffe3, false), [Key(29, false), Modifiers(0)]);
        // Shift held: a letter is its capital, Tab goes back, and a 7 stays a 7
        assert_eq!(keys.key(0xffe1, true), [Key(42, true), Modifiers(SHIFT)]);
        assert_eq!(typed(&mut keys, "a"), [Key(30, true), Key(30, false)]);
        assert_eq!(keys.key(0xfe20, true), [Key(15, true)]);
        assert_eq!(keys.key(0xfe20, false), [Key(15, false)]);
        assert_eq!(typed(&mut keys, "7"), [Modifiers(0), Key(8, true), Key(8, false), Modifiers(SHIFT)]);
        // The capital let go after Shift, as its small letter: the same key
        assert_eq!(keys.key(0x41, true), [Key(30, true)]);
        assert_eq!(keys.key(0xffe1, false), [Key(42, false), Modifiers(0)]);
        assert_eq!(keys.key(0x61, false), [Key(30, false)]);
        assert!(keys.held.is_empty());
        // A shortcut keeps its Shift: Ctrl+Shift+1 arrives as that
        assert_eq!(keys.key(0xffe3, true), [Key(29, true), Modifiers(4)]);
        assert_eq!(keys.key(0xffe1, true), [Key(42, true), Modifiers(4 | SHIFT)]);
        assert_eq!(typed(&mut keys, "1"), [Key(2, true), Key(2, false)]);
        assert_eq!(keys.key(0xffe1, false), [Key(42, false), Modifiers(4)]);
        assert_eq!(keys.key(0xffe3, false), [Key(29, false), Modifiers(0)]);
        // Let go without a press, and of what has no key: nothing new
        assert_eq!(keys.key(0x1000444, false), []);
    }

    #[test]
    fn spare_levels_are_taken_again_when_all_are() {
        let mut keys = Keys::default();
        let places = 2 * typing().len();
        let cyrillic: String = (0x400..0x400 + places as u32).filter_map(char::from_u32).collect();
        typed(&mut keys, &cyrillic);
        assert_eq!(keys.extra.len(), places);
        // The first one's key is held: its place isn't taken
        keys.key(0x1000400, true);
        typed(&mut keys, "αβγ");
        assert_eq!(keys.extra.len(), places);
        assert_eq!(keys.find(0x1000400), Some((2, Some(2))));
        assert_eq!(keys.find(0x1000401), None);
        assert_eq!(keys.find(0x10003b3), Some((5, Some(2))));
    }

    /// libxkbcommon, which compositors and apps read a keymap with. It's opened as they
    /// open it, when it's here: nothing links it.
    struct Xkb {
        context: *mut c_void,
        keymap_new_from_string: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, c_int) -> *mut c_void,
        keymap_new_from_names: unsafe extern "C" fn(*mut c_void, *const [*const c_char; 5], c_int) -> *mut c_void,
        state_new: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
        state_update_mask: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, u32) -> c_int,
        state_key_get_one_sym: unsafe extern "C" fn(*mut c_void, u32) -> u32,
        keysym_to_utf32: unsafe extern "C" fn(u32) -> u32,
    }

    impl Xkb {
        #[allow(clippy::missing_transmute_annotations)]
        fn open() -> Option<Xkb> {
            // SAFETY: each function is given the type xkbcommon.h declares it with
            unsafe {
                let lib = libc::dlopen(c"libxkbcommon.so.0".as_ptr(), libc::RTLD_NOW);
                if lib.is_null() {
                    return None;
                }
                macro_rules! function {
                    ($name:literal) => {
                        std::mem::transmute::<*mut c_void, _>(libc::dlsym(lib, $name.as_ptr()))
                    };
                }
                let context_new: unsafe extern "C" fn(c_int) -> *mut c_void = function!(c"xkb_context_new");
                Some(Xkb {
                    context: context_new(0),
                    keymap_new_from_string: function!(c"xkb_keymap_new_from_string"),
                    keymap_new_from_names: function!(c"xkb_keymap_new_from_names"),
                    state_new: function!(c"xkb_state_new"),
                    state_update_mask: function!(c"xkb_state_update_mask"),
                    state_key_get_one_sym: function!(c"xkb_state_key_get_one_sym"),
                    keysym_to_utf32: function!(c"xkb_keysym_to_utf32"),
                })
            }
        }

        /// A keyboard with this keymap and nothing held.
        fn keyboard(&self, keymap: &str) -> *mut c_void {
            let text = CString::new(keymap).unwrap();
            // SAFETY: a string that ends, read as XKB text (format 1)
            let state = unsafe { (self.state_new)((self.keymap_new_from_string)(self.context, text.as_ptr(), 1, 0)) };
            assert!(!state.is_null(), "libxkbcommon can't read the keymap");
            state
        }

        /// A real keyboard with this layout, when the layouts are installed here.
        fn layout(&self, layout: &str) -> Option<*mut c_void> {
            let layout = CString::new(layout).unwrap();
            let names = [c"evdev".as_ptr(), c"pc105".as_ptr(), layout.as_ptr(), c"".as_ptr(), c"".as_ptr()];
            // SAFETY: the five strings of xkb_rule_names, all ending
            let state = unsafe { (self.state_new)((self.keymap_new_from_names)(self.context, &names, 0)) };
            (!state.is_null()).then_some(state)
        }

        /// The keysym of the key with this evdev code, with what the keyboard holds.
        fn keysym(&self, keyboard: *mut c_void, code: u32) -> u32 {
            // SAFETY: a keyboard of ours
            unsafe { (self.state_key_get_one_sym)(keyboard, code + 8) }
        }

        fn types(&self, keysym: u32) -> Option<char> {
            // SAFETY: takes any number
            char::from_u32(unsafe { (self.keysym_to_utf32)(keysym) }).filter(|&c| c != '\0')
        }
    }

    /// What an app that reads the keymap and the modifiers gets when `text` is typed.
    fn arrives(xkb: &Xkb, keys: &mut Keys, text: &str) -> String {
        let mut keyboard = xkb.keyboard(&keymap(&keys.extra));
        let mut out = String::new();
        for c in text.chars() {
            for pressed in [true, false] {
                for send in keys.key(crate::portal::keysym(c), pressed) {
                    match send {
                        Sent::Keymap => keyboard = xkb.keyboard(&keymap(&keys.extra)),
                        // SAFETY: a keyboard of ours
                        Sent::Modifiers(modifiers) => drop(unsafe { (xkb.state_update_mask)(keyboard, modifiers, 0, 0, 0, 0, 0) }),
                        Sent::Key(code, true) => out.extend(xkb.types(xkb.keysym(keyboard, code))),
                        Sent::Key(_, false) => {}
                    }
                }
            }
        }
        out
    }

    #[test]
    fn what_is_typed_arrives() {
        let Some(xkb) = Xkb::open() else { return eprintln!("skipped: no libxkbcommon here") };
        let mut keys = Keys::default();
        // linksy-desktop#126, and what Spanish adds
        let text = "prueba sabrosa sol sapo si esta asi camion cancion áéíóúñ ÁÉÍÓÚÑ ¿¡";
        assert_eq!(arrives(&xkb, &mut keys, text), text);
        let ascii: String = (' '..='~').collect();
        assert_eq!(arrives(&xkb, &mut keys, &ascii), ascii);
        // More than the spare levels hold at once
        let many: String = ('а'..='я').chain('Α'..='Ω').chain('α'..='ω').chain('À'..='ÿ').collect();
        assert!(many.chars().count() > 2 * typing().len());
        assert_eq!(arrives(&xkb, &mut keys, &many), many);
        assert_eq!(arrives(&xkb, &mut keys, "€ 日本語 😀 ñ"), "€ 日本語 😀 ñ");
    }

    #[test]
    fn each_key_is_that_key_on_a_real_keyboard() {
        let Some(xkb) = Xkb::open() else { return eprintln!("skipped: no libxkbcommon here") };
        for layout in ["us", "es", "latam"] {
            let Some(real) = xkb.layout(layout) else { return eprintln!("skipped: no {layout} layout here") };
            // A key that types here types there, or is a dead key: never a modifier or a media key
            for code in typing().into_iter().chain([57]) {
                let there = xkb.keysym(real, code);
                assert!(xkb.types(there).is_some() || (0xfe50..=0xfe93).contains(&there), "{layout}: key {code} is {there:#x}");
            }
            for &(keysym, code) in NAMED.iter().filter(|&&(_, code)| code != 57) {
                let there = xkb.keysym(real, code);
                // Right Alt is AltGr on es and latam: a modifier still
                assert!(there == keysym || modifier(there).is_some() && modifier(keysym).is_some(), "{layout}: key {code} is {there:#x}, not {keysym:#x}");
            }
        }
    }
}

/// Needs a wlroots compositor, e.g. a headless Sway (`WLR_BACKENDS=headless sway`), with
/// WAYLAND_DISPLAY set to it.
#[cfg(test)]
mod compositor_tests {
    use super::*;

    /// Types LINKSY_TEST_TEXT into the window in front, to read there (`wev -f wl_keyboard`,
    /// a browser's text box).
    #[test]
    #[ignore = "needs Sway or another wlroots compositor"]
    fn types_a_text() {
        let text = std::env::var("LINKSY_TEST_TEXT").unwrap();
        let control = desktop().expect("no virtual input here").control(&Want::default()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        control.apply(&ControlMsg::Text { text }).unwrap();
        control.release_keys();
        std::thread::sleep(std::time::Duration::from_millis(300));
    }

    #[test]
    #[ignore = "needs Sway or another wlroots compositor"]
    fn types_and_points_on_a_named_output() {
        let name = std::env::var("LINKSY_TEST_OUTPUT").ok();
        let control = desktop().expect("no virtual input here").control(&Want { name, ..Default::default() }).unwrap();
        for msg in [
            ControlMsg::Pointer { x: 0.5, y: 0.5 },
            ControlMsg::Button { button: linksy_core::protocol::MouseButton::Left, pressed: true },
            ControlMsg::Button { button: linksy_core::protocol::MouseButton::Left, pressed: false },
            ControlMsg::Text { text: "Hi, ñ€ç ÑÉ!".into() },
            ControlMsg::Key { keysym: 0xffe1, pressed: true, code: None },
            ControlMsg::Text { text: "a".into() },
            ControlMsg::Key { keysym: 0xffe1, pressed: false, code: None },
            ControlMsg::Scroll { dx: 0.0, dy: 2.0, discrete: true },
            ControlMsg::Scroll { dx: 0.0, dy: 30.0, discrete: false },
            ControlMsg::PointerBy { dx: 10.0, dy: -5.0 },
        ] {
            control.apply(&msg).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        control.release_keys();
    }
}
