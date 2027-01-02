//! The Mac's clipboard, for `clipboard.rs`: what wl-copy, xclip and the like do on Linux. macOS
//! tells nobody that it changed, it only counts the changes.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use objc2::AnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSImage, NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF, NSPasteboardWriting};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString, NSURL};
use tokio::sync::mpsc;

use crate::clipboard::{Copied, Note};

/// How often the clipboard is looked at while a device gets it.
const LOOK: Duration = Duration::from_millis(500);

/// What applications put beside something clipboard programs should leave alone: a password
/// (1Password, Bitwarden, KeePassXC, Apple's own) or something there for a moment only. See
/// nspasteboard.org.
const SECRET: [&str; 3] = ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType", "com.agilebits.onepassword"];

/// Hearing each copy, for as long as it is kept: what's there now, then each change.
pub struct Watch(Arc<AtomicBool>);

impl Watch {
    pub fn start(notes: mpsc::UnboundedSender<Note>) -> Self {
        let ending = Arc::new(AtomicBool::new(false));
        let ended = ending.clone();
        std::thread::spawn(move || {
            let mut last = None;
            while !ended.load(Ordering::Relaxed) {
                let now = autoreleasepool(|_| Pasteboard::general().changes());
                if last.replace(now) != Some(now) && notes.send(Note::Copied(sendable_text())).is_err() {
                    break;
                }
                std::thread::sleep(LOOK);
            }
        });
        Self(ending)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// The clipboard's text now, when it may go to another device by itself.
pub fn sendable_text() -> Option<String> {
    autoreleasepool(|_| Pasteboard::general().sendable_text()).filter(|t| t.len() <= linksy_core::MAX_CLIPBOARD)
}

/// What's on the clipboard, for Send Clipboard.
pub fn read() -> Option<Copied> {
    let clipboard = Pasteboard::general();
    let files = clipboard.files();
    if !files.is_empty() {
        return Some(Copied::Files(files));
    }
    // Text first: a spreadsheet's cells come with a picture of themselves
    clipboard.text().map(Copied::Text).or_else(|| clipboard.png().map(Copied::Png))
}

pub fn copy_text(text: &str) -> io::Result<()> {
    taken(Pasteboard::general().set_text(text))
}

/// As an image when it is one (`image`), so it pastes into a chat or editor, else as a file.
pub fn copy_file(path: &Path, image: bool) -> io::Result<()> {
    let clipboard = Pasteboard::general();
    taken(image && clipboard.set_image(&std::fs::read(path)?) || clipboard.set_file(path))
}

fn taken(done: bool) -> io::Result<()> {
    if done { Ok(()) } else { Err(io::Error::other("the clipboard didn't take it")) }
}

/// One clipboard: the Mac's, or in tests one of their own. Held by one thread at a time: AppKit
/// keeps what it read of it without a lock, and two threads reading it together crash.
struct Pasteboard(Retained<NSPasteboard>, #[allow(dead_code)] MutexGuard<'static, ()>);

fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

impl Pasteboard {
    fn general() -> Self {
        let alone = alone();
        Self(NSPasteboard::generalPasteboard(), alone)
    }

    /// Goes up each time something is copied.
    fn changes(&self) -> isize {
        self.0.changeCount()
    }

    fn types(&self) -> Vec<String> {
        self.0.types().map(|t| t.iter().map(|t| t.to_string()).collect()).unwrap_or_default()
    }

    fn has(&self, kind: &NSString) -> bool {
        self.types().iter().any(|t| *t == kind.to_string())
    }

    fn text(&self) -> Option<String> {
        // SAFETY: a constant of AppKit's
        autoreleasepool(|_| self.0.stringForType(unsafe { NSPasteboardTypeString })).map(|s| s.to_string()).filter(|s| !s.is_empty())
    }

    /// The text, when it may go to another device by itself: no secret, and no copied file
    /// (whose name comes as text too).
    fn sendable_text(&self) -> Option<String> {
        let types = self.types();
        // SAFETY: a constant of AppKit's
        if types.iter().any(|t| SECRET.contains(&t.as_str())) || self.has(unsafe { NSPasteboardTypeFileURL }) {
            return None;
        }
        let before = self.changes();
        // Still the clipboard that was checked
        self.text().filter(|_| self.changes() == before)
    }

    fn files(&self) -> Vec<PathBuf> {
        autoreleasepool(|_| {
            let Some(items) = self.0.pasteboardItems() else { return Vec::new() };
            items
                .iter()
                // SAFETY: a constant of AppKit's
                .filter_map(|i| i.stringForType(unsafe { NSPasteboardTypeFileURL }))
                .filter_map(|url| NSURL::URLWithString(&url))
                // Finder copies `file:///.file/id=…`: the path it stands for
                .filter_map(|url| url.filePathURL()?.path())
                .map(|p| PathBuf::from(p.to_string()))
                .collect()
        })
    }

    /// An image as PNG, whatever it was copied as.
    fn png(&self) -> Option<Vec<u8>> {
        autoreleasepool(|_| {
            // SAFETY: constants of AppKit's
            let (png, tiff) = unsafe { (NSPasteboardTypePNG, NSPasteboardTypeTIFF) };
            if let Some(data) = self.0.dataForType(png) {
                return Some(data.to_vec());
            }
            let image = NSBitmapImageRep::imageRepWithData(&*self.0.dataForType(tiff)?)?;
            // SAFETY: no properties are given, so none has a wrong type
            unsafe { image.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) }.map(|d| d.to_vec())
        })
    }

    fn set_text(&self, text: &str) -> bool {
        self.0.clearContents();
        // SAFETY: a constant of AppKit's
        self.0.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString })
    }

