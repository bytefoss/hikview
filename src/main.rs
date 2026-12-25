#![windows_subsystem = "windows"]

mod aac;
mod audio;
mod depack;
#[cfg(windows)]
mod grid;
#[cfg(windows)]
mod gui;
#[cfg(target_os = "macos")]
#[path = "gui_mac.rs"]
mod gui;
#[cfg(all(unix, not(target_os = "macos")))]
#[path = "gui_gtk.rs"]
mod gui;
mod net;
mod player;
mod settings;
mod store;
#[cfg(windows)]
mod video;
#[cfg(target_os = "macos")]
#[path = "video_mac.rs"]
mod video;
#[cfg(any(windows, target_os = "macos"))]
mod zoom;

fn main() {
    #[cfg(windows)]
    player::init_job();
    let a: Vec<String> = std::env::args().collect();
    // Developer check: `hikview --play-file clip.h264` plays a raw stream through the same output path.
    if a.len() == 3 && a[1] == "--play-file" {
        let r = player::play_file(&a[2]);
        player::log(&format!("{r:?}"));
        std::process::exit(if r.is_ok() { 0 } else { 1 });
    }
    gui::run();
}
