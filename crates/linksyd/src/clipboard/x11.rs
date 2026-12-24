//! The clipboard through the X server: each change as it happens (XFixes), and its text,
//! read here rather than by xclip so the types beside it are known too. GNOME's Wayland
//! session lets no background program watch its clipboard, but it shows it to X programs
//! (XWayland), so this is what watches there as well.

use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use linksy_core::MAX_CLIPBOARD;
use tokio::sync::mpsc::UnboundedSender;
use tracing::debug;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, Property, Window, WindowClass};
use x11rb::rust_connection::RustConnection;

use super::Note;

/// How long an application gets to hand over what it holds.
const ANSWER: Duration = Duration::from_secs(2);
const UTF8: &str = "UTF8_STRING";
const PLAIN: &str = "text/plain;charset=utf-8";

pub(super) struct Watch {
    conn: Arc<RustConnection>,
    window: Window,
    wake: Atom,
}

impl Watch {
    /// What's on the clipboard now comes first, then each change.
    pub(super) fn start(notes: UnboundedSender<Note>) -> Result<Self, String> {
        fn s(e: impl ToString) -> String {
            e.to_string()
        }
        let (conn, screen) = x11rb::connect(None).map_err(s)?;
        conn.xfixes_query_version(5, 0).map_err(s)?.reply().map_err(s)?;
        let atom = |name: &str| conn.intern_atom(false, name.as_bytes()).map_err(s)?.reply().map(|r| r.atom).map_err(s);
        let clipboard = atom("CLIPBOARD")?;
        let wake = atom("LINKSY_WAKE")?;
        let reader = Reader {
            window: conn.generate_id().map_err(s)?,
            clipboard,
            targets: atom("TARGETS")?,
            incr: atom("INCR")?,
            slot: atom("LINKSY_CLIPBOARD")?,
            wake,
            known: [(atom(UTF8)?, UTF8), (atom(PLAIN)?, PLAIN), (atom(super::SECRET)?, super::SECRET), (atom(super::FILES)?, super::FILES)],
            conn: Arc::new(conn),
        };
        let (conn, window) = (reader.conn.clone(), reader.window);
        let root = conn.setup().roots[screen].root;
        let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        conn.create_window(x11rb::COPY_DEPTH_FROM_PARENT, window, root, 0, 0, 1, 1, 0, WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT, &aux).map_err(s)?;
        let mask = SelectionEventMask::SET_SELECTION_OWNER | SelectionEventMask::SELECTION_WINDOW_DESTROY | SelectionEventMask::SELECTION_CLIENT_CLOSE;
        conn.xfixes_select_selection_input(window, clipboard, mask).map_err(s)?.check().map_err(s)?;
        std::thread::Builder::new().name("clipboard".into()).spawn(move || reader.run(notes)).map_err(s)?;
        Ok(Self { conn, window, wake })
    }

    /// Read the clipboard again, as if it had just changed.
    pub(super) fn refresh(&self) {
        self.wake(1);
    }

    fn wake(&self, what: u32) {
        let event = ClientMessageEvent::new(32, self.window, self.wake, [what, 0, 0, 0, 0]);
        let _ = self.conn.send_event(false, self.window, EventMask::NO_EVENT, event);
        let _ = self.conn.flush();
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.wake(0);
    }
}

/// Why a read ended early.
enum Halt {
    /// The clipboard changed hands meanwhile: what was being read is no longer it.
    Changed,
    Stop,
    /// The X server no longer answers.
    Gone,
}

