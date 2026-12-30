# omarchy-shell-dbus

Two Rust helpers for the Omarchy shell. Run one command per process.

- `omarchy-shell-dbus screensaver` handles idle inhibition on both ScreenSaver D-Bus paths. It releases each client's requests when that client disconnects.
- `omarchy-shell-dbus input-method` reports the active Fcitx5 input method. Send `cycle` or `cycle back` on standard input to switch.

The input watcher tracks the focused window by address. A terminal can change its title on every line without triggering a fresh query. A 480 ms check catches shortcuts that switch input methods silently. Routine polling pauses when the current session locks.

## Install

From the checkout on Linux, use a current Rust toolchain.

```sh
cargo install --locked --path .
export PATH="$HOME/.cargo/bin:$PATH"
omarchy-shell-dbus --version
```

These are long-running processes. Read one JSON object per line of standard output. For example, the screensaver starts with `{"inhibitors":[]}`. Run it only if your desktop leaves the ScreenSaver bus name free. The input watcher needs Fcitx5. Keep its standard input open to send commands.

## Test without a running shell

The integration tests use private buses and a mock input service. They need Python, dbus-python, PyGObject and `dbus-run-session`.

```sh
cargo test --locked
cargo build --release --locked
python tests/screensaver.py target/release/omarchy-shell-dbus screensaver
python tests/input_method.py target/release/omarchy-shell-dbus input-method
```
