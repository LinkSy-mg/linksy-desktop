//! This Mac's volume for other devices: what `volume.rs` is on Linux, through CoreAudio instead
//! of wpctl or pactl. Read every second while a device watches it, and sent when it changed.

use std::collections::HashSet;
use std::ffi::{c_char, c_void};
use std::sync::Mutex;
use std::time::Duration;

use linksy_core::{Event, Fingerprint, Node, VolumeState};
use tokio::sync::Notify;
use tokio::sync::broadcast::error::RecvError;

/// Told when a watched volume changed, for the decks that show it.
pub static CHANGED: Notify = Notify::const_new();

pub fn available() -> bool {
    true
}

pub async fn run(node: Node) {
    let mut events = node.subscribe();
    let mut watchers: HashSet<Fingerprint> = HashSet::new();
    let mut last: Option<(f64, bool)> = None;
    let mut every = tokio::time::interval(Duration::from_secs(1));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(Event::VolumeWatch { from, on: true }) => {
                    watchers.insert(from.id);
                    // The newcomer gets it even when it didn't change
                    last = None;
                }
                Ok(Event::VolumeWatch { from, on: false }) => {
                    watchers.remove(&from.id);
                }
                Ok(Event::Disconnected { id }) => {
                    watchers.remove(&id);
                }
                Ok(Event::VolumeSet { level, muted, .. }) => {
                    set_output(level, muted);
                }
                Ok(_) | Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            },
            _ = every.tick() => {}
        }
        let Some(now) = read().filter(|_| !watchers.is_empty()) else { continue };
        if last.is_some_and(|l| (l.0 - now.0).abs() < 0.005 && l.1 == now.1) {
            continue;
        }
        last = Some(now);
        CHANGED.notify_one();
        let seq = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        let state = VolumeState { seq, level: now.0.clamp(0.0, 1.0), muted: now.1 };
        for id in watchers.clone() {
            if node.send_volume_state(&id, &state).await.is_err() {
                watchers.remove(&id);
            }
        }
    }
}

/// The default output's level and mute now.
pub async fn output_state() -> Option<(f64, bool)> {
    read()
}

/// Whether the default microphone is muted now.
pub async fn mic_muted() -> Option<bool> {
    mic()
}

pub async fn set_level(level: f64) {
    set_output(Some(level), None);
}

/// Mute the default output (or microphone) if it isn't, else unmute it.
pub async fn toggle_mute(microphone: bool) {
    if microphone {
        if let Some(muted) = mic() {
            set_mic(!muted);
        }
    } else if let Some((_, muted)) = read() {
        set_output(None, Some(!muted));
    }
}

/// The default output's name ("MacBook Air Speakers").
pub async fn output_name() -> Option<String> {
    outputs().into_iter().find(|(_, _, default)| *default).map(|(_, name, _)| name)
}

/// Make the next output the default; after the last, the first again.
pub async fn next_output() {
    let outputs = outputs();
    if outputs.len() > 1 {
        let next = outputs.iter().position(|(_, _, default)| *default).map_or(0, |i| (i + 1) % outputs.len());
        set(SYSTEM, DEFAULT_OUTPUT, GLOBAL, outputs[next].0);
    }
}

type ObjectId = u32;
type Status = i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

const fn code(c: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*c)
}

const SYSTEM: ObjectId = 1;
const GLOBAL: u32 = code(b"glob");
const OUTPUT: u32 = code(b"outp");
const INPUT: u32 = code(b"inpt");
const DEVICES: u32 = code(b"dev#");
const DEFAULT_OUTPUT: u32 = code(b"dOut");
const DEFAULT_INPUT: u32 = code(b"dIn ");
/// The level macOS's own slider sets: one for the whole device, whatever its channels.
const MAIN_VOLUME: u32 = code(b"vmvc");
const MUTE: u32 = code(b"mute");
const NAME: u32 = code(b"lnam");
const STREAMS: u32 = code(b"stm#");
const CAN_BE_DEFAULT: u32 = code(b"dflt");
const UTF8: u32 = 0x0800_0100;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectHasProperty(id: ObjectId, address: *const Address) -> u8;
    fn AudioObjectGetPropertyDataSize(id: ObjectId, address: *const Address, qualifier_size: u32, qualifier: *const c_void, size: *mut u32) -> Status;
    fn AudioObjectGetPropertyData(id: ObjectId, address: *const Address, qualifier_size: u32, qualifier: *const c_void, size: *mut u32, data: *mut c_void) -> Status;
    fn AudioObjectSetPropertyData(id: ObjectId, address: *const Address, qualifier_size: u32, qualifier: *const c_void, size: u32, data: *const c_void) -> Status;
}

// Linked for the main volume, which AudioToolbox adds to every device
#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringGetCString(string: *const c_void, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFRelease(object: *const c_void);
}

/// A fixed-size property that CoreAudio fills as plain data.
trait Plain: Copy + Default {}
impl Plain for u32 {}
impl Plain for f32 {}

fn get<T: Plain>(id: ObjectId, selector: u32, scope: u32) -> Option<T> {
    let address = Address { selector, scope, element: 0 };
    let (mut value, mut size) = (T::default(), size_of::<T>() as u32);
    // SAFETY: `size` is the room in `value`, which takes any bit pattern
    let status = unsafe { AudioObjectGetPropertyData(id, &address, 0, std::ptr::null(), &mut size, (&raw mut value).cast()) };
    (status == 0 && size as usize == size_of::<T>()).then_some(value)
}

