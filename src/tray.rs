//! The tray icon: shows that rtq is alive, opens the page, and exits rtq.

#[cfg(windows)]
pub use windows::{open_url, run};

#[cfg(not(windows))]
pub use other::{open_url, run};

#[cfg(windows)]
mod windows {
    use std::process::Command;

    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, TrayIconBuilder, TrayIconEvent};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, MSG, SetTimer, TranslateMessage,
    };

    use crate::daemon::Daemon;

    pub fn open_url(url: &str) -> std::io::Result<()> {
        Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
            .map(drop)
    }

    /// A ring of three arcs' worth of colour, drawn here so there is no image file.
    fn icon(busy: bool) -> Option<Icon> {
        const SIZE: i32 = 32;
        let fill: [u8; 4] = if busy {
            [46, 158, 91, 255]
        } else {
            [183, 110, 66, 255]
        };
        let mut pixels = Vec::with_capacity((SIZE * SIZE * 4) as usize);
        for y in 0..SIZE {
            for x in 0..SIZE {
                let (dx, dy) = (x * 2 - SIZE + 1, y * 2 - SIZE + 1);
                let d = dx * dx + dy * dy;
                // Three bars inside a disc: tasks in a queue.
                let bar = (8..=23).contains(&x) && matches!(y, 9..=11 | 15..=17 | 21..=23);
                let pixel = if d > SIZE * SIZE {
                    [0, 0, 0, 0]
                } else if bar {
                    [255, 255, 255, 255]
                } else {
                    fill
                };
                pixels.extend_from_slice(&pixel);
            }
        }
        Icon::from_rgba(pixels, SIZE as u32, SIZE as u32).ok()
    }

    /// Shows the icon and handles its messages. Returns only if it cannot.
    pub fn run(daemon: &Daemon, web_port: u16) {
        let url = format!("http://127.0.0.1:{web_port}/");
        let menu = Menu::new();
        let status = MenuItem::new("Idle", false, None);
        let open = MenuItem::new("Open queue page", true, None);
        let exit = MenuItem::new("Exit (stops the running task)", true, None);
        let added = menu
            .append(&status)
            .and_then(|()| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|()| menu.append(&open))
            .and_then(|()| menu.append(&exit));
        if added.is_err() {
            return;
        }
        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("Rusty Task Queue");
        if let Some(icon) = icon(false) {
            builder = builder.with_icon(icon);
        }
        let tray = match builder.build() {
            Ok(tray) => tray,
            Err(e) => {
                eprintln!("rtq: no tray icon: {e}");
                return;
            }
        };

        // Wakes the loop once a second to refresh the text.
        // SAFETY: a thread timer without a window or callback.
        unsafe { SetTimer(std::ptr::null_mut(), 0, 1000, None) };
        let mut shown = (false, String::new());
        // SAFETY: plain data.
        let mut message: MSG = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: `message` is valid for writes.
            if unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) } <= 0 {
                return;
            }
            // SAFETY: the message came from GetMessageW.
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if event.id == *open.id() {
                    let _ = open_url(&url);
                } else if event.id == *exit.id() {
                    drop(tray);
                    daemon.shutdown();
                }
            }
            while let Ok(event) = TrayIconEvent::receiver().try_recv() {
                if let TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } = event
                {
                    let _ = open_url(&url);
                }
            }
            let queue = daemon.snapshot(None, 0);
            let busy = !queue.running.is_empty();
            let text = format!(
                "{} running, {} waiting",
                queue.running.len(),
                queue.waiting.len()
            );
            if (busy, &text) != (shown.0, &shown.1) {
                status.set_text(&text);
                let _ = tray.set_tooltip(Some(format!("Rusty Task Queue: {text}")));
                if busy != shown.0 {
                    let _ = tray.set_icon(icon(busy));
                }
                shown = (busy, text);
            }
        }
    }
}

#[cfg(not(windows))]
mod other {
    use std::process::Command;

    use crate::daemon::Daemon;

    pub fn open_url(url: &str) -> std::io::Result<()> {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        Command::new(opener).arg(url).spawn().map(drop)
    }

    /// There is no tray icon outside Windows yet; `rtq stop` ends rtq.
    pub fn run(_daemon: &Daemon, _web_port: u16) {}
}