    /// A file, to paste into Finder or a message.
    fn set_file(&self, path: &Path) -> bool {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        self.write(ProtocolObject::from_retained(url))
    }

    /// An image, in the formats Mac programs paste. False when it can't be read as one.
    fn set_image(&self, data: &[u8]) -> bool {
        match NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(data)) {
            Some(image) => self.write(ProtocolObject::from_retained(image)),
            None => false,
        }
    }

    fn write(&self, object: Retained<ProtocolObject<dyn NSPasteboardWriting>>) -> bool {
        self.0.clearContents();
        self.0.writeObjects(&NSArray::from_retained_slice(&[object]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clipboard of the test's own: the person's is never touched.
    fn scratch() -> Pasteboard {
        let alone = alone();
        Pasteboard(NSPasteboard::pasteboardWithUniqueName(), alone)
    }

    #[test]
    fn many_threads_can_read_it() {
        let readers: Vec<_> = (0..8).map(|_| std::thread::spawn(|| (0..200).for_each(|_| drop(sendable_text())))).collect();
        readers.into_iter().for_each(|r| r.join().unwrap());
    }

    #[test]
    fn text_goes_on_and_comes_back() {
        let p = scratch();
        let before = p.changes();
        assert!(p.set_text("héllo 👋"));
        assert!(p.changes() > before);
        assert_eq!(p.text().as_deref(), Some("héllo 👋"));
        assert_eq!(p.sendable_text().as_deref(), Some("héllo 👋"));
        assert!(p.files().is_empty() && p.png().is_none());
    }

    #[test]
    fn a_password_never_goes_by_itself() {
        for kind in SECRET {
            let p = scratch();
            assert!(p.set_text("hunter2"));
            assert!(p.0.setString_forType(&NSString::new(), &NSString::from_str(kind)));
            assert_eq!(p.sendable_text(), None, "{kind}");
            assert_eq!(p.text().as_deref(), Some("hunter2"), "sent when asked for");
        }
    }

    #[test]
    fn a_copied_file_is_a_file_and_not_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("My File#1.txt");
        std::fs::write(&path, b"x").unwrap();
        let p = scratch();
        assert!(p.set_file(&path));
        assert_eq!(p.files(), vec![path]);
        assert_eq!(p.sendable_text(), None);
    }

    #[test]
    fn an_image_comes_back_as_png() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(4, 3, image::Rgb([200, 30, 30])).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let p = scratch();
        assert!(p.set_image(png.get_ref()));
        let back = image::load_from_memory(&p.png().unwrap()).unwrap();
        assert_eq!((back.width(), back.height()), (4, 3));
        assert!(!p.set_image(b"not an image"));
    }
}
