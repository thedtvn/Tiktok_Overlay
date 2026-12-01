//! `ttoverlay.exe --uninstall "<data folder>"`: run by the .msi while it uninstalls (the setup
//! .exe asks with its own dialog). Asks whether to also delete the recordings and settings in
//! that folder and deletes it only on Yes. The .msi doesn't run it for silent uninstalls or
//! upgrades, so those always keep the data.

use std::path::Path;

/// Handles `--uninstall <folder>` and returns the exit code, or `None` for a normal start.
pub fn run_from_args() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next()?.to_str() != Some("--uninstall") {
        return None;
    }
    let Some(folder) = args.next() else {
        return Some(2);
    };
    Some(ask_and_remove(Path::new(&folder)))
}

fn ask_and_remove(folder: &Path) -> i32 {
    if !is_data_folder(folder) {
        return 0;
    }
    let sessions = count_sessions(folder);
    let what = match sessions {
        0 => "your settings".to_string(),
        1 => "1 recorded session and your settings".to_string(),
        n => format!("{n} recorded sessions and your settings"),
    };
    let question = format!(
        "Also delete {what}?\n\n{}\n\nChoose No to keep them for a later install. Deleting can't be undone.",
        folder.display()
    );
    if !dialog::confirm("Uninstall TTOverlay", &question) {
        return 0;
    }
    match std::fs::remove_dir_all(folder) {
        Ok(()) => 0,
        Err(err) => {
            dialog::warn(
                "Uninstall TTOverlay",
                &format!(
                    "Some files couldn't be deleted ({err}).\n\nChoose Exit from TTOverlay's tray menu if it's running, then delete this folder yourself:\n{}",
                    folder.display()
                ),
            );
            1
        }
    }
}

/// Only a folder named TTOverlay that holds the app's files, so a wrong argument can't delete
/// anything else.
fn is_data_folder(folder: &Path) -> bool {
    folder
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("TTOverlay"))
        && (folder.join("settings.duckdb").is_file() || folder.join("sessions").is_dir())
}

fn count_sessions(folder: &Path) -> usize {
    std::fs::read_dir(folder.join("sessions"))
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("duckdb"))
                })
                .count()
        })
        .unwrap_or(0)
}

#[cfg(windows)]
mod dialog {
    use windows::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
        MB_YESNO, MessageBoxW,
    };
    use windows::core::HSTRING;

    pub fn confirm(title: &str, text: &str) -> bool {
        let style = MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SETFOREGROUND | MB_TOPMOST;
        unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(title), style) == IDYES }
    }

    pub fn warn(title: &str, text: &str) {
        let style = MB_OK | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST;
        unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(title), style) };
    }
}

#[cfg(not(windows))]
mod dialog {
    pub fn confirm(_title: &str, _text: &str) -> bool {
        false
    }

    pub fn warn(_title: &str, text: &str) {
        eprintln!("{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::{count_sessions, is_data_folder};

    #[test]
    fn only_a_ttoverlay_folder_with_app_files_counts_as_data() {
        let root =
            std::env::temp_dir().join(format!("ttoverlay-uninstall-{}", uuid::Uuid::new_v4()));
        let data = root.join("TTOverlay");
        let other = root.join("Other");
        std::fs::create_dir_all(data.join("sessions")).unwrap();
        std::fs::create_dir_all(other.join("sessions")).unwrap();
        let empty = root.join("empty").join("TTOverlay");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(data.join("sessions").join("a_1_x.duckdb"), b"").unwrap();
        std::fs::write(data.join("sessions").join("b_2_y.duckdb"), b"").unwrap();
        std::fs::write(data.join("sessions").join("notes.txt"), b"").unwrap();

        assert!(is_data_folder(&data));
        assert!(!is_data_folder(&other), "wrong name");
        assert!(!is_data_folder(&empty), "no app files inside");
        assert!(!is_data_folder(&root.join("TTOverlay-missing")));
        assert_eq!(count_sessions(&data), 2);

        std::fs::remove_dir_all(&root).unwrap();
    }
}
