# TTOverlay

A Windows app that records TikTok Live sessions, shows their statistics, and puts a live chat overlay on screen.

- **Record:** enter a username and press **Start Recording**. Joins, chats (with stickers and emoji), gifts, follows, likes, viewer counts and top contributors are saved; dropped connections reconnect until you stop or the live ends.
- **Statistics:** per session: an activity chart you can zoom and drag, and Events, Chat, Users, Gifts and Contributors tables with search, filters and resizable columns.
- **Overlay:** a transparent, click-through window with chat, join and gift alerts, viewer/like/coin counters and top contributors. Size, opacity, blur and alert behaviour are adjustable.

Closing the main window keeps TTOverlay recording in the system tray without closing the overlay. Use the tray icon to open the window again or exit.

Everything stays on your computer in `%LOCALAPPDATA%\TTOverlay` (one small DuckDB file per session). Set `TTOVERLAY_DATA_DIR` to use another folder.

## Download

Every push makes a draft release `TTOverlay-<version>-<commit>` (e.g. `TTOverlay-010-2101459`) under [Releases](../../releases), with:

- `TTOverlay-…-setup.exe`: setup wizard
- `TTOverlay-….msi`: Windows Installer
- `TTOverlay-…-portable.exe`: the app itself, no install (one file)

Installing a newer build replaces the old one in the folder it was installed to. Uninstalling asks whether to also delete your recordings and settings (default: keep them).

## Build

```powershell
cargo run                                   # run from source
cargo test --locked -- --test-threads=1     # tests
.\packaging\build-installers.ps1            # release + portable .exe, .msi (WiX 3), setup .exe (Inno Setup 6)
```

DuckDB is compiled into the app, so the first build takes a while. GitHub Actions only builds (tests run locally); pushing a tag like `v0.2.0` publishes a release for it.

See [docs/Recorder.md](docs/Recorder.md) for the storage layout, queries and recording behaviour.
