//! Native macOS window chrome. Everything here is a no-op on other platforms.
//!
//! - [`style_window`]: transparent full-size title bar with the traffic lights inset by an
//!   empty compact unified `NSToolbar`, plus an `NSVisualEffectView` (sidebar material) behind the
//!   app's content view so translucent regions show system vibrancy.
//! - [`chrome_metrics`]: the live height of that title bar region and the width taken by
//!   the traffic lights, so app content never sits under the system's drag region.
//! - [`accent_color`]: the user's system accent colour (`NSColor.controlAccentColor`).

use std::ffi::c_void;

/// Height of the unified title bar/toolbar region the app should leave for the system,
/// and the horizontal space taken by the traffic lights, in points.
pub const TITLEBAR_HEIGHT: f32 = 38.0;
pub const TRAFFIC_LIGHTS_WIDTH: f32 = 76.0;

/// Measured title bar geometry, in points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Chrome {
    /// Height of the system title bar/toolbar strip over the content (0 in full screen).
    pub titlebar_height: f32,
    /// Distance from the window's left edge to just past the traffic lights.
    pub traffic_lights_width: f32,
}

#[cfg(target_os = "macos")]
mod imp {
    use super::c_void;
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSAutoresizingMaskOptions, NSColor, NSColorSpace, NSToolbar, NSView, NSVisualEffectBlendingMode,
        NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView, NSWindowButton, NSWindowOrderingMode,
        NSWindowTitleVisibility, NSWindowToolbarStyle, NSWorkspace,
    };
    use objc2_foundation::NSString;

    /// # Safety
    /// `ns_view` must be a valid `NSView*` attached to a window, and this must run on the
    /// main thread (eframe calls the app's `ui` on the main thread on macOS).
    pub unsafe fn style_window(ns_view: *mut c_void, vibrancy: bool) -> bool {
        let Some(mtm) = MainThreadMarker::new() else { return false };
        if ns_view.is_null() {
            return false;
        }
        // SAFETY: caller guarantees a live NSView on the main thread.
        let view: &NSView = unsafe { &*(ns_view as *const NSView) };
        let Some(window) = view.window() else { return false };
        window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        window.setTitlebarAppearsTransparent(true);
        let toolbar =
            NSToolbar::initWithIdentifier(NSToolbar::alloc(mtm), &NSString::from_str("bybit-btc-long-trader.toolbar"));
        window.setToolbar(Some(&toolbar));
        // Compact unified toolbar: one slim row shared with the traffic lights.
        window.setToolbarStyle(NSWindowToolbarStyle::UnifiedCompact);
        if vibrancy {
            let Some(content) = window.contentView() else { return true };
            let frame = content.frame();
            let effect = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), frame);
            effect.setMaterial(NSVisualEffectMaterial::Sidebar);
            effect.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
            effect.setState(NSVisualEffectState::FollowsWindowActiveState);
            effect.setAutoresizingMask(
                NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
            );
            // Behind the content view (which hosts the Metal layer), so translucent
            // pixels the app draws reveal the blurred desktop/wallpaper.
            match unsafe { content.superview() } {
                Some(parent) => {
                    parent.addSubview_positioned_relativeTo(&effect, NSWindowOrderingMode::Below, Some(&content))
                }
                None => content.addSubview_positioned_relativeTo(&effect, NSWindowOrderingMode::Below, None),
            }
            window.setOpaque(false);
            window.setBackgroundColor(Some(&NSColor::clearColor()));
        }
        true
    }

    /// # Safety
    /// As for [`style_window`].
    pub unsafe fn chrome_metrics(ns_view: *mut c_void) -> Option<super::Chrome> {
        MainThreadMarker::new()?;
        if ns_view.is_null() {
            return None;
        }
        // SAFETY: caller guarantees a live NSView on the main thread.
        let view: &NSView = unsafe { &*(ns_view as *const NSView) };
        let window = view.window()?;
        // The content layout rect excludes the title bar/toolbar strip that overlaps a
        // full-size content view; the difference is the region the system owns.
        let titlebar = (window.frame().size.height - window.contentLayoutRect().size.height).max(0.0) as f32;
        let lights = window
            .standardWindowButton(NSWindowButton::ZoomButton)
            .map(|b| {
                let f = b.frame();
                (f.origin.x + f.size.width) as f32 + 12.0
            })
            .unwrap_or(0.0);
        Some(super::Chrome { titlebar_height: titlebar, traffic_lights_width: lights })
    }

    pub fn accent_color() -> Option<[u8; 3]> {
        MainThreadMarker::new()?;
        let c = NSColor::controlAccentColor();
        let srgb = c.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
        let to = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        Some([to(srgb.redComponent()), to(srgb.greenComponent()), to(srgb.blueComponent())])
    }

    pub fn reduce_motion() -> bool {
        NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
    }
}

/// Apply native chrome to the window owning `ns_view`. Returns whether it was applied.
///
/// # Safety
/// On macOS, `ns_view` must be a valid `NSView*` and the call must be on the main thread.
pub unsafe fn style_window(ns_view: *mut c_void, vibrancy: bool) -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: forwarded caller contract.
        unsafe { imp::style_window(ns_view, vibrancy) }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (ns_view, vibrancy);
        false
    }
}

/// Live title bar geometry of the window owning `ns_view` (macOS only).
///
/// # Safety
/// On macOS, `ns_view` must be a valid `NSView*` and the call must be on the main thread.
pub unsafe fn chrome_metrics(ns_view: *mut c_void) -> Option<Chrome> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: forwarded caller contract.
        unsafe { imp::chrome_metrics(ns_view) }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = ns_view;
        None
    }
}

