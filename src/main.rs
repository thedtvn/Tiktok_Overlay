#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod dashboard;
mod emoji;
mod localtime;
mod native;
mod overlay;
mod recorder;
mod storage;
mod tray;
mod ui;
mod uninstall;
mod writer;

fn main() {
    // Run by the .msi's uninstall: ask about deleting the data, then exit without starting.
    if let Some(code) = uninstall::run_from_args() {
        std::process::exit(code);
    }

    let recorder = match recorder::Recorder::new() {
        Ok(recorder) => recorder,
        Err(err) => {
            eprintln!("Failed to initialize recorder: {err}");
            ui::show_startup_error(err);
            return;
        }
    };

    let recorder_for_ui = recorder.clone();
    ui::run(recorder_for_ui);
    recorder.shutdown();
}
