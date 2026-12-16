//! Main window on macOS (native AppKit), same flow as the Windows one in gui.rs:
//! scan -> devices -> Connect (login) -> cameras -> Play / Play with audio.
//! Worker threads post `Msg`s back to the main thread through the main dispatch queue.

use crate::net::{self, Camera, Device, Login};
use crate::player::{self, Req};
use crate::settings;
use crate::store;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::*;
use objc2_foundation::*;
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

/// The window's controls and what they show. Lives on the main thread (see `APP`).
struct App {
    mtm: MainThreadMarker,
    window: Retained<NSWindow>,
    ffplay_row: Retained<NSStackView>,
    ffplay_btn: Retained<NSButton>,
    ffplay_progress: Retained<NSProgressIndicator>,
    devices: Retained<NSTableView>,
    ip: Retained<NSTextField>,
    scan_btn: Retained<NSButton>,
    connect_btn: Retained<NSButton>,
    cameras: Retained<NSTableView>,
    hd: Retained<NSButton>,
    on_top: Retained<NSButton>,
    status: Retained<NSTextField>,
    found: RefCell<Vec<Device>>,
    cams: RefCell<Vec<Camera>>,
    session: RefCell<Option<(String, Login)>>,
}

thread_local! {
    static APP: OnceCell<App> = const { OnceCell::new() };
}

/// Runs `f` with the app, once it is built (AppKit may call in earlier, e.g. for table rows).
fn with_app<R>(f: impl FnOnce(&App) -> R) -> Option<R> {
    APP.with(|cell| cell.get().map(f))
}

/// From any thread: handles `msg` on the main thread.
fn post(msg: Msg) {
    DispatchQueue::main().exec_async(move || {
        with_app(|app| app.read_msg(msg));
    });
}

/// Runs `f` on a worker thread; its messages arrive in `read_msg` on the main thread.
fn spawn(f: impl FnOnce(&dyn Fn(Msg)) + Send + 'static) {
    std::thread::spawn(move || f(&post));
}

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and `Target` does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HikViewTarget"]
    /// Receives button actions, table callbacks and app events, and hands them to `App`.
    struct Target;

    impl Target {
        #[unsafe(method(scan:))]
        fn scan(&self, _sender: Option<&AnyObject>) {
            with_app(|app| app.scan());
        }

        #[unsafe(method(connect:))]
        fn connect(&self, _sender: Option<&AnyObject>) {
            with_app(|app| app.connect());
        }

        #[unsafe(method(play:))]
        fn play(&self, _sender: Option<&AnyObject>) {
            with_app(|app| app.play(false));
        }

        #[unsafe(method(playWithAudio:))]
        fn play_with_audio(&self, _sender: Option<&AnyObject>) {
            with_app(|app| app.play(true));
        }

        #[unsafe(method(installFfplay:))]
        fn install_ffplay(&self, _sender: Option<&AnyObject>) {
            with_app(|app| app.install_ffplay());
        }

        #[unsafe(method(checkForUpdates:))]
        fn check_for_updates(&self, _sender: Option<&AnyObject>) {
            with_app(|app| app.check_updates());
        }

        #[unsafe(method(about:))]
        fn about(&self, _sender: Option<&AnyObject>) {
            show_about();
        }

        #[unsafe(method(saveOptions:))]
        fn save_options(&self, _sender: Option<&AnyObject>) {
            with_app(|app| app.save_options());
        }

        /// Double-click: a device connects, a camera plays (without audio, as on Windows).
        #[unsafe(method(rowDoubleClicked:))]
        fn row_double_clicked(&self, sender: Option<&AnyObject>) {
            with_app(|app| {
                let is_devices = sender.is_some_and(|s| std::ptr::eq(s, as_any(&*app.devices)));
                if is_devices {
                    app.connect();
                } else {
                    app.play(false);
                }
            });
        }
    }

    unsafe impl NSObjectProtocol for Target {}

    unsafe impl NSApplicationDelegate for Target {
        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn should_terminate_after_last_window_closed(&self, _app: &NSApplication) -> bool {
            true
        }
    }

    unsafe impl NSTableViewDataSource for Target {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, table: &NSTableView) -> NSInteger {
            with_app(|app| app.rows(table).len() as NSInteger).unwrap_or(0)
        }

        #[unsafe(method_id(tableView:objectValueForTableColumn:row:))]
        fn object_value(
            &self,
            table: &NSTableView,
            column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<AnyObject>> {
            let col: usize = column
                .and_then(|c| c.identifier().to_string().parse().ok())
                .unwrap_or(0);
            let text = with_app(|app| {
                app.rows(table)
                    .get(row as usize)
                    .and_then(|r| r.get(col).cloned())
            })
            .flatten()
            .unwrap_or_default();
            Some(Retained::into_super(Retained::into_super(ns(&text))))
        }
    }

    unsafe impl NSControlTextEditingDelegate for Target {}

    unsafe impl NSTableViewDelegate for Target {
        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_did_change(&self, _note: &NSNotification) {
            with_app(|app| app.device_picked());
        }
    }
);

