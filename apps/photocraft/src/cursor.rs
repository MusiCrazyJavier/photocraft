//! Where the pointer is, read from the OS, so a file drop can tell the canvas (place as a layer)
//! from the tab strip (open at that tab position) and the panels (open as a document), and the tab
//! strip can show where a dragged file would go. winit 0.30's file drops carry no position, and
//! during an OS drag the window gets no pointer events, so egui's last pointer is stale.
//!
//! - **macOS**: `NSEvent.mouseLocation`, converted into the content view of our window under it.
//! - **X11**: `QueryPointer` on our window (a second, pure-Rust X connection), and from it the primary button and
//!   Ctrl while a window manager moves a floating document window.
//! - **Windows**: `GetCursorPos`, relative to the window's client area.
//! - **Wayland**: winit delivers file drops, and egui's last pointer position is used as fallback. Wayland tells a
//!   client nothing of the pointer, buttons or keys outside its own windows, so the services are `None` there.
//!
//! No `unsafe`: every OS call goes through a safe binding.
//!
//! [`service`] builds the pointer-position service for the app's window, `None` where it can't
//! be read.

pub use platform::{command_down_service, primary_down_service, service};

#[cfg(target_os = "macos")]
mod platform {
    /// Not read here: the title-bar move of a floating document window reaches the app as a press and a release.
    pub fn primary_down_service(_cc: &eframe::CreationContext<'_>) -> Option<photocraft_ui_egui::PrimaryDownFn> {
        None
    }

