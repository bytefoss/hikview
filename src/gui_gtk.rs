//! Main window on Linux (GTK4), same flow as the Windows one in gui.rs:
//! scan -> devices -> Connect (login) -> cameras -> Play / Play with audio.
//! Worker threads post `Msg`s back to the GTK thread through the default main context.

use crate::net::{self, Camera, Device, Login};
use crate::player::{self, Req};
use crate::settings;
use crate::store;
use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;
use std::cell::{OnceCell, RefCell};
use std::time::Duration;

enum Msg {
    Devices(Vec<Device>),
    Cameras {
        ip: String,
        login: Login,
        save: bool,
        res: Result<Vec<Camera>, String>,
    },
    Status(String),
    Error(String),
    FfplayProgress(u32),
    FfplayInstalled(Result<std::path::PathBuf, String>),
    Update {
        is_manual: bool,
        res: Result<String, String>,
    },
}

/// The window's widgets and what they show. Lives on the GTK thread (see `APP`).
struct App {
    window: gtk::ApplicationWindow,
    ffplay_row: gtk::Box,
    ffplay_btn: gtk::Button,
    ffplay_progress: gtk::ProgressBar,
    devices: gtk::ListBox,
    ip: gtk::Entry,
    scan_btn: gtk::Button,
    connect_btn: gtk::Button,
    cameras: gtk::ListBox,
    hd: gtk::CheckButton,
    on_top: gtk::CheckButton,
    status: gtk::Label,
    found: RefCell<Vec<Device>>,
    cams: RefCell<Vec<Camera>>,
    session: RefCell<Option<(String, Login)>>,
}

thread_local! {
    static APP: OnceCell<App> = const { OnceCell::new() };
}

fn with_app<R>(f: impl FnOnce(&App) -> R) -> Option<R> {
    APP.with(|cell| cell.get().map(f))
}

/// From any thread: handles `msg` on the GTK thread.
fn post(msg: Msg) {
    glib::idle_add_once(move || {
        with_app(|app| app.read_msg(msg));
    });
}

/// Runs `f` on a worker thread; its messages arrive in `read_msg` on the GTK thread.
fn spawn(f: impl FnOnce(&dyn Fn(Msg)) + Send + 'static) {
    std::thread::spawn(move || f(&post));
}

/// One list row (or the header) with fixed-width columns: (text, width in pixels).
fn list_row(cells: &[(&str, i32)], is_header: bool) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    row.set_margin_top(3);
    row.set_margin_bottom(3);
    row.set_margin_start(6);
    row.set_margin_end(6);
    for (text, width) in cells {
        let label = gtk::Label::new(Some(text));
        label.set_xalign(0.0);
        // exactly `width` pixels wide whatever the text or font weight, so rows line up with the header
        label.set_size_request(*width, -1);
        label.set_max_width_chars(1);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        if is_header {
            label.add_css_class("heading");
        }
        row.append(&label);
    }
    row
}

/// A framed, scrolling list under a header row.
fn list(header: &[(&str, i32)], min_height: i32) -> (gtk::ListBox, gtk::Frame) {
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.set_activate_on_single_click(false); // double-click / Enter activates
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_child(Some(&list));
    scroll.set_min_content_height(min_height);
    scroll.set_vexpand(true);
    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    column.append(&list_row(header, true));
    column.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    column.append(&scroll);
    let frame = gtk::Frame::new(None);
    frame.set_child(Some(&column));
    (list, frame)
}

const DEVICE_COLUMNS: [(&str, i32); 4] = [
    ("IP", 120),
    ("Model", 170),
    ("Serial", 170),
    ("Channels", 70),
];
const CAMERA_COLUMNS: [(&str, i32); 3] = [("Ch", 50), ("Name", 330), ("Status", 130)];

