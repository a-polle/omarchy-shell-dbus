# omarchy-shell-dbus

Two Rust helpers for the Omarchy shell. Run one command per process.

- `omarchy-shell-dbus screensaver` handles idle inhibition on both ScreenSaver D-Bus paths. It releases each client's requests when that client disconnects.
- `omarchy-shell-dbus input-method` reports the active Fcitx5 input method. Send `cycle` or `cycle back` on standard input to switch.

The input watcher tracks the focused window by address. A terminal can change its title on every line without triggering a fresh query. A 480 ms check catches shortcuts that switch input methods silently. Routine polling pauses when the current session locks.

## Build and test

The integration tests use private buses and a mock input service. They need Python, dbus-python, PyGObject and `dbus-run-session`.

```sh
cargo test --locked
cargo build --release --locked
python tests/screensaver.py target/release/omarchy-shell-dbus screensaver
python tests/input_method.py target/release/omarchy-shell-dbus input-method
```