/// The system accent colour as sRGB, if the platform has one.
pub fn accent_color() -> Option<[u8; 3]> {
    #[cfg(target_os = "macos")]
    {
        imp::accent_color()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Whether the user turned on Reduce Motion in the system accessibility settings.
pub fn reduce_motion() -> bool {
    #[cfg(target_os = "macos")]
    {
        imp::reduce_motion()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn is_macos() -> bool {
    cfg!(target_os = "macos")
}

/// Sets the macOS system output volume to at least 90% and unmutes it.
pub fn ensure_loud_volume(target_percent: u8) {
    #[cfg(target_os = "macos")]
    {
        let pct = target_percent.clamp(1, 100);
        let script = format!("set volume output volume {pct} without output muted");
        let _ = std::process::Command::new("osascript").arg("-e").arg(&script).spawn();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = target_percent;
    }
}

/// Brings the app window and alert to the absolute front of all macOS windows.
pub fn bring_to_front() {
    #[cfg(target_os = "macos")]
    {
        let pid = std::process::id();
        let script = format!(
            "tell application \"System Events\" to set frontmost of (first process whose unix id is {pid}) to true"
        );
        let _ = std::process::Command::new("osascript").arg("-e").arg(&script).spawn();
    }
}

use std::sync::Mutex;

static ALARM_PROCESS_PID: Mutex<Option<u32>> = Mutex::new(None);

/// Starts a constant repeating alarm sound at 90% system volume that rings continuously
/// until `stop_alarm()` is called.
pub fn start_continuous_alarm(is_buy: bool) {
    #[cfg(target_os = "macos")]
    {
        stop_alarm();
        ensure_loud_volume(90);

        let sound = if is_buy { "Hero.aiff" } else { "Sosumi.aiff" };
        let sound_path = format!("/System/Library/Sounds/{}", sound);
        let cmd = format!("while true; do afplay -v 3.0 '{}'; sleep 0.12; done", sound_path);

        if let Ok(child) = std::process::Command::new("sh").arg("-c").arg(&cmd).spawn()
            && let Ok(mut lock) = ALARM_PROCESS_PID.lock()
        {
            *lock = Some(child.id());
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = is_buy;
    }
}

/// Stops the continuous alarm sound immediately when clicked.
pub fn stop_alarm() {
    #[cfg(target_os = "macos")]
    {
        if let Ok(mut lock) = ALARM_PROCESS_PID.lock()
            && let Some(pid) = lock.take()
        {
            let _ = std::process::Command::new("kill").arg("-9").arg(format!("{pid}")).output();
        }
        let _ = std::process::Command::new("killall").arg("afplay").output();
    }
}

/// Plays a loud audio chime for market alerts using native macOS sound (boost volume).
pub fn play_loud_alert_sound(sound_name: &str) {
    #[cfg(target_os = "macos")]
    {
        ensure_loud_volume(90);
        let sound_path = format!("/System/Library/Sounds/{}.aiff", sound_name);
        let _ = std::process::Command::new("afplay").arg("-v").arg("3.0").arg(&sound_path).spawn();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = sound_name;
    }
}

/// Plays an urgent multi-pulse loud alarm sound sequence (enforces 90% volume + boost).
pub fn play_loud_alarm_sequence(is_buy: bool) {
    start_continuous_alarm(is_buy);
}

/// Pops up an unmissable modal dialog in the dead center of the screen IN FRONT OF EVERYTHING,
/// ringing continuously until the user clicks "CLOSE".
pub fn show_system_modal_alert(title: &str, body: &str, is_buy: bool) {
    #[cfg(target_os = "macos")]
    {
        // Force the app to the front and start continuous alarm
        bring_to_front();
        start_continuous_alarm(is_buy);

        let icon = if is_buy { "note" } else { "stop" };
        let escaped_title = title.replace('\\', "\\\\").replace('"', "\\\"");
        let escaped_body = body.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "tell application \"System Events\" to activate\ndisplay dialog \"{}\" with title \"{}\" buttons {{\"CLOSE\"}} default button \"CLOSE\" with icon {}",
            escaped_body, escaped_title, icon
        );
        std::thread::spawn(move || {
            let _ = std::process::Command::new("osascript").arg("-e").arg(&script).output();
            stop_alarm();
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (title, body, is_buy);
    }
}

/// Dispatches a native macOS desktop notification banner with sound.
pub fn send_desktop_notification(title: &str, subtitle: &str, body: &str, sound_name: Option<&str>) {
    #[cfg(target_os = "macos")]
    {
        let escaped_title = title.replace('\\', "\\\\").replace('"', "\\\"");
        let escaped_sub = subtitle.replace('\\', "\\\\").replace('"', "\\\"");
        let escaped_body = body.replace('\\', "\\\\").replace('"', "\\\"");
        let sound_clause = sound_name.map(|s| format!(" sound name \"{}\"", s)).unwrap_or_default();
        let script = format!(
            "display notification \"{}\" with title \"{}\" subtitle \"{}\"{}",
            escaped_body, escaped_title, escaped_sub, sound_clause
        );
        let _ = std::process::Command::new("osascript").arg("-e").arg(&script).spawn();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (title, subtitle, body, sound_name);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stubs_are_safe_off_macos() {
        if !super::is_macos() {
            assert!(super::accent_color().is_none());
            assert!(!unsafe { super::style_window(std::ptr::null_mut(), true) });
            assert!(unsafe { super::chrome_metrics(std::ptr::null_mut()) }.is_none());
        }
    }
}
