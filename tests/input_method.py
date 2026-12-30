"""Test keyboard switching against a private Fcitx service and Hyprland socket."""
import collections
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import sys
import tempfile
import threading
import time

from gi.repository import Gio, GLib


def main():
    if sys.argv[1:2] != ["--fixture"]:
        with tempfile.TemporaryDirectory(prefix="input-test.") as folder:
            env = dict(HOME=folder, XDG_RUNTIME_DIR=folder, PATH="/usr/bin:/bin",
                       GIO_USE_VFS="local", LANG="C.UTF-8", PYTHONDONTWRITEBYTECODE="1")
            subprocess.run(["dbus-run-session", "--", sys.executable, __file__,
                            "--fixture", *sys.argv[1:]], check=True, env=env, timeout=30)
        return

    assert "HYPRLAND_INSTANCE_SIGNATURE" not in os.environ and Path.home().name.startswith("input-test.")
    controller = "org.fcitx.Fcitx.Controller1"
    methods = {"InputMethodGroups": ("", ["as"]), "CurrentInputMethodGroup": ("", ["s"]),
               "InputMethodGroupInfo": ("s", ["s", "a(ss)"]), "SetCurrentIM": ("s", []),
               "CurrentInputMethodInfo": ("", list("sssssssbs") + ["a{sv}"])}
    xml = f'<node><interface name="{controller}">'
    for method, (args, reply) in methods.items():
        xml += f'<method name="{method}">'
        xml += ''.join(f'<arg type="{sig}" direction="in"/>' for sig in args)
        xml += ''.join(f'<arg type="{sig}" direction="out"/>' for sig in reply)
        xml += '</method>'
    node = Gio.DBusNodeInfo.new_for_xml(xml + '</interface></node>')
    current = "keyboard-de"
    calls = collections.Counter()

    def respond(conn, sender, path, iface, name, params, invocation):
        nonlocal current
        calls[name] += 1
        if name == "SetCurrentIM":
            current, = params.unpack()
        values = {"CurrentInputMethodGroup": ("Default",),
                  "InputMethodGroupInfo": ("de", [("keyboard-de", ""), ("mozc", "")]),
                  "InputMethodGroups": (["Default"],),
                  "CurrentInputMethodInfo": (current, "Test", "", "", "DE", "de", "", False, "", {}),
                  "SetCurrentIM": ()}
        invocation.return_value(GLib.Variant('(' + ''.join(methods[name][1]) + ')', values[name]))

    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    bus.register_object("/controller", node.interfaces[0], respond, None, None)

    def owner(take):
        op = "RequestName" if take else "ReleaseName"
        name = "org.fcitx.Fcitx5"
        args = GLib.Variant("(su)", (name, 4)) if take else GLib.Variant("(s)", (name,))
        reply = bus.call_sync("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                              op, args, None, 0, 3000, None)
        assert reply.unpack()[0] == 1

    owner(True)
    loop = GLib.MainLoop()
    threading.Thread(target=loop.run, daemon=True).start()
    fake = Path.home() / "hyprctl"
    fake.write_text("#!/bin/bash\ntest \"$*\" = '-j devices' || exit 1\necho '{\"keyboards\":[]}'\n")
    fake.chmod(0o700)
    os.environ["PATH"] = str(Path.home()) + ":" + os.environ["PATH"]
    folder = Path.home() / "hypr" / "fixture"
    folder.mkdir(parents=True)
    os.environ["HYPRLAND_INSTANCE_SIGNATURE"] = "fixture"
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(str(folder / ".socket2.sock"))
        listener.listen(1)
        listener.settimeout(3)
        proc = subprocess.Popen(sys.argv[2:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)

        def expect(engine, limit=2):
            assert select.select([proc.stdout], [], [], limit)[0], ("timeout", engine, proc.poll())
            state = json.loads(proc.stdout.readline())
            assert state["current"] == engine, state

        try:
            expect("keyboard-de")
            with listener.accept()[0] as events:
                time.sleep(.55)
                calls.clear()
                for i in range(60):
                    events.sendall((f"windowtitle>>abc\nwindowtitlev2>>abc,frame{i}\n"
                                    f"activewindow>>foot,frame{i}\nactivewindowv2>>abc\n").encode())
                    time.sleep(.1)
                count = calls["CurrentInputMethodInfo"]
                assert count <= 15, calls
                current = "mozc"
                t = time.monotonic()
                events.sendall(b"activewindow>>foot,second\nactivewindowv2>>def\n")
                expect(current, .2)
                focus = time.monotonic() - t
                current = "keyboard-de"
                t = time.monotonic()
                expect(current, .5)
                switch = time.monotonic() - t
                for command, engine in ((b"cycle\n", "mozc"), (b"cycle back\n", "keyboard-de")):
                    proc.stdin.write(command)
                    proc.stdin.flush()
                    expect(engine)
                owner(False)
                expect("")
                owner(True)
                expect("keyboard-de")
                proc.stdin.close()
                assert proc.wait(timeout=3) == 0
                print(json.dumps({"queries_in_6s": count, "focus_s": focus,
                                  "external_switch_s": switch, "cycle_and_restart": "pass"}))
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=3)
            loop.quit()


if __name__ == "__main__":
    main()
