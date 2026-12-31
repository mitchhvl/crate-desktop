// No console window next to the app on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    match crate_desktop::build() {
        Ok(app) => crate_desktop::run(app),
        Err(err) => {
            eprintln!("Crate could not start: {err}");
            std::process::exit(1);
        }
    }
}
