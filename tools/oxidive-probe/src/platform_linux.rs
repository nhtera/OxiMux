//! X11 screen grab and XTest input. Only here so the pipeline can be measured
//! on a headless Linux box; the real target is `platform_macos.rs`.
use anyhow::{Context, Result};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use crate::Frame;

pub struct Desktop {
    conn: RustConnection,
    root: u32,
    w: u16,
    h: u16,
}

impl Desktop {
    pub fn open() -> Result<Self> {
        let (conn, screen_num) = x11rb::connect(None).context("connect to X (is DISPLAY set?)")?;
        let s = &conn.setup().roots[screen_num];
        let (root, w, h) = (s.root, s.width_in_pixels, s.height_in_pixels);
        Ok(Self { conn, root, w, h })
    }

    pub fn backend(&self) -> &'static str {
        "x11 GetImage + XTest"
    }

    pub fn grab(&mut self) -> Result<Frame> {
        let r = self.conn.get_image(ImageFormat::Z_PIXMAP, self.root, 0, 0, self.w, self.h, !0)?.reply()?;
        Ok(Frame { w: self.w as usize, h: self.h as usize, data: r.data, bgra: true })
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<()> {
        self.conn.xtest_fake_input(kind, detail, 0, self.root, x, y, 0)?;
        Ok(())
    }

    /// Click at screen pixels.
    pub fn click(&mut self, x: i32, y: i32) -> Result<()> {
        self.fake(6, 0, x as i16, y as i16)?; // MotionNotify
        self.fake(4, 1, 0, 0)?; // ButtonPress
        self.fake(5, 1, 0, 0)?; // ButtonRelease
        self.conn.flush()?;
        Ok(())
    }

    pub fn press_space(&mut self) -> Result<()> {
        let setup = self.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let map = self.conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
        let per = map.keysyms_per_keycode as usize;
        let idx = map.keysyms.chunks(per).position(|c| c.contains(&0x20)).context("no space key")?;
        let code = min + idx as u8;
        self.fake(2, code, 0, 0)?;
        self.fake(3, code, 0, 0)?;
        self.conn.flush()?;
        Ok(())
    }
}
