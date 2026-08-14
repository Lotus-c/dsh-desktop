// GUI subsystem on Windows so no console window appears, even in debug builds.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    dsh_desktop_lib::run()
}
