# TTOverlay

A Windows app that records TikTok Live sessions, shows their statistics, and puts a live chat overlay on screen.

- **Record:** enter a username and press **Start Recording**. Joins, chats (with stickers and emoji), gifts, follows, likes, viewer counts and top contributors are saved; dropped connections reconnect until you stop or the live ends.
- **Statistics:** per session: an activity chart you can zoom and drag, and Events, Chat, Users, Gifts and Contributors tables with search, filters and resizable columns.
- **Overlay:** a transparent, click-through window with chat, join and gift alerts, viewer/like/coin counters and top contributors. Size, opacity, blur and alert behaviour are adjustable.

Everything stays on your computer in `%LOCALAPPDATA%\TTOverlay` (one small DuckDB file per session). Set `TTOVERLAY_DATA_DIR` to use another folder.

## Download

Builds are attached to each [GitHub Actions run](../../actions) and to [Releases](../../releases):

- `TTOverlay-<version>-setup.exe`: setup wizard
- `TTOverlay-<version>.msi`: Windows Installer
- `TTOverlay-<version>-portable.zip`: unzip and run

## Build

```powershell
cargo run                                   # run from source
cargo test --locked -- --test-threads=1     # tests
.\packaging\build-installers.ps1            # release + zip, .msi (WiX 3), setup .exe (Inno Setup 6)
```

Every push builds and tests on GitHub Actions; pushing a tag like `v0.2.0` publishes a release.

See [docs/Recorder.md](docs/Recorder.md) for the storage layout, queries and recording behaviour.
