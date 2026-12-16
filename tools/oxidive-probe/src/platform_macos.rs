//! macOS: ScreenCaptureKit through `xcap`, CGEvent input through `enigo`,
//! and a raw Accessibility walk. Needs Screen Recording and Accessibility
//! permission for the terminal that runs the probe.
use std::time::Instant;

use accessibility_sys::{
    AXIsProcessTrusted, AXUIElementCopyAttributeValue, AXUIElementCreateSystemWide, AXUIElementRef,
    AXUIElementSetMessagingTimeout, kAXErrorSuccess,
};
use anyhow::{Context, Result, anyhow, bail};
use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFRelease, CFType, CFTypeRef, TCFType};
use core_foundation::string::{CFString, CFStringRef};
use enigo::{Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};

use crate::Frame;

pub struct Desktop {
    monitor: xcap::Monitor,
    enigo: Enigo,
}

impl Desktop {
    pub fn open() -> Result<Self> {
        let monitor = xcap::Monitor::all()?
            .into_iter()
            .find(|m| m.is_primary().unwrap_or(false))
            .context("no primary monitor")?;
        let enigo = Enigo::new(&Settings::default()).map_err(|e| anyhow!("enigo: {e}"))?;
        Ok(Self { monitor, enigo })
    }

    pub fn backend(&self) -> &'static str {
        "xcap (ScreenCaptureKit) + enigo (CGEvent)"
    }

    pub fn grab(&mut self) -> Result<Frame> {
        let img = self.monitor.capture_image()?;
        let (w, h) = (img.width() as usize, img.height() as usize);
        Ok(Frame { w, h, data: img.into_raw(), bgra: false })
    }

    /// Click at screen points (not Retina pixels).
    pub fn click(&mut self, x: i32, y: i32) -> Result<()> {
        self.enigo.move_mouse(x, y, Coordinate::Abs).map_err(|e| anyhow!("{e}"))?;
        self.enigo.button(Button::Left, Direction::Click).map_err(|e| anyhow!("{e}"))?;
        Ok(())
    }

    pub fn press_space(&mut self) -> Result<()> {
        self.enigo.key(Key::Space, Direction::Click).map_err(|e| anyhow!("{e}"))?;
        Ok(())
    }
}

unsafe fn copy_attr(el: AXUIElementRef, name: &str) -> Option<CFType> {
    let key = CFString::new(name);
    let mut out: CFTypeRef = std::ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(el, key.as_concrete_TypeRef(), &mut out) };
    if err != kAXErrorSuccess || out.is_null() {
        return None;
    }
    Some(unsafe { CFType::wrap_under_create_rule(out) })
}

struct Walk {
    nodes: usize,
    with_role: usize,
    max_depth: usize,
    limit: usize,
}

unsafe fn walk(el: AXUIElementRef, depth: usize, w: &mut Walk) {
    if w.nodes >= w.limit {
        return;
    }
    w.nodes += 1;
    w.max_depth = w.max_depth.max(depth);
    if let Some(role) = unsafe { copy_attr(el, "AXRole") } {
        if role.instance_of::<CFString>() {
            w.with_role += 1;
        }
    }
    let Some(children) = (unsafe { copy_attr(el, "AXChildren") }) else { return };
    if !children.instance_of::<CFArray>() {
        return;
    }
    let arr: CFArray<CFType> = unsafe { CFArray::wrap_under_get_rule(children.as_CFTypeRef() as CFArrayRef) };
    for child in arr.iter() {
        unsafe { walk(child.as_CFTypeRef() as AXUIElementRef, depth + 1, w) };
    }
}

/// Walk the Accessibility tree of the frontmost app and time it.
pub fn ax_bench(runs: usize, limit: usize) -> Result<()> {
    unsafe {
        if !AXIsProcessTrusted() {
            bail!("Accessibility permission missing: System Settings > Privacy & Security > Accessibility, enable your terminal");
        }
        let sys = AXUIElementCreateSystemWide();
        AXUIElementSetMessagingTimeout(sys, 2.0);
        let app = copy_attr(sys, "AXFocusedApplication").context("no focused application")?;
        let app_el = app.as_CFTypeRef() as AXUIElementRef;
        let title = copy_attr(app_el, "AXTitle")
            .filter(|t| t.instance_of::<CFString>())
            .map(|t| CFString::wrap_under_get_rule(t.as_CFTypeRef() as CFStringRef).to_string())
            .unwrap_or_default();
        println!("frontmost app: {title}");
        let mut times = Vec::new();
        for _ in 0..runs {
            let mut w = Walk { nodes: 0, with_role: 0, max_depth: 0, limit };
            let t = Instant::now();
            walk(app_el, 0, &mut w);
            let ms = t.elapsed().as_secs_f64() * 1e3;
            println!("  full tree: {} nodes ({} with role), depth {}, {:.1} ms, {:.3} ms/node", w.nodes, w.with_role, w.max_depth, ms, ms / w.nodes.max(1) as f64);
            times.push(ms);
        }
        // The cheap read the click-check needs: just the focused element.
        let mut focus = Vec::new();
        for _ in 0..runs.max(20) {
            let t = Instant::now();
            let el = copy_attr(app_el, "AXFocusedUIElement");
            if let Some(el) = &el {
                let _ = copy_attr(el.as_CFTypeRef() as AXUIElementRef, "AXRole");
                let _ = copy_attr(el.as_CFTypeRef() as AXUIElementRef, "AXTitle");
            }
            focus.push(t.elapsed().as_secs_f64() * 1e3);
        }
        crate::report("ax full tree walk", &mut times);
        crate::report("ax focused element role+title", &mut focus);
        CFRelease(sys as CFTypeRef);
    }
    Ok(())
}