fn fill_list(list: &gtk::ListBox, rows: Vec<Vec<String>>, widths: &[(&str, i32)]) {
    while let Some(row) = list.first_child() {
        list.remove(&row); // ListBox::remove_all needs GTK 4.12
    }
    for cells in rows {
        let cells: Vec<(&str, i32)> = cells
            .iter()
            .zip(widths)
            .map(|(text, (_, w))| (text.as_str(), *w))
            .collect();
        list.append(&list_row(&cells, false));
    }
}

impl App {
    fn set_status(&self, s: &str) {
        self.status.set_text(s);
    }

    fn save_options(&self) {
        let on = |b: &gtk::CheckButton| if b.is_active() { "1" } else { "0" };
        settings::set("hd", on(&self.hd));
        settings::set("on_top", on(&self.on_top));
    }

    fn scan(&self) {
        self.scan_btn.set_sensitive(false);
        self.set_status("Scanning the network…");
        spawn(|send| send(Msg::Devices(net::discover(Duration::from_secs(2)))));
    }

    fn device_picked(&self, row: Option<&gtk::ListBoxRow>) {
        let Some(i) = row.map(|r| r.index()) else {
            return;
        };
        if let Some(d) = self.found.borrow().get(i as usize) {
            self.ip.set_text(&d.ip);
        }
    }

    fn port_for(&self, ip: &str) -> u16 {
        self.found
            .borrow()
            .iter()
            .find(|d| d.ip == ip)
            .map_or(80, |d| d.http_port)
    }

    /// Opens the login dialog; Connect lists the device's cameras.
    fn connect(&self) {
        let ip = self.ip.text().trim().to_string();
        if ip.is_empty() {
            self.set_status("Pick a device or type its IP address.");
            return;
        }
        let saved = store::load(&ip);
        let is_saved = saved.is_some();
        let login = saved.unwrap_or_else(|| Login {
            user: "admin".into(),
            ..Default::default()
        });

        let dialog = gtk::Window::builder()
            .title(format!("Connect to {ip}"))
            .transient_for(&self.window)
            .modal(true)
            .resizable(false)
            .build();
        let user = gtk::Entry::builder()
            .text(login.user.as_str())
            .activates_default(true)
            .build();
        let pass = gtk::PasswordEntry::builder()
            .text(login.pass.as_str())
            .show_peek_icon(true)
            .activates_default(true)
            .build();
        let code = gtk::Entry::builder()
            .text(login.code.as_str())
            .placeholder_text("only if the stream is encrypted")
            .activates_default(true)
            .build();
        let save = gtk::CheckButton::with_label("Save login in the keyring");
        save.set_active(is_saved);
        let ok_btn = gtk::Button::with_label("Connect");
        ok_btn.add_css_class("suggested-action");
        let cancel_btn = gtk::Button::with_label("Cancel");

        let grid = gtk::Grid::builder()
            .row_spacing(8)
            .column_spacing(12)
            .margin_top(16)
            .margin_bottom(16)
            .margin_start(16)
            .margin_end(16)
            .build();
        for (i, (text, field)) in [
            ("Username", user.upcast_ref::<gtk::Widget>()),
            ("Password", pass.upcast_ref()),
            ("Verification code", code.upcast_ref()),
        ]
        .into_iter()
        .enumerate()
        {
            let label = gtk::Label::new(Some(text));
            label.set_xalign(0.0);
            field.set_hexpand(true);
            grid.attach(&label, 0, i as i32, 1, 1);
            grid.attach(field, 1, i as i32, 1, 1);
        }
        grid.attach(&save, 1, 3, 1, 1);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(gtk::Align::End);
        buttons.append(&cancel_btn);
        buttons.append(&ok_btn);
        grid.attach(&buttons, 0, 4, 2, 1);
        dialog.set_child(Some(&grid));
        dialog.set_default_widget(Some(&ok_btn));

        let esc = gtk::EventControllerKey::new();
        let d = dialog.clone();
        esc.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape {
                d.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        dialog.add_controller(esc);
        let d = dialog.clone();
        cancel_btn.connect_clicked(move |_| d.close());
        let (d, pass_field) = (dialog.clone(), pass.clone());
        ok_btn.connect_clicked(move |_| {
            let login = Login {
                user: user.text().trim().into(),
                pass: pass_field.text().to_string(),
                code: code.text().trim().into(),
            };
            let (ip, save) = (ip.clone(), save.is_active());
            d.close();
            with_app(|app| {
                app.connect_btn.set_sensitive(false);
                app.set_status(&format!("Connecting to {ip}…"));
                let port = app.port_for(&ip);
                spawn(move |send| {
                    let res = net::list_cameras(&ip, port, &login);
                    send(Msg::Cameras {
                        ip,
                        login,
                        save,
                        res,
                    });
                });
            });
        });
        dialog.present();
        pass.grab_focus();
    }

    fn show_error(&self, e: &str) {
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&self.window)
            .modal(true)
            .message_type(gtk::MessageType::Error)
            .buttons(gtk::ButtonsType::Ok)
            .text("HikView")
            .secondary_text(e)
            .build();
        dialog.connect_response(|d, _| d.close());
        dialog.present();
    }

