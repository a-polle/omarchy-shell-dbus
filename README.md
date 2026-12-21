# omarchy-shell-dbus

Lightweight Rust D-Bus helpers for the Omarchy desktop shell, replacing two resident Python + PyGObject processes with one small binary:

- `omarchy-shell-dbus screensaver`: drop-in replacement for `shell/plugins/services/idle/screensaver.py` (`org.freedesktop.ScreenSaver` on `/org/freedesktop/ScreenSaver` and `/ScreenSaver`).
- `omarchy-shell-dbus input-method`: drop-in replacement for `default/input-methods/indicator.py` (Fcitx5 `Controller1` watcher with cached group methods, Linux `inotify` profile tracking, and `cycle` / `cycle back` commands on stdin).

## Build and test

```bash
cargo test
cargo build --release
python tests/screensaver.py target/release/omarchy-shell-dbus screensaver
```

The integration test requires dbus-python and dbus-run-session. It uses a private bus to check both object paths, cookie ownership, concurrent requests, client disconnects and shutdown when the shell closes its pipe.

## Measured savings (Omarchy 4.6.1, 2026-12-15)

| Subcommand | Machine | Python PSS | Rust PSS | Python cold start | Rust cold start |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `screensaver` | i7-11370H | 16.8 MiB | 1.8 MiB | n/a | n/a |
| `input-method` | i7-11370H | 16.7 MiB | 1.9 MiB | 79.4 ms | 1.5 ms |
| `input-method` | i7-3667U (2012) | 18.3 MiB | 1.9 MiB | 149.0 ms | 4.2 ms |

License: MIT.
