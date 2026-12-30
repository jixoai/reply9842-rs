//! macOS status-item sizing for the GUI's self-drawn tray bitmap.
//!
//! NSH 0.11 fits every tray icon into an 18 pt square while loading it. The
//! app draws its two-row bitmap itself and hands it to `Tray.set` as a PNG
//! blob, then calls [`TrayNative::apply_bitmap`] with the same bytes and its
//! point size. This module finds the app's status item (by its tooltip) and
//! restores the fixed width, exact image and `NSImageScaleNone` after NSH's
//! loader has finished. On non-macOS hosts it is a no-op.

use nsh_core::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// The last bitmap handed to the native helper, plus a generation counter so
/// older delayed fix-ups cannot overwrite a newer frame.
struct Desired {
    generation: u64,
    width: f64,
    height: f64,
    png: Vec<u8>,
}

static STATE: Mutex<Option<Desired>> = Mutex::new(None);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// The GUI's self-drawn tray bitmap.
///
/// `width` and `height` are in points; `png` is the PNG encoded by
/// `OffscreenCanvas.convertToBlob({ type: "image/png", scale: 2 })`.
#[module]
pub struct TrayNative;

#[module]
impl TrayNative {
    /// Applies the self-drawn tray bitmap at its intended point size.
    ///
    /// Call this immediately after `Tray.set({ icon: blobUrl, ... })`. NSH's
    /// own icon load completes asynchronously; the helper schedules a few
    /// main-queue fix-ups so it lands after that load. Non-macOS hosts ignore
    /// the call. The function returns immediately and never blocks the UI.
    pub fn apply_bitmap(width: f64, height: f64, png: Vec<u8>) {
        if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
            return;
        }
        if !png.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
            return;
        }
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut state) = STATE.lock() {
            *state = Some(Desired {
                generation,
                width,
                height,
                png,
            });
        }
        #[cfg(target_os = "macos")]
        schedule_fixups(generation);
        #[cfg(not(target_os = "macos"))]
        let _ = generation;
    }
}

#[cfg(target_os = "macos")]
fn schedule_fixups(generation: u64) {
    use dispatch2::{DispatchQueue, DispatchTime};

    // NSH's in-memory image decode is normally complete within a frame or two.
    // Retry a few times to cover a slower first decode or an autorelease turn
    // without making the helper permanently re-assert itself.
    for delay_ms in [0_i64, 100, 350, 900] {
        let when = DispatchTime::NOW.time(delay_ms * 1_000_000);
        let _ = DispatchQueue::main().after(when, move || {
            apply_now(generation);
        });
    }
}

#[cfg(target_os = "macos")]
fn apply_now(generation: u64) {
    use std::ffi::c_void;

    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{msg_send, AnyThread, MainThreadMarker};
    use objc2_app_kit::{
        NSCellImagePosition, NSImage, NSImageScaling, NSStatusBar, NSStatusItem,
    };
    use objc2_foundation::{NSData, NSPointerArray, NSSize, NSString};

    let Some((width, height, png)) = STATE.lock().ok().and_then(|state| {
        state.as_ref().and_then(|desired| {
            (desired.generation == generation)
                .then(|| (desired.width, desired.height, desired.png.clone()))
        })
    }) else {
        return;
    };
    let Some(_mtm) = MainThreadMarker::new() else {
        return;
    };

    let bar = NSStatusBar::systemStatusBar();
    // SAFETY: `_statusItems` is the AppKit private pointer array backing the
    // status bar; KVC returns it as an object we own a reference to.
    let items: Option<Retained<AnyObject>> = unsafe {
        msg_send![&*bar, valueForKey: &*NSString::from_str("_statusItems")]
    };
    let Some(items) = items else {
        return;
    };
    let Ok(items) = items.downcast::<NSPointerArray>() else {
        return;
    };

    let count = items.count();
    for index in 0..count {
        let ptr = items.pointerAtIndex(index);
        if ptr.is_null() {
            continue;
        }
        // SAFETY: the pointer array keeps the status items alive, and
        // `Retained::retain` adds a reference that is released on drop.
        let Some(item) = (unsafe { Retained::retain(ptr.cast::<NSStatusItem>()) }) else {
            continue;
        };
        let Some(button) = item.button(_mtm) else {
            continue;
        };
        if !is_our_item(&button) {
            continue;
        }
        let data = unsafe {
            NSData::dataWithBytes_length(png.as_ptr().cast::<c_void>(), png.len())
        };
        let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
            continue;
        };
        image.setSize(NSSize::new(width, height));
        // A template image: AppKit uses only its alpha and paints it in the
        // menu bar's foreground colour (white on dark, black on light). The
        // pixels are drawn pure black, so no fixed ink or halo leaks through.
        image.setTemplate(true);
        button.setTitle(&NSString::new());
        button.setImagePosition(NSCellImagePosition::ImageOnly);
        button.setImageScaling(NSImageScaling::ScaleNone);
        button.setImage(Some(&image));
        item.setLength(width);
        // Re-assert after NSH's async load callback if it arrives later. A
        // newer generation is left alone by its own check at the top.
        if let Some(button) = item.button(_mtm) {
            button.setImage(Some(&image));
            button.setImageScaling(NSImageScaling::ScaleNone);
        }
    }
}

#[cfg(target_os = "macos")]
fn is_our_item(button: &objc2_app_kit::NSStatusBarButton) -> bool {
    button
        .toolTip()
        .is_some_and(|tip| tip.to_string().starts_with("reply9842"))
}

#[cfg(test)]
mod tests {
    use super::TrayNative;

    #[test]
    fn rejects_invalid_sizes_and_non_png_bytes() {
        // Nothing panics on bad input; a non-PNG byte slice and impossible
        // sizes are ignored before any platform call.
        TrayNative::apply_bitmap(0.0, 22.0, Vec::new());
        TrayNative::apply_bitmap(88.0, 22.0, b"not a png".to_vec());
        TrayNative::apply_bitmap(f64::NAN, 22.0, Vec::new());
    }
}