    /// Help > Check for updates: always answers, unlike the quiet check at startup.
    fn check_updates(&self) {
        self.set_status("Checking for updates…");
        spawn(|send| {
            send(Msg::Update {
                is_manual: true,
                res: player::get_latest_version(),
            })
        });
    }

    /// Asks whether to open the download page for `latest`; No skips that release at startup.
    fn offer_update(&self, latest: &str) {
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&self.window)
            .modal(true)
            .message_type(gtk::MessageType::Info)
            .buttons(gtk::ButtonsType::YesNo)
            .text(format!("HikView {latest} is available"))
            .secondary_text(format!(
                "You have {}. Open the download page?",
                env!("CARGO_PKG_VERSION")
            ))
            .build();
        let latest = latest.to_string();
        dialog.connect_response(move |d, response| {
            if response == gtk::ResponseType::Yes {
                player::open_url(&format!("{}/releases/latest", player::REPO_URL));
            } else {
                settings::set("skipped_version", &latest);
            }
            d.close();
        });
        dialog.present();
    }

    fn show_about(&self) {
        let dialog = gtk::AboutDialog::builder()
            .transient_for(&self.window)
            .modal(true)
            .program_name("HikView")
            .version(env!("CARGO_PKG_VERSION"))
            .comments("ByteFOSS")
            .website(player::REPO_URL)
            .website_label("github.com/bytefoss/hikview")
            .license_type(gtk::License::MitX11)
            .build();
        // the largest image from res/hikview.ico (gdk-pixbuf can't read PNG-in-ICO)
        let loader = gtk::gdk_pixbuf::PixbufLoader::new();
        let is_loaded =
            loader.write(include_bytes!("../res/hikview.png")).is_ok() && loader.close().is_ok();
        if let Some(icon) = loader.pixbuf().filter(|_| is_loaded) {
            dialog.set_logo(Some(&gtk::gdk::Texture::for_pixbuf(&icon)));
        }
        dialog.present();
    }

    /// From the download row or Tools > Install ffplay (to install or update it by hand).
    fn install_ffplay(&self) {
        if !self.ffplay_btn.is_sensitive() {
            return; // already downloading
        }
        self.ffplay_row.set_visible(true);
        self.ffplay_btn.set_sensitive(false);
        self.ffplay_btn.set_label("Downloading ffplay…");
        self.ffplay_progress.set_fraction(0.0);
        self.ffplay_progress.set_visible(true);
        self.set_status("Downloading ffplay (about 30 MB)…");
        spawn(|send| {
            let res = player::install_ffplay(&|percent| send(Msg::FfplayProgress(percent)));
            send(Msg::FfplayInstalled(res));
        });
    }

    fn play(&self, audio: bool) {
        if player::ffplay_path().is_none() {
            self.ffplay_row.set_visible(true);
            self.set_status(player::ERR_NO_FFPLAY);
            return;
        }
        self.ffplay_row.set_visible(false); // it may have been installed meanwhile
        let Some((ip, login)) = self.session.borrow().clone() else {
            self.set_status("Connect to a device first.");
            return;
        };
        let Some(cam) = self
            .cameras
            .selected_row()
            .and_then(|r| self.cams.borrow().get(r.index() as usize).cloned())
        else {
            self.set_status("Select a camera first.");
            return;
        };
        let r = Req {
            title: format!("{} - {}", cam.name, ip),
            ip,
            ch: cam.ch,
            sub: !self.hd.is_active(),
            audio,
            on_top: self.on_top.is_active(),
            login,
        };
        self.set_status(&format!("Opening {}…", r.title));
        spawn(move |send| {
            let res = player::play(&r, &|n| send(Msg::Status(n)));
            player::log(&format!("{}: ended: {res:?}", r.title));
            match res {
                Ok(()) => send(Msg::Status(format!("{} closed.", r.title))),
                Err(e) => send(Msg::Error(format!("{}: {e}", r.title))),
            }
        });
    }

    fn read_msg(&self, msg: Msg) {
        match msg {
            Msg::Devices(list) => {
                self.scan_btn.set_sensitive(true);
                // don't overwrite the camera list's status when the last device already reconnected
                if self.session.borrow().is_none() {
                    self.set_status(&match list.len() {
                        0 => {
                            "No Hikvision devices answered. Type the IP address and click Connect."
                                .to_string()
                        }
                        n => format!("Found {n} device(s). Select one and click Connect."),
                    });
                }
                if list.len() == 1 && self.ip.text().is_empty() {
                    self.ip.set_text(&list[0].ip);
                }
                let rows = list
                    .iter()
                    .map(|d| {
                        vec![
                            d.ip.clone(),
                            d.model.clone(),
                            d.serial.clone(),
                            d.channels.to_string(),
                        ]
                    })
                    .collect();
                *self.found.borrow_mut() = list;
                fill_list(&self.devices, rows, &DEVICE_COLUMNS);
            }
            Msg::Cameras {
                ip,
                login,
                save,
                res,
            } => {
                self.connect_btn.set_sensitive(true);
                match res {
                    Ok(cams) => {
                        self.set_status(&match store::store(&ip, &login, save) {
                            Err(e) => format!("Could not save the login: {e}"),
                            Ok(()) => format!(
                                "{ip}: {} camera(s). Select one and click Play.",
                                cams.len()
                            ),
                        });
                        let rows = cams
                            .iter()
                            .map(|c| vec![c.ch.to_string(), c.name.clone(), c.status.clone()])
                            .collect();
                        *self.cams.borrow_mut() = cams;
                        fill_list(&self.cameras, rows, &CAMERA_COLUMNS);
                        if let Some(first) = self.cameras.row_at_index(0) {
                            self.cameras.select_row(Some(&first));
                        }
                        settings::set("last_ip", &ip);
                        *self.session.borrow_mut() = Some((ip, login));
                    }
                    Err(e) => {
                        self.set_status(&e);
                        if e == net::ERR_BAD_LOGIN {
                            self.connect();
                        }
                    }
                }
            }
            Msg::Status(s) => self.set_status(&s),
            Msg::Error(e) => {
                self.set_status(&e);
                self.show_error(&e);
            }
            Msg::FfplayProgress(percent) => {
                self.ffplay_progress.set_fraction(percent as f64 / 100.0);
                self.ffplay_progress.set_text(Some(&format!("{percent}%")));
            }
            Msg::FfplayInstalled(res) => {
                self.ffplay_progress.set_visible(false);
                self.ffplay_btn.set_sensitive(true);
                self.ffplay_btn.set_label("Download and install ffplay");
                match res {
                    Ok(path) => {
                        self.ffplay_row.set_visible(false);
                        self.set_status(&format!("ffplay installed in {}.", path.display()));
                    }
                    Err(e) => {
                        let e = format!("Could not install ffplay: {e}");
                        self.set_status(&e);
                        self.show_error(&e);
                    }
                }
            }
            Msg::Update { is_manual, res } => match res {
                Ok(latest) if player::is_newer(&latest) => {
                    if is_manual {
                        self.set_status(&format!("HikView {latest} is available."));
                    }
                    // the startup check asks once per release
                    if is_manual || settings::get("skipped_version").as_deref() != Some(&latest) {
                        self.offer_update(&latest);
                    }
                }
                Ok(_) if is_manual => {
                    let s = format!(
                        "You have the latest version ({}).",
                        env!("CARGO_PKG_VERSION")
                    );
                    self.set_status(&s);
                    let dialog = gtk::MessageDialog::builder()
                        .transient_for(&self.window)
                        .modal(true)
                        .message_type(gtk::MessageType::Info)
                        .buttons(gtk::ButtonsType::Ok)
                        .text("HikView is up to date")
                        .secondary_text(&s)
                        .build();
                    dialog.connect_response(|d, _| d.close());
                    dialog.present();
                }
                Err(e) if is_manual => {
                    let e = format!("Could not check for updates: {e}");
                    self.set_status(&e);
                    self.show_error(&e);
                }
                _ => {} // the startup check stays quiet when offline or up to date
            },
        }
    }
}