fn as_any<T: objc2::Message>(obj: &T) -> &AnyObject {
    // SAFETY: every Objective-C object is an AnyObject.
    unsafe { &*(obj as *const T as *const AnyObject) }
}

impl App {
    /// The cell texts of `table`'s rows.
    fn rows(&self, table: &NSTableView) -> Vec<Vec<String>> {
        if std::ptr::eq(table, &*self.devices) {
            self.found
                .borrow()
                .iter()
                .map(|d| {
                    vec![
                        d.ip.clone(),
                        d.model.clone(),
                        d.serial.clone(),
                        d.channels.to_string(),
                    ]
                })
                .collect()
        } else {
            self.cams
                .borrow()
                .iter()
                .map(|c| vec![c.ch.to_string(), c.name.clone(), c.status.clone()])
                .collect()
        }
    }

    fn set_status(&self, s: &str) {
        self.status.setStringValue(&ns(s));
    }

    fn is_checked(button: &NSButton) -> bool {
        button.state() == NSControlStateValueOn
    }

    fn save_options(&self) {
        let on = |b: &NSButton| if Self::is_checked(b) { "1" } else { "0" };
        settings::set("hd", on(&self.hd));
        settings::set("on_top", on(&self.on_top));
    }

    fn scan(&self) {
        self.scan_btn.setEnabled(false);
        self.set_status("Scanning the network…");
        spawn(|send| send(Msg::Devices(net::discover(Duration::from_secs(2)))));
    }

    fn device_picked(&self) {
        let row = self.devices.selectedRow();
        if row < 0 {
            return;
        }
        let ip = self.found.borrow().get(row as usize).map(|d| d.ip.clone());
        if let Some(ip) = ip {
            self.ip.setStringValue(&ns(&ip));
        }
    }

    fn port_for(&self, ip: &str) -> u16 {
        self.found
            .borrow()
            .iter()
            .find(|d| d.ip == ip)
            .map_or(80, |d| d.http_port)
    }

    /// Asks for the login in a dialog, then lists the device's cameras.
    fn connect(&self) {
        let ip = self.ip.stringValue().to_string().trim().to_string();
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
        let Some((login, save)) = self.ask_login(&ip, login, is_saved) else {
            return;
        };
        self.connect_btn.setEnabled(false);
        self.set_status(&format!("Connecting to {ip}…"));
        let port = self.port_for(&ip);
        spawn(move |send| {
            let res = net::list_cameras(&ip, port, &login);
            send(Msg::Cameras {
                ip,
                login,
                save,
                res,
            });
        });
    }