struct Reader {
    conn: Arc<RustConnection>,
    window: Window,
    clipboard: Atom,
    targets: Atom,
    incr: Atom,
    /// The property answers are put in.
    slot: Atom,
    wake: Atom,
    /// The types that decide whether the text may go, and how to ask for it.
    known: [(Atom, &'static str); 4],
}

impl Reader {
    fn run(self, notes: UnboundedSender<Note>) {
        let mut read = true;
        loop {
            if read {
                match self.text() {
                    Ok(text) => {
                        read = false;
                        if notes.send(Note::Copied(text)).is_err() {
                            return;
                        }
                    }
                    // The application taking it over may still be setting it up
                    Err(Halt::Changed) => {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    Err(Halt::Stop) => return,
                    Err(Halt::Gone) => {
                        let _ = notes.send(Note::WatchEnded);
                        return;
                    }
                }
            }
            match self.conn.wait_for_event() {
                Ok(Event::XfixesSelectionNotify(_)) => {
                    std::thread::sleep(Duration::from_millis(50));
                    read = true;
                }
                Ok(Event::ClientMessage(m)) if m.type_ == self.wake => {
                    if m.data.as_data32()[0] == 0 {
                        return;
                    }
                    read = true;
                }
                Ok(_) => {}
                Err(e) => {
                    debug!("clipboard watch ended: {e}");
                    let _ = notes.send(Note::WatchEnded);
                    return;
                }
            }
        }
    }

    /// The clipboard's text, when it's text that may go to other devices by itself.
    fn text(&self) -> Result<Option<String>, Halt> {
        let Some(types) = self.convert(self.targets, 16 << 10)? else { return Ok(None) };
        let types: Vec<Atom> = types.as_chunks::<4>().0.iter().map(|a| u32::from_ne_bytes(*a)).collect();
        let named: Vec<&str> = self.known.iter().filter(|(atom, _)| types.contains(atom)).map(|(_, name)| *name).collect();
        if !super::may_sync(&named) {
            return Ok(None);
        }
        let Some((as_text, _)) = self.known.iter().find(|(atom, name)| [UTF8, PLAIN].contains(name) && types.contains(atom)) else { return Ok(None) };
        Ok(self.convert(*as_text, MAX_CLIPBOARD)?.and_then(|bytes| String::from_utf8(bytes).ok()).filter(|text| super::fits(text)))
    }

    /// Ask the clipboard's owner for it as `target`. None: it has no such thing, didn't
    /// answer in time, or it is more than `max` bytes.
    fn convert(&self, target: Atom, max: usize) -> Result<Option<Vec<u8>>, Halt> {
        let c = &*self.conn;
        let asked = c.convert_selection(self.window, self.clipboard, target, self.slot, x11rb::CURRENT_TIME).is_ok() && c.flush().is_ok();
        if !asked {
            return Err(Halt::Gone);
        }
        let until = Instant::now() + ANSWER;
        loop {
            match self.next(until)? {
                Some(Event::SelectionNotify(e)) if e.requestor == self.window && e.target == target => {
                    if e.property == x11rb::NONE {
                        return Ok(None);
                    }
                    break;
                }
                Some(_) => {}
                None => return Ok(None),
            }
        }
        let property = |delete: bool, words: u32| c.get_property(delete, self.window, self.slot, AtomEnum::ANY, 0, words).ok().and_then(|r| r.reply().ok()).ok_or(Halt::Gone);
        let first = property(true, (max / 4 + 1) as u32)?;
        if first.type_ != self.incr {
            return Ok((first.bytes_after == 0 && first.value.len() <= max).then_some(first.value));
        }
        // In pieces: the next one comes once the last is deleted, and an empty one ends it.
        // What's past `max` is still taken, so the application isn't left waiting.
        let _ = c.flush();
        let mut all = Some(Vec::new());
        loop {
            match self.next(until)? {
                Some(Event::PropertyNotify(e)) if e.window == self.window && e.atom == self.slot && e.state == Property::NEW_VALUE => {
                    let piece = property(true, u32::MAX)?.value;
                    if piece.is_empty() {
                        return Ok(all);
                    }
                    all = all.filter(|a| a.len() + piece.len() <= max).map(|mut a| {
                        a.extend_from_slice(&piece);
                        a
                    });
                }
                Some(_) => {}
                None => return Ok(None),
            }
        }
    }

    /// The next event, waiting until `until` at most. A new owner, or being told to stop,
    /// ends whatever was going on.
    fn next(&self, until: Instant) -> Result<Option<Event>, Halt> {
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(Event::XfixesSelectionNotify(_))) => return Err(Halt::Changed),
                Ok(Some(Event::ClientMessage(m))) if m.type_ == self.wake && m.data.as_data32()[0] == 0 => return Err(Halt::Stop),
                Ok(Some(event)) => return Ok(Some(event)),
                Ok(None) => {}
                Err(_) => return Err(Halt::Gone),
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let mut fd = libc::pollfd { fd: self.conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd, for the time the call takes
            unsafe { libc::poll(&mut fd, 1, left.as_millis() as i32) };
        }
    }
}
