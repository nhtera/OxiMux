//! macOS: ScreenCaptureKit through `xcap`, CGEvent input through `enigo`,
//! and a raw Accessibility walk. Needs Screen Recording and Accessibility
//! permission for the terminal that runs the probe.
use std::time::Instant;

use accessibility_sys::{
    AXIsProcessTrusted, AXUIElementCopyAttributeValue, AXUIElementCopyElementAtPosition, AXUIElementCreateApplication, AXUIElementCreateSystemWide, AXUIElementRef,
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
        // The system-wide AXFocusedApplication read can fail (seen on macOS 15
        // with Chrome in front), so fall back to the frontmost pid.
        let app = match copy_attr(sys, "AXFocusedApplication") {
            Some(app) => app,
            None => CFType::wrap_under_create_rule(AXUIElementCreateApplication(front_pid()?) as CFTypeRef),
        };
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
        // The cheap reads a click-check needs. Report what came back, since a
        // read that finds nothing is fast for the wrong reason.
        let text = |el: AXUIElementRef, name: &str| {
            copy_attr(el, name)
                .filter(|t| t.instance_of::<CFString>())
                .map(|t| CFString::wrap_under_get_rule(t.as_CFTypeRef() as CFStringRef).to_string())
                .unwrap_or_default()
        };
        let mut focus = Vec::new();
        let mut found = String::from("none returned");
        for _ in 0..runs.max(20) {
            let t = Instant::now();
            let el = copy_attr(app_el, "AXFocusedUIElement");
            if let Some(el) = &el {
                let e = el.as_CFTypeRef() as AXUIElementRef;
                found = format!("{} {:?}", text(e, "AXRole"), text(e, "AXTitle"));
            }
            focus.push(t.elapsed().as_secs_f64() * 1e3);
        }
        println!("focused element: {found}");
        // What is under a point: the check to make just before a click.
        let mut hit = Vec::new();
        for (x, y) in [(40.0f32, 12.0f32), (200.0, 12.0), (400.0, 300.0), (800.0, 500.0)] {
            let mut what = String::from("nothing");
            for _ in 0..runs.max(5) {
                let t = Instant::now();
                let mut out: AXUIElementRef = std::ptr::null_mut();
                let err = AXUIElementCopyElementAtPosition(sys, x, y, &mut out);
                if err == kAXErrorSuccess && !out.is_null() {
                    let el = CFType::wrap_under_create_rule(out as CFTypeRef);
                    let e = el.as_CFTypeRef() as AXUIElementRef;
                    what = format!("{} {:?}", text(e, "AXRole"), text(e, "AXTitle"));
                }
                hit.push(t.elapsed().as_secs_f64() * 1e3);
            }
            println!("element at ({x}, {y}) points: {what}");
        }
        crate::report("ax element under a point, role+title", &mut hit);
        crate::report("ax full tree walk", &mut times);
        crate::report("ax focused element role+title", &mut focus);
        CFRelease(sys as CFTypeRef);
    }
    Ok(())
}

/// Pid of the frontmost app, from `lsappinfo` (part of macOS).
fn front_pid() -> Result<i32> {
    let run = |args: &[&str]| -> Result<String> {
        let out = std::process::Command::new("lsappinfo").args(args).output()?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let asn = run(&["front"])?;
    let info = run(&["info", "-only", "pid", &asn])?;
    info.rsplit('=').next().and_then(|v| v.trim().parse().ok()).context("no frontmost application")
}