fn set<T: Plain>(id: ObjectId, selector: u32, scope: u32, value: T) -> bool {
    let address = Address { selector, scope, element: 0 };
    // SAFETY: reads size_of::<T>() bytes from `value`
    unsafe { AudioObjectSetPropertyData(id, &address, 0, std::ptr::null(), size_of::<T>() as u32, (&raw const value).cast()) == 0 }
}

fn size_of_property(id: ObjectId, selector: u32, scope: u32) -> usize {
    let address = Address { selector, scope, element: 0 };
    let mut size = 0;
    // SAFETY: only writes `size`
    match unsafe { AudioObjectGetPropertyDataSize(id, &address, 0, std::ptr::null(), &mut size) } {
        0 => size as usize,
        _ => 0,
    }
}

fn has(id: ObjectId, selector: u32, scope: u32) -> bool {
    // SAFETY: only reads the address
    unsafe { AudioObjectHasProperty(id, &Address { selector, scope, element: 0 }) != 0 }
}

fn default_device(selector: u32) -> Option<ObjectId> {
    get::<u32>(SYSTEM, selector, GLOBAL).filter(|id| *id != 0)
}

fn name(id: ObjectId) -> Option<String> {
    let address = Address { selector: NAME, scope: GLOBAL, element: 0 };
    let (mut string, mut size) = (std::ptr::null::<c_void>(), size_of::<*const c_void>() as u32);
    // SAFETY: the property is a CFString, returned retained in a pointer of this size
    if unsafe { AudioObjectGetPropertyData(id, &address, 0, std::ptr::null(), &mut size, (&raw mut string).cast()) } != 0 || string.is_null() {
        return None;
    }
    let mut buffer = [0u8; 512];
    // SAFETY: writes a NUL-terminated string in at most the buffer's size; released once
    let filled = unsafe {
        let filled = CFStringGetCString(string, buffer.as_mut_ptr().cast(), buffer.len() as isize, UTF8) != 0;
        CFRelease(string);
        filled
    };
    let text = std::ffi::CStr::from_bytes_until_nul(&buffer).ok()?.to_str().ok()?;
    (filled && !text.is_empty()).then(|| text.to_string())
}

/// The default output's level and mute. An output with a volume of its own only (HDMI, some
/// USB ones) has no level here.
fn read() -> Option<(f64, bool)> {
    let id = default_device(DEFAULT_OUTPUT)?;
    let level = get::<f32>(id, MAIN_VOLUME, OUTPUT)?;
    Some((f64::from(level), get::<u32>(id, MUTE, OUTPUT) == Some(1)))
}

fn set_output(level: Option<f64>, muted: Option<bool>) -> bool {
    let Some(id) = default_device(DEFAULT_OUTPUT) else { return false };
    let level = level.is_none_or(|l| set(id, MAIN_VOLUME, OUTPUT, l.clamp(0.0, 1.0) as f32));
    let muted = muted.is_none_or(|m| set(id, MUTE, OUTPUT, u32::from(m)));
    level && muted
}

/// The level a microphone with no mute of its own had before it was turned all the way down.
static MIC_LEVEL: Mutex<Option<(ObjectId, f32)>> = Mutex::new(None);

fn mic() -> Option<bool> {
    let id = default_device(DEFAULT_INPUT)?;
    if has(id, MUTE, INPUT) {
        return get::<u32>(id, MUTE, INPUT).map(|m| m == 1);
    }
    get::<f32>(id, MAIN_VOLUME, INPUT).map(|l| l == 0.0)
}

fn set_mic(muted: bool) -> bool {
    let Some(id) = default_device(DEFAULT_INPUT) else { return false };
    if has(id, MUTE, INPUT) {
        return set(id, MUTE, INPUT, u32::from(muted));
    }
    let mut kept = MIC_LEVEL.lock().unwrap_or_else(|e| e.into_inner());
    if muted {
        *kept = get::<f32>(id, MAIN_VOLUME, INPUT).filter(|l| *l > 0.0).map(|l| (id, l));
        return set(id, MAIN_VOLUME, INPUT, 0.0f32);
    }
    let level = kept.take().filter(|(of, _)| *of == id).map_or(0.75, |(_, l)| l);
    set(id, MAIN_VOLUME, INPUT, level)
}

/// An output that can be the default: its id, its name and whether it is.
fn outputs() -> Vec<(u32, String, bool)> {
    let count = size_of_property(SYSTEM, DEVICES, GLOBAL) / size_of::<ObjectId>();
    let mut ids = vec![0 as ObjectId; count];
    let mut size = (count * size_of::<ObjectId>()) as u32;
    let address = Address { selector: DEVICES, scope: GLOBAL, element: 0 };
    // SAFETY: `size` is the room in `ids`
    if count == 0 || unsafe { AudioObjectGetPropertyData(SYSTEM, &address, 0, std::ptr::null(), &mut size, ids.as_mut_ptr().cast()) } != 0 {
        return Vec::new();
    }
    ids.truncate(size as usize / size_of::<ObjectId>());
    let default = default_device(DEFAULT_OUTPUT);
    ids.into_iter()
        .filter(|id| size_of_property(*id, STREAMS, OUTPUT) > 0 && get::<u32>(*id, CAN_BE_DEFAULT, OUTPUT) != Some(0))
        .filter_map(|id| Some((id, name(id)?, Some(id) == default)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Mac with no sound at all (a CI machine) has nothing to read: no crash either way.
    #[test]
    fn reads_this_macs_sound() {
        if let Some((level, _)) = read() {
            assert!((0.0..=1.0).contains(&level), "{level}");
        }
        let outputs = outputs();
        assert!(outputs.iter().filter(|(_, _, default)| *default).count() <= 1, "{outputs:?}");
        assert!(outputs.iter().all(|(_, name, _)| !name.is_empty()));
    }
}
