//! Cuts a frameless window into rounded parts. The software renderer fills the
//! whole window, so the system has to take the rest away.

use slint::winit_030::winit::window::Window;

/// A rounded rectangle in logical pixels from the top left corner.
pub struct Round {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
    pub radius: f32,
}

#[cfg(target_os = "macos")]
pub fn cut(window: &Window, parts: &[Round]) {
    use objc2_app_kit::{NSColor, NSView};
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_quartz_core::CALayer;
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: winit hands out its own live view, and this runs on the main thread.
    let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
    let (Some(layer), Some(frame)) = (view.layer(), view.window()) else {
        return;
    };
    let bounds = layer.bounds();
    let mask = CALayer::new();
    mask.setFrame(bounds);
    let black = NSColor::blackColor();
    for part in parts {
        let piece = CALayer::new();
        let height = f64::from(part.height);
        let top = f64::from(part.top);
        piece.setFrame(CGRect::new(
            CGPoint::new(
                f64::from(part.left),
                // Layers count from below unless their view is flipped.
                if layer.contentsAreFlipped() {
                    top
                } else {
                    bounds.size.height - top - height
                },
            ),
            CGSize::new(f64::from(part.width), height),
        ));
        piece.setCornerRadius(f64::from(part.radius));
        piece.setBackgroundColor(Some(&black.CGColor()));
        mask.addSublayer(&piece);
    }
    // SAFETY: the mask is a fresh layer without a parent.
    unsafe { layer.setMask(Some(&mask)) };
    frame.setHasShadow(true);
    frame.invalidateShadow();
}

#[cfg(target_os = "windows")]
pub fn cut(window: &Window, parts: &[Round]) {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Graphics::Gdi::{
        CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, RGN_OR, SetWindowRgn,
    };

    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let scale = window.scale_factor() as f32;
    let at = |value: f32| (value * scale).round() as i32;
    // SAFETY: plain GDI calls on regions made here. The window owns the last one.
    unsafe {
        let whole = CreateRectRgn(0, 0, 0, 0);
        for part in parts {
            let piece = CreateRoundRectRgn(
                at(part.left),
                at(part.top),
                at(part.left + part.width) + 1,
                at(part.top + part.height) + 1,
                at(part.radius * 2.0),
                at(part.radius * 2.0),
            );
            CombineRgn(whole, whole, piece, RGN_OR);
            DeleteObject(piece);
        }
        if SetWindowRgn(handle.hwnd.get() as _, whole, 1) == 0 {
            DeleteObject(whole);
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn cut(_: &Window, _: &[Round]) {}