    /// Not read here: app menus and keys reach the app during a move.
    pub fn command_down_service(_cc: &eframe::CreationContext<'_>) -> Option<photocraft_ui_egui::CommandDownFn> {
        None
    }

    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSEvent, NSWindow};
    use photocraft_ui_egui::CursorPosFn;

    pub fn service(_cc: &eframe::CreationContext<'_>) -> Option<CursorPosFn> {
        Some(Box::new(|ctx: &egui::Context| in_window_points().map(|(x, y)| egui::pos2(x as f32, y as f32) / ctx.zoom_factor())))
    }

    /// The pointer in points from the top-left of the content view of our frontmost window under
    /// it (`None` when it's over none of ours, or off the main thread). Only our own windows are
    /// searched: a drop that reached us landed on one of them.
    fn in_window_points() -> Option<(f64, f64)> {
        let mtm = MainThreadMarker::new()?;
        let at = NSEvent::mouseLocation();
        let contains = |w: &NSWindow| {
            let f = w.frame();
            (f.origin.x..f.origin.x + f.size.width).contains(&at.x) && (f.origin.y..f.origin.y + f.size.height).contains(&at.y)
        };
        let window = NSApplication::sharedApplication(mtm).orderedWindows().iter().find(|w| w.isVisible() && contains(w))?;
        let view = window.contentView()?;
        let p = view.convertPoint_fromView(window.convertPointFromScreen(at), None);
        let y = if view.isFlipped() { p.y } else { view.bounds().size.height - p.y };
        Some((p.x, y))
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::sync::{Mutex, PoisonError};

    use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
    use photocraft_ui_egui::{CommandDownFn, CursorPosFn, PrimaryDownFn};
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt, KeyButMask};
    use x11rb::rust_connection::RustConnection;

    /// The keysyms of the two Ctrl keys.
    const CONTROL_LEFT: u32 = 0xffe3;
    const CONTROL_RIGHT: u32 = 0xffe4;

    /// A second, pure-Rust X connection for what the window's own events don't carry: where the pointer is and which
    /// buttons the window manager took for a move (#16415), and whether Ctrl is held during that move (#26018).
    struct X11 {
        conn: RustConnection,
        /// The root window, whose pointer state carries the buttons held anywhere on the screen.
        root: u32,
        /// The keycodes that press Ctrl, from the keyboard mapping.
        ctrl_keys: Vec<u8>,
    }

    impl X11 {
        fn connect() -> Result<Self, String> {
            let (conn, screen) = RustConnection::connect(None).map_err(|e| e.to_string())?;
            let setup = conn.setup();
            let root = setup.roots.get(screen).map(|screen| screen.root).ok_or_else(|| format!("X screen {screen} is missing"))?;
            let min = setup.min_keycode;
            let count = setup.max_keycode.saturating_sub(min).saturating_add(1);
            let mapping = conn.get_keyboard_mapping(min, count).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
            let ctrl_keys = control_keycodes(min, mapping.keysyms_per_keycode, &mapping.keysyms);
            Ok(Self { conn, root, ctrl_keys })
        }

        /// The pointer in pixels relative to `window` (`None` when it is on another screen).
        fn pointer_in(&mut self, window: u32) -> Result<Option<(i16, i16)>, String> {
            let reply = self.conn.query_pointer(window).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
            Ok(reply.same_screen.then_some((reply.win_x, reply.win_y)))
        }

        /// Whether the primary (first) mouse button is down anywhere on the screen.
        fn primary_down(&mut self) -> Result<bool, String> {
            let reply = self.conn.query_pointer(self.root).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
            Ok(reply.mask.contains(KeyButMask::BUTTON1))
        }

        /// Whether either Ctrl key is down.
        fn command_down(&mut self) -> Result<bool, String> {
            if self.ctrl_keys.is_empty() {
                return Ok(false);
            }
            let keys = self.conn.query_keymap().map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
            Ok(ctrl_held(&keys.keys, &self.ctrl_keys))
        }
    }

    /// The keycodes that press Control_L or Control_R, from `keysyms` laid out `per_keycode` to a keycode starting
    /// at `first`.
    fn control_keycodes(first: u8, per_keycode: u8, keysyms: &[u32]) -> Vec<u8> {
        let per = usize::from(per_keycode.max(1));
        keysyms
            .chunks(per)
            .enumerate()
            .filter_map(|(index, column)| {
                let ctrl = column.iter().any(|&sym| sym == CONTROL_LEFT || sym == CONTROL_RIGHT);
                let code = u32::from(first).checked_add(index as u32).and_then(|code| u8::try_from(code).ok())?;
                ctrl.then_some(code)
            })
            .collect()
    }

    /// Whether any of `ctrl_keys` is down in `keymap` (a `QueryKeymap` reply).
    fn ctrl_held(keymap: &[u8; 32], ctrl_keys: &[u8]) -> bool {
        ctrl_keys.iter().any(|&code| keymap.get(usize::from(code / 8)).is_some_and(|byte| byte & (1 << (code % 8)) != 0))
    }

    /// The X11 window behind `cc`'s window, for an app opened on X11 or XWayland.
    fn x11_window(cc: &eframe::CreationContext<'_>) -> Option<u32> {
        match cc.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(h) => u32::try_from(h.window).ok(),
            RawWindowHandle::Xcb(h) => Some(h.window.get()),
            _ => None,
        }
    }

    /// Opens the connection on first use and drops it on an error, so the next call reconnects.
    fn read<T>(state: &Mutex<Option<X11>>, read: impl FnOnce(&mut X11) -> Result<T, String>) -> Option<T> {
        let mut conn = state.lock().unwrap_or_else(PoisonError::into_inner);
        if conn.is_none() {
            match X11::connect() {
                Ok(opened) => *conn = Some(opened),
                Err(e) => {
                    log::warn!("couldn't read the pointer and button state: {e}");
                    return None;
                }
            }
        }
        match read(conn.as_mut()?) {
            Ok(value) => Some(value),
            Err(e) => {
                log::warn!("couldn't read the pointer and button state: {e}");
                *conn = None;
                None
            }
        }
    }

    pub fn service(cc: &eframe::CreationContext<'_>) -> Option<CursorPosFn> {
        let window = x11_window(cc)?;
        let state = Mutex::new(None);
        // Opened on first use and kept: the pointer is read every frame while files hover.
        Some(Box::new(move |ctx: &egui::Context| {
            let (x, y) = read(&state, |x11| x11.pointer_in(window))??;
            Some(egui::pos2(f32::from(x), f32::from(y)) / ctx.pixels_per_point())
        }))
    }

    /// The physical primary button, read from the root window's pointer state: a floating document window's
    /// title-bar move runs in the window manager, which sends the app no release (#16415). `None` on Wayland, which
    /// does not tell a client the buttons outside its own windows.
    pub fn primary_down_service(cc: &eframe::CreationContext<'_>) -> Option<PrimaryDownFn> {
        x11_window(cc)?;
        let state = Mutex::new(None);
        Some(Box::new(move || read(&state, X11::primary_down).unwrap_or(false)))
    }

    /// Ctrl as the X server reports it: during a window-manager move the app gets no key events, so the modifier that
    /// reverses floating-window docking is read here (#26018). `None` on Wayland.
    pub fn command_down_service(cc: &eframe::CreationContext<'_>) -> Option<CommandDownFn> {
        x11_window(cc)?;
        let state = Mutex::new(None);
        Some(Box::new(move || read(&state, X11::command_down)))
    }

    #[cfg(test)]
    mod tests {
        use super::{control_keycodes, ctrl_held};

        #[test]
        fn control_keycodes_come_from_the_keyboard_mapping() {
            // Two keycodes of three keysyms each: Control_L is the second keysym of the first, Control_R the first of
            // the second.
            let keysyms = [0x61, 0xffe3, 0, 0xffe4, 0, 0];
            assert_eq!(control_keycodes(37, 3, &keysyms), vec![37, 38]);
        }

        #[test]
        fn ctrl_held_reads_the_keymap_bits() {
            let mut keymap = [0u8; 32];
            keymap[37 / 8] |= 1 << (37 % 8);
            assert!(ctrl_held(&keymap, &[37]));
            assert!(!ctrl_held(&keymap, &[38]));
            assert!(ctrl_held(&keymap, &[38, 37]));
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use photocraft_ui_egui::{CursorPosFn, PrimaryDownFn};

    /// The physical left button (`GetAsyncKeyState`): a floating document window's title-bar move runs in the OS, which
    /// tells the app nothing when it ends (#16415).
    pub fn primary_down_service(_cc: &eframe::CreationContext<'_>) -> Option<PrimaryDownFn> {
        // `GetAsyncKeyState` reads the physical button: with the buttons swapped, the primary one is the right.
        Some(Box::new(|| {
            let swapped = winsafe::GetSystemMetrics(winsafe::co::SM::SWAPBUTTON) != 0;
            winsafe::GetAsyncKeyState(if swapped { winsafe::co::VK::RBUTTON } else { winsafe::co::VK::LBUTTON })
        }))
    }

    /// Not read here: Windows' own commands (Ctrl in a window-manager-less move) come through `SystemWindows`.
    pub fn command_down_service(_cc: &eframe::CreationContext<'_>) -> Option<photocraft_ui_egui::CommandDownFn> {
        None
    }

    pub fn service(_cc: &eframe::CreationContext<'_>) -> Option<CursorPosFn> {
        Some(Box::new(|ctx: &egui::Context| {
            let pt = winsafe::GetCursorPos().map_err(|e| log::warn!("couldn't read the pointer position: {e}")).ok()?;
            let inner = ctx.input(|i| i.viewport().inner_rect)?;
            Some(super::client_points(egui::pos2(pt.x as f32, pt.y as f32), inner.min, ctx.pixels_per_point()))
        }))
    }
}

/// A screen position in physical pixels to points in the window whose client area starts at
/// `inner_min` (egui's `inner_rect.min`: the client origin in pixels over `ppp`). On Windows
/// `GetCursorPos` and the client origin are both physical pixels (winit makes the process
/// per-monitor DPI aware) and the window draws at one scale wherever it sits, so this holds across
/// monitors with different DPIs.
#[cfg(any(target_os = "windows", test))]
fn client_points(screen_px: egui::Pos2, inner_min: egui::Pos2, ppp: f32) -> egui::Pos2 {
    ((screen_px - inner_min * ppp) / ppp).to_pos2()
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
mod platform {
    /// Not read here: the title-bar move of a floating document window reaches the app as a press and a release.
    pub fn primary_down_service(_cc: &eframe::CreationContext<'_>) -> Option<photocraft_ui_egui::PrimaryDownFn> {
        None
    }

    /// Not read here: the app sees key events during a move.
    pub fn command_down_service(_cc: &eframe::CreationContext<'_>) -> Option<photocraft_ui_egui::CommandDownFn> {
        None
    }

    use photocraft_ui_egui::CursorPosFn;

    pub fn service(_cc: &eframe::CreationContext<'_>) -> Option<CursorPosFn> {
        None
    }
}

#[cfg(test)]
mod tests {
    use egui::pos2;

    #[test]
    fn client_points_on_a_second_monitor_at_another_scale() {
        // A 150% monitor left of a 100% primary: the window's client area starts at (-2400, 300) px.
        let inner_min = pos2(-2400.0, 300.0) / 1.5;
        assert_eq!(super::client_points(pos2(-2100.0, 450.0), inner_min, 1.5), pos2(200.0, 100.0));
        // The same window on the 100% primary.
        assert_eq!(super::client_points(pos2(500.0, 400.0), pos2(300.0, 300.0), 1.0), pos2(200.0, 100.0));
    }
}