    /// The login dialog (a sheet-less alert with fields); None when cancelled.
    fn ask_login(&self, ip: &str, login: Login, is_saved: bool) -> Option<(Login, bool)> {
        let mtm = self.mtm;
        let user = NSTextField::textFieldWithString(&ns(&login.user), mtm);
        let pass = NSSecureTextField::new(mtm);
        pass.setStringValue(&ns(&login.pass));
        let code = NSTextField::textFieldWithString(&ns(&login.code), mtm);
        code.setPlaceholderString(Some(&ns("only if the stream is encrypted")));
        let save = unsafe {
            NSButton::checkboxWithTitle_target_action(
                &ns("Save login in the Keychain"),
                None,
                None,
                mtm,
            )
        };
        save.setState(if is_saved {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        for field in [&*user, &pass, &*code] {
            field
                .widthAnchor()
                .constraintEqualToConstant(230.0)
                .setActive(true);
        }
        let label = |t: &str| {
            Retained::into_super(Retained::into_super(NSTextField::labelWithString(
                &ns(t),
                mtm,
            )))
        };
        let view = |v: &NSView| v.retain();
        let rows = NSArray::from_retained_slice(&[
            NSArray::from_retained_slice(&[label("Username"), view(&user)]),
            NSArray::from_retained_slice(&[label("Password"), view(&pass)]),
            NSArray::from_retained_slice(&[label("Verification code"), view(&code)]),
            NSArray::from_retained_slice(&[NSGridCell::emptyContentView(mtm), view(&save)]),
        ]);
        let grid = NSGridView::gridViewWithViews(&rows, mtm);
        grid.setRowSpacing(8.0);
        grid.setFrameSize(grid.fittingSize());

        let alert = NSAlert::new(mtm);
        unsafe {
            alert.setIcon(
                NSApplication::sharedApplication(mtm)
                    .applicationIconImage()
                    .as_deref(),
            )
        };
        alert.setMessageText(&ns(&format!("Connect to {ip}")));
        alert.setInformativeText(&ns("Enter the device's login."));
        alert.addButtonWithTitle(&ns("Connect"));
        alert.addButtonWithTitle(&ns("Cancel"));
        alert.setAccessoryView(Some(&grid));
        alert.layout();
        alert.window().setInitialFirstResponder(Some(&pass));
        if alert.runModal() != NSAlertFirstButtonReturn {
            return None;
        }
        let login = Login {
            user: user.stringValue().to_string().trim().into(),
            pass: pass.stringValue().to_string(),
            code: code.stringValue().to_string().trim().into(),
        };
        Some((login, Self::is_checked(&save)))
    }

    fn show_error(&self, e: &str) {
        let alert = NSAlert::new(self.mtm);
        unsafe {
            alert.setIcon(
                NSApplication::sharedApplication(self.mtm)
                    .applicationIconImage()
                    .as_deref(),
            )
        };
        alert.setAlertStyle(NSAlertStyle::Warning);
        alert.setMessageText(&ns("HikView"));
        alert.setInformativeText(&ns(e));
        alert.beginSheetModalForWindow_completionHandler(&self.window, None);
    }

    /// HikView > Check for Updates: always answers, unlike the quiet check at startup.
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
        let alert = NSAlert::new(self.mtm);
        unsafe {
            alert.setIcon(
                NSApplication::sharedApplication(self.mtm)
                    .applicationIconImage()
                    .as_deref(),
            )
        };
        alert.setMessageText(&ns(&format!("HikView {latest} is available")));
        alert.setInformativeText(&ns(&format!(
            "You have {}. Open the download page?",
            env!("CARGO_PKG_VERSION")
        )));
        alert.addButtonWithTitle(&ns("Download"));
        alert.addButtonWithTitle(&ns("Not now"));
        if alert.runModal() == NSAlertFirstButtonReturn {
            player::open_url(&format!("{}/releases/latest", player::REPO_URL));
        } else {
            settings::set("skipped_version", latest);
        }
    }

    /// From the download row or the HikView menu (to install or update it by hand).
    fn install_ffplay(&self) {
        if !self.ffplay_btn.isEnabled() {
            return; // already downloading
        }
        self.ffplay_row.setHidden(false);
        self.ffplay_btn.setEnabled(false);
        self.ffplay_btn.setTitle(&ns("Downloading ffplay…"));
        self.ffplay_progress.setDoubleValue(0.0);
        self.ffplay_progress.setHidden(false);
        self.set_status("Downloading ffplay (about 30 MB)…");
        spawn(|send| {
            let res = player::install_ffplay(&|percent| send(Msg::FfplayProgress(percent)));
            send(Msg::FfplayInstalled(res));
        });
    }

    fn play(&self, audio: bool) {
        let Some((ip, login)) = self.session.borrow().clone() else {
            self.set_status("Connect to a device first.");
            return;
        };
        let row = self.cameras.selectedRow();
        let Some(cam) = (row >= 0)
            .then(|| self.cams.borrow().get(row as usize).cloned())
            .flatten()
        else {
            self.set_status("Select a camera first.");
            return;
        };
        let r = Req {
            title: format!("{} - {}", cam.name, ip),
            ip,
            ch: cam.ch,
            sub: !Self::is_checked(&self.hd),
            audio,
            on_top: Self::is_checked(&self.on_top),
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
                self.scan_btn.setEnabled(true);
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
                if list.len() == 1 && self.ip.stringValue().length() == 0 {
                    self.ip.setStringValue(&ns(&list[0].ip));
                }
                *self.found.borrow_mut() = list;
                self.devices.reloadData();
            }
            Msg::Cameras {
                ip,
                login,
                save,
                res,
            } => {
                self.connect_btn.setEnabled(true);
                match res {
                    Ok(cams) => {
                        self.set_status(&match store::store(&ip, &login, save) {
                            Err(e) => format!("Could not save the login: {e}"),
                            Ok(()) => format!(
                                "{ip}: {} camera(s). Select one and click Play.",
                                cams.len()
                            ),
                        });
                        let has_cams = !cams.is_empty();
                        *self.cams.borrow_mut() = cams;
                        self.cameras.reloadData();
                        if has_cams {
                            self.cameras.selectRowIndexes_byExtendingSelection(
                                &NSIndexSet::indexSetWithIndex(0),
                                false,
                            );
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
                // macOS couldn't decode the stream and ffplay isn't there: offer the download
                if e.contains("ffplay") && player::ffplay_path().is_none() {
                    self.ffplay_row.setHidden(false);
                }
                self.set_status(&e);
                self.show_error(&e);
            }
            Msg::FfplayProgress(percent) => self.ffplay_progress.setDoubleValue(percent as f64),
            Msg::FfplayInstalled(res) => {
                self.ffplay_progress.setHidden(true);
                self.ffplay_btn.setEnabled(true);
                self.ffplay_btn.setTitle(&ns("Download and install ffplay"));
                match res {
                    Ok(path) => {
                        self.ffplay_row.setHidden(true);
                        self.set_status(&format!(
                            "ffplay installed in {}. Click Play again.",
                            path.display()
                        ));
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
                    let alert = NSAlert::new(self.mtm);
                    unsafe {
                        alert.setIcon(
                            NSApplication::sharedApplication(self.mtm)
                                .applicationIconImage()
                                .as_deref(),
                        )
                    };
                    alert.setMessageText(&ns("HikView is up to date"));
                    alert.setInformativeText(&ns(&s));
                    alert.beginSheetModalForWindow_completionHandler(&self.window, None);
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

fn button(
    title: &str,
    action: objc2::runtime::Sel,
    target: &Target,
    mtm: MainThreadMarker,
) -> Retained<NSButton> {
    unsafe { NSButton::buttonWithTitle_target_action(&ns(title), Some(target), Some(action), mtm) }
}

fn checkbox(
    title: &str,
    is_on: bool,
    target: &Target,
    mtm: MainThreadMarker,
) -> Retained<NSButton> {
    let b = unsafe {
        NSButton::checkboxWithTitle_target_action(
            &ns(title),
            Some(target),
            Some(sel!(saveOptions:)),
            mtm,
        )
    };
    b.setState(if is_on {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    b
}

/// A bordered, scrolling table with `columns` (title, width); its column identifiers are "0", "1", ….
fn table(
    columns: &[(&str, f64)],
    target: &Target,
    mtm: MainThreadMarker,
) -> (Retained<NSTableView>, Retained<NSScrollView>) {
    let table = NSTableView::new(mtm);
    for (i, (title, width)) in columns.iter().enumerate() {
        let col = NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &ns(&i.to_string()));
        col.setTitle(&ns(title));
        col.setWidth(*width);
        col.setEditable(false);
        table.addTableColumn(&col);
    }
    table.setUsesAlternatingRowBackgroundColors(true);
    table.setColumnAutoresizingStyle(
        NSTableViewColumnAutoresizingStyle::LastColumnOnlyAutoresizingStyle,
    );
    unsafe {
        table.setDataSource(Some(ProtocolObject::from_ref(target)));
        table.setDelegate(Some(ProtocolObject::from_ref(target)));
        table.setTarget(Some(target));
        table.setDoubleAction(Some(sel!(rowDoubleClicked:)));
    }
    let scroll = NSScrollView::new(mtm);
    scroll.setDocumentView(Some(&table));
    scroll.setHasVerticalScroller(true);
    scroll.setBorderType(NSBorderType::BezelBorder);
    (table, scroll)
}

fn row(views: &[&NSView], mtm: MainThreadMarker) -> Retained<NSStackView> {
    let views: Vec<Retained<NSView>> = views.iter().map(|v| v.retain()).collect();
    let row = NSStackView::stackViewWithViews(&NSArray::from_retained_slice(&views), mtm);
    row.setSpacing(8.0);
    row
}

/// AppKit's About panel with the version, "ByteFOSS" and a link to the repo.
fn show_about() {
    let mtm = MainThreadMarker::new().expect("menus run on the main thread");
    let credits =
        NSMutableAttributedString::from_nsstring(&ns(&format!("ByteFOSS\n{}", player::REPO_URL)));
    let link_start = "ByteFOSS\n".len();
    if let Some(url) = NSURL::URLWithString(&ns(player::REPO_URL)) {
        unsafe {
            credits.addAttribute_value_range(
                NSLinkAttributeName,
                &url,
                NSRange::new(link_start, player::REPO_URL.len()),
            )
        };
    }
    let ns_app = NSApplication::sharedApplication(mtm);
    // name and icon given explicitly: without an app bundle AppKit shows "hikview" and a folder
    let mut keys = unsafe {
        vec![
            NSAboutPanelOptionApplicationName,
            NSAboutPanelOptionApplicationVersion,
            NSAboutPanelOptionCredits,
        ]
    };
    let name = ns("HikView");
    let version = ns(env!("CARGO_PKG_VERSION"));
    let mut values = vec![as_any(&*name), as_any(&*version), as_any(&*credits)];
    let icon = ns_app.applicationIconImage();
    if let Some(icon) = &icon {
        keys.push(unsafe { NSAboutPanelOptionApplicationIcon });
        values.push(as_any(&**icon));
    }
    let options = NSDictionary::from_slices(&keys, &values);
    unsafe { ns_app.orderFrontStandardAboutPanelWithOptions(&options) };
    #[allow(deprecated)]
    ns_app.activateIgnoringOtherApps(true);
}

/// The app menu (About, Check for Updates, Install ffplay, Quit) and an Edit menu, so ⌘Q and copy/paste in the text fields work.
fn build_menu(app: &NSApplication, mtm: MainThreadMarker) {
    let item = |title: &str, action: objc2::runtime::Sel, key: &str| unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &ns(title),
            Some(action),
            &ns(key),
        )
    };
    let submenu = |title: &str, items: &[Retained<NSMenuItem>]| {
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns(title));
        for i in items {
            menu.addItem(i);
        }
        let holder = NSMenuItem::new(mtm);
        holder.setSubmenu(Some(&menu));
        holder
    };
    let bar = NSMenu::new(mtm);
    bar.addItem(&submenu(
        "HikView",
        &[
            item("About HikView", sel!(about:), ""),
            item("Check for Updates…", sel!(checkForUpdates:), ""),
            NSMenuItem::separatorItem(mtm),
            item("Install ffplay…", sel!(installFfplay:), ""),
            NSMenuItem::separatorItem(mtm),
            item("Quit HikView", sel!(terminate:), "q"),
        ],
    ));
    bar.addItem(&submenu(
        "Edit",
        &[
            item("Cut", sel!(cut:), "x"),
            item("Copy", sel!(copy:), "c"),
            item("Paste", sel!(paste:), "v"),
            item("Select All", sel!(selectAll:), "a"),
        ],
    ));
    app.setMainMenu(Some(&bar));
}

pub fn run() {
    let mtm = MainThreadMarker::new().expect("the window must start on the main thread");
    let ns_app = NSApplication::sharedApplication(mtm);
    ns_app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    build_menu(&ns_app, mtm);
    // the Dock and dialogs show HikView's icon (the same .ico the Windows exe embeds)
    let icon = NSData::with_bytes(include_bytes!("../res/hikview.ico"));
    if let Some(image) = NSImage::initWithData(objc2::AllocAnyThread::alloc(), &icon) {
        unsafe { ns_app.setApplicationIconImage(Some(&image)) };
    }
    let target: Retained<Target> = unsafe { msg_send![Target::alloc(mtm), init] };
    ns_app.setDelegate(Some(ProtocolObject::from_ref(&*target)));

    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(600.0, 560.0)),
            NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable
                | NSWindowStyleMask::Resizable,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&ns("HikView"));
    window.setContentMinSize(NSSize::new(520.0, 420.0));

    let label = |t: &str| NSTextField::labelWithString(&ns(t), mtm);
    // shown only when macOS can't decode a stream and ffplay isn't installed
    let ffplay_btn = button(
        "Download and install ffplay",
        sel!(installFfplay:),
        &target,
        mtm,
    );
    let ffplay_progress = NSProgressIndicator::new(mtm);
    ffplay_progress.setStyle(NSProgressIndicatorStyle::Bar);
    ffplay_progress.setIndeterminate(false);
    ffplay_progress.setMinValue(0.0);
    ffplay_progress.setMaxValue(100.0);
    ffplay_progress
        .widthAnchor()
        .constraintEqualToConstant(120.0)
        .setActive(true);
    ffplay_progress.setHidden(true);
    let ffplay_text = label("ffplay (part of FFmpeg) plays streams the system can't decode.");
    let ffplay_row = row(&[&ffplay_text, &ffplay_progress, &ffplay_btn], mtm);
    ffplay_row.setHidden(true);
    let (devices, devices_scroll) = table(
        &[
            ("IP", 120.0),
            ("Model", 170.0),
            ("Serial", 170.0),
            ("Channels", 70.0),
        ],
        &target,
        mtm,
    );
    let scan_btn = button("Scan", sel!(scan:), &target, mtm);
    let ip = NSTextField::new(mtm);
    ip.setPlaceholderString(Some(&ns("Device IP")));
    ip.widthAnchor()
        .constraintEqualToConstant(220.0)
        .setActive(true);
    let connect_btn = button("Connect…", sel!(connect:), &target, mtm);
    let (cameras, cameras_scroll) = table(
        &[("Ch", 50.0), ("Name", 330.0), ("Status", 130.0)],
        &target,
        mtm,
    );
    let hd = checkbox("HD (main stream)", settings::flag("hd", true), &target, mtm);
    let on_top = checkbox(
        "Always on top",
        settings::flag("on_top", false),
        &target,
        mtm,
    );
    let play_btn = button("Play", sel!(play:), &target, mtm);
    let play_audio_btn = button("Play with audio", sel!(playWithAudio:), &target, mtm);
    let status = label("");
    status.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    status.setSelectable(true);

    let parts: Vec<Retained<NSView>> = vec![
        Retained::into_super(ffplay_row.clone()),
        Retained::into_super(Retained::into_super(label("Devices on your network"))),
        Retained::into_super(devices_scroll.clone()),
        Retained::into_super(row(&[&scan_btn, &ip, &connect_btn], mtm)),
        Retained::into_super(Retained::into_super(label("Cameras"))),
        Retained::into_super(cameras_scroll.clone()),
        Retained::into_super(row(&[&hd, &on_top, &play_btn, &play_audio_btn], mtm)),
        Retained::into_super(Retained::into_super(status.clone())),
    ];
    let stack = NSStackView::stackViewWithViews(&NSArray::from_retained_slice(&parts), mtm);
    stack.setOrientation(NSUserInterfaceLayoutOrientation::Vertical);
    stack.setAlignment(NSLayoutAttribute::Leading);
    stack.setSpacing(8.0);
    stack.setEdgeInsets(NSEdgeInsets {
        top: 12.0,
        left: 12.0,
        bottom: 12.0,
        right: 12.0,
    });
    // the lists and the status line span the window; the camera list takes the spare height
    let full_width: [&NSView; 4] = [&ffplay_row, &devices_scroll, &cameras_scroll, &status];
    for view in full_width {
        view.leadingAnchor()
            .constraintEqualToAnchor_constant(&stack.leadingAnchor(), 12.0)
            .setActive(true);
        view.trailingAnchor()
            .constraintEqualToAnchor_constant(&stack.trailingAnchor(), -12.0)
            .setActive(true);
    }
    devices_scroll
        .heightAnchor()
        .constraintEqualToConstant(140.0)
        .setActive(true);
    cameras_scroll
        .heightAnchor()
        .constraintGreaterThanOrEqualToConstant(140.0)
        .setActive(true);
    cameras_scroll
        .setContentHuggingPriority_forOrientation(1.0, NSLayoutConstraintOrientation::Vertical);
    window.setContentView(Some(&stack));
    window.center();

    let app = App {
        mtm,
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

    window.makeKeyAndOrderFront(None);
    #[allow(deprecated)] // activate() needs macOS 14
    ns_app.activateIgnoringOtherApps(true);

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
            app.ip.setStringValue(&ns(&ip));
            if let Some(login) = store::load(&ip) {
                app.connect_btn.setEnabled(false);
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
    ns_app.run();
}
