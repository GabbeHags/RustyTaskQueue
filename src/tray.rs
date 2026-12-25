//! The tray icon: shows that rtq is alive, opens the page, and exits rtq.

#[cfg(windows)]
pub use windows::{open_url, run};

#[cfg(not(windows))]
pub use other::{open_url, run};

#[cfg(windows)]
mod windows {
    use std::process::Command;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};
    use winit::application::ApplicationHandler;
    use winit::event::{StartCause, WindowEvent};
    use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
    use winit::window::WindowId;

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

    enum Event {
        Menu(MenuEvent),
        Icon(TrayIconEvent),
    }

    struct Shown {
        tray: TrayIcon,
        status: MenuItem,
        open: MenuItem,
        exit: MenuItem,
        busy: bool,
        text: String,
    }

    fn show() -> Option<Shown> {
        let menu = Menu::new();
        let status = MenuItem::new("Idle", false, None);
        let open = MenuItem::new("Open queue page", true, None);
        let exit = MenuItem::new("Exit (stops the running task)", true, None);
        menu.append(&status)
            .and_then(|()| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|()| menu.append(&open))
            .and_then(|()| menu.append(&exit))
            .ok()?;
        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("Rusty Task Queue");
        if let Some(icon) = icon(false) {
            builder = builder.with_icon(icon);
        }
        let tray = builder
            .build()
            .map_err(|e| eprintln!("rtq: no tray icon: {e}"))
            .ok()?;
        Some(Shown {
            tray,
            status,
            open,
            exit,
            busy: false,
            text: String::new(),
        })
    }

    struct App<'a> {
        daemon: &'a Daemon,
        url: String,
        shown: Option<Shown>,
        next_refresh: Instant,
    }

    impl App<'_> {
        fn refresh(&mut self) {
            let Some(shown) = &mut self.shown else {
                return;
            };
            let queue = self.daemon.snapshot(None, 0);
            let busy = !queue.running.is_empty();
            let text = format!(
                "{} running, {} waiting",
                queue.running.len(),
                queue.waiting.len()
            );
            if busy != shown.busy {
                let _ = shown.tray.set_icon(icon(busy));
                shown.busy = busy;
            }
            if text != shown.text {
                shown.status.set_text(&text);
                let _ = shown
                    .tray
                    .set_tooltip(Some(format!("Rusty Task Queue: {text}")));
                shown.text = text;
            }
        }
    }

    impl ApplicationHandler<Event> for App<'_> {
        fn new_events(&mut self, _: &ActiveEventLoop, cause: StartCause) {
            // The icon needs the event loop to be running.
            if cause == StartCause::Init {
                self.shown = show();
            }
        }

        fn resumed(&mut self, _: &ActiveEventLoop) {}

        fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}

        fn user_event(&mut self, _: &ActiveEventLoop, event: Event) {
            match event {
                Event::Menu(event) => {
                    let Some(shown) = &self.shown else {
                        return;
                    };
                    if event.id == *shown.open.id() {
                        let _ = open_url(&self.url);
                    } else if event.id == *shown.exit.id() {
                        // Takes the icon away before the process ends.
                        self.shown = None;
                        self.daemon.shutdown();
                    }
                }
                Event::Icon(TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }) => {
                    let _ = open_url(&self.url);
                }
                Event::Icon(_) => {}
            }
        }

        fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
            let now = Instant::now();
            if now >= self.next_refresh {
                self.refresh();
                self.next_refresh = now + Duration::from_secs(1);
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_refresh));
        }
    }

    /// Shows the icon and handles its events. Returns only if it cannot.
    pub fn run(daemon: &Daemon, web_port: u16) {
        let Ok(event_loop) = EventLoop::<Event>::with_user_event().build() else {
            return;
        };
        let proxy = event_loop.create_proxy();
        MenuEvent::set_event_handler(Some(Arc::new(move |event| {
            let _ = proxy.send_event(Event::Menu(event));
        })));
        let proxy = event_loop.create_proxy();
        TrayIconEvent::set_event_handler(Some(move |event| {
            let _ = proxy.send_event(Event::Icon(event));
        }));
        let mut app = App {
            daemon,
            url: format!("http://127.0.0.1:{web_port}/"),
            shown: None,
            next_refresh: Instant::now(),
        };
        let _ = event_loop.run_app(&mut app);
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
