#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod dashboard;
mod emoji;
mod localtime;
mod native;
mod overlay;
mod recorder;
mod storage;
mod ui;
mod writer;

fn main() {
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