fn build_window(gtk_app: &gtk::Application) {
    let window = gtk::ApplicationWindow::builder()
        .application(gtk_app)
        .title("HikView")
        .default_width(600)
        .default_height(560)
        .build();

    let ffplay_btn = gtk::Button::with_label("Download and install ffplay");
    let ffplay_text = gtk::Label::new(Some("Video and audio need ffplay (part of FFmpeg)."));
    ffplay_text.set_wrap(true);
    ffplay_text.set_xalign(0.0);
    ffplay_text.set_hexpand(true);
    let ffplay_progress = gtk::ProgressBar::builder()
        .show_text(true)
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    ffplay_progress.set_size_request(120, -1);
    let ffplay_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    ffplay_row.append(&ffplay_text);
    ffplay_row.append(&ffplay_progress);
    ffplay_row.append(&ffplay_btn);
    ffplay_row.set_visible(player::ffplay_path().is_none());

    let (devices, devices_frame) = list(&DEVICE_COLUMNS, 120);
    let scan_btn = gtk::Button::with_label("Scan");
    let ip = gtk::Entry::builder()
        .placeholder_text("Device IP")
        .hexpand(true)
        .build();
    let connect_btn = gtk::Button::with_label("Connect…");
    let device_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    device_actions.append(&scan_btn);
    device_actions.append(&ip);
    device_actions.append(&connect_btn);

    let (cameras, cameras_frame) = list(&CAMERA_COLUMNS, 140);
    let hd = gtk::CheckButton::with_label("HD (main stream)");
    hd.set_active(settings::flag("hd", true));
    let on_top = gtk::CheckButton::with_label("Always on top");
    on_top.set_active(settings::flag("on_top", false));
    let play_btn = gtk::Button::with_label("Play");
    let play_audio_btn = gtk::Button::with_label("Play with audio");
    let camera_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    for w in [
        hd.upcast_ref::<gtk::Widget>(),
        on_top.upcast_ref(),
        play_btn.upcast_ref(),
        play_audio_btn.upcast_ref(),
    ] {
        camera_actions.append(w);
    }

    let status = gtk::Label::new(None);
    status.set_xalign(0.0);
    status.set_wrap(true);
    status.set_selectable(true);

    let heading = |t: &str| {
        let l = gtk::Label::new(Some(t));
        l.set_xalign(0.0);
        l
    };
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    for w in [
        ffplay_row.upcast_ref::<gtk::Widget>(),
        heading("Devices on your network").upcast_ref(),
        devices_frame.upcast_ref(),
        device_actions.upcast_ref(),
        heading("Cameras").upcast_ref(),
        cameras_frame.upcast_ref(),
        camera_actions.upcast_ref(),
        status.upcast_ref(),
    ] {
        content.append(w);
    }
    window.set_child(Some(&content));

    ffplay_btn.connect_clicked(|_| {
        with_app(|app| app.install_ffplay());
    });
    let install_action = gtk::gio::SimpleAction::new("install-ffplay", None);
    install_action.connect_activate(|_, _| {
        with_app(|app| app.install_ffplay());
    });
    gtk_app.add_action(&install_action);
    let updates_action = gtk::gio::SimpleAction::new("check-updates", None);
    updates_action.connect_activate(|_, _| {
        with_app(|app| app.check_updates());
    });
    gtk_app.add_action(&updates_action);
    let about_action = gtk::gio::SimpleAction::new("about", None);
    about_action.connect_activate(|_, _| {
        with_app(|app| app.show_about());
    });
    gtk_app.add_action(&about_action);
    let tools_menu = gtk::gio::Menu::new();
    tools_menu.append(Some("Install ffplay…"), Some("app.install-ffplay"));
    let help_menu = gtk::gio::Menu::new();
    help_menu.append(Some("Check for updates…"), Some("app.check-updates"));
    help_menu.append(Some("About HikView"), Some("app.about"));
    let menu_bar = gtk::gio::Menu::new();
    menu_bar.append_submenu(Some("Tools"), &tools_menu);
    menu_bar.append_submenu(Some("Help"), &help_menu);
    gtk_app.set_menubar(Some(&menu_bar));
    window.set_show_menubar(true);
    scan_btn.connect_clicked(|_| {
        with_app(|app| app.scan());
    });
    connect_btn.connect_clicked(|_| {
        with_app(|app| app.connect());
    });
    ip.connect_activate(|_| {
        with_app(|app| app.connect());
    });
    devices.connect_row_selected(|_, row| {
        with_app(|app| app.device_picked(row));
    });
    devices.connect_row_activated(|_, _| {
        with_app(|app| app.connect());
    });
    // double-click plays without audio, as on Windows
    cameras.connect_row_activated(|_, _| {
        with_app(|app| app.play(false));
    });
    play_btn.connect_clicked(|_| {
        with_app(|app| app.play(false));
    });
    play_audio_btn.connect_clicked(|_| {
        with_app(|app| app.play(true));
    });
    for b in [&hd, &on_top] {
        b.connect_toggled(|_| {
            with_app(|app| app.save_options());
        });
    }

    let app = App {
        window: window.clone(),
        ffplay_row,
        ffplay_btn,
        ffplay_progress,
        devices,
        ip,
        scan_btn,
        connect_btn,
        cameras,
        hd,
        on_top,
        status,
        found: RefCell::new(vec![]),
        cams: RefCell::new(vec![]),
        session: RefCell::new(None),
    };
    APP.with(|cell| {
        let _ = cell.set(app);
    });
    window.present();

    with_app(|app| {
        app.scan();
        spawn(|send| {
            send(Msg::Update {
                is_manual: false,
                res: player::get_latest_version(),
            })
        });
        // reopen the last device if its login was saved
        if let Some(ip) = settings::get("last_ip") {
            app.ip.set_text(&ip);
            if let Some(login) = store::load(&ip) {
                app.connect_btn.set_sensitive(false);
                spawn(move |send| {
                    let res = net::list_cameras(&ip, 80, &login);
                    send(Msg::Cameras {
                        ip,
                        login,
                        save: true,
                        res,
                    });
                });
            }
        }
    });
}

pub fn run() {
    let gtk_app = gtk::Application::builder()
        .application_id("io.github.bytefoss.HikView")
        .build();
    gtk_app.connect_activate(build_window);
    gtk_app.run_with_args::<&str>(&[]); // HikView reads its own arguments in main.rs
}
