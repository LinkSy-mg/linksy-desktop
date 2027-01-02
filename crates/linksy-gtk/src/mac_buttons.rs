//! The red, yellow and green buttons of a window on macOS. Pressed, AppKit waits for the mouse
//! to be let go, but GTK takes that event first: the app then waited for ever, and its window
//! was gone. So a press on one of them is the click, and AppKit has nothing to wait for.

use std::ptr::{NonNull, null_mut};

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSEvent, NSEventMask, NSWindowButton};
use objc2_foundation::NSPointInRect;

/// For every window of the app, for as long as it runs.
pub fn watch() {
    let heard = RcBlock::new(|event: NonNull<NSEvent>| {
        // SAFETY: an event that lives for the call
        if clicked(unsafe { event.as_ref() }) { null_mut() } else { event.as_ptr() }
    });
    // SAFETY: the block gives back the event it got, or none
    let monitor = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::LeftMouseDown, &heard) };
    std::mem::forget(monitor);
}

fn clicked(event: &NSEvent) -> bool {
    let Some(window) = MainThreadMarker::new().and_then(|main| event.window(main)) else { return false };
    let buttons = [NSWindowButton::CloseButton, NSWindowButton::MiniaturizeButton, NSWindowButton::ZoomButton];
    let pressed = buttons.into_iter().filter_map(|b| window.standardWindowButton(b)).find(|b| {
        let at = b.convertPoint_fromView(event.locationInWindow(), None);
        !b.isHiddenOrHasHiddenAncestor() && b.isEnabled() && NSPointInRect(at, b.bounds())
    });
    if let Some(button) = &pressed {
        // SAFETY: it takes any sender, or none
        unsafe { button.performClick(None) };
    }
    pressed.is_some()
}
