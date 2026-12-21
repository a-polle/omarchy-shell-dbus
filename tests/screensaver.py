"""Run the helper command on a fresh private session bus."""
import concurrent.futures
import json
import os
import signal
import subprocess
import sys

import dbus

NAME = "org.freedesktop.ScreenSaver"


def client(path="/ScreenSaver"):
    bus = dbus.SessionBus(private=True)
    return bus, dbus.Interface(bus.get_object(NAME, path, introspect=False), NAME)


def read():
    return json.loads(proc.stdout.readline())["inhibitors"]


if sys.argv[1:2] != ["--private-session"]:
    os.execvp("dbus-run-session", [
        "dbus-run-session", "--", sys.executable, __file__, "--private-session", *sys.argv[1:]
    ])

signal.alarm(15)
with subprocess.Popen(sys.argv[2:], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
    try:
        assert read() == []
        a, first = client("/org/freedesktop/ScreenSaver")
        b, second = client()
        cookie = first.Inhibit("one", "video")
        one = [{"app": "one", "reason": "video"}]
        assert read() == one
        second.UnInhibit(cookie)
        other = second.Inhibit("two", "music")
        assert read() == one + [{"app": "two", "reason": "music"}]
        second.UnInhibit(other)
        assert read() == one
        a.close()
        assert read() == []
        clients = [client() for _ in range(8)]
        with concurrent.futures.ThreadPoolExecutor(8) as pool:
            for _ in range(10):
                cookies = list(pool.map(lambda x: x[1].Inhibit("test", "play"), clients))
                assert len([read() for _ in clients][-1]) == len(clients)
                list(pool.map(lambda x, c: x[1].UnInhibit(c), clients, cookies))
                assert [read() for _ in clients][-1] == []
        with open(f"/proc/{proc.pid}/smaps_rollup") as stats:
            print(next(line.strip() for line in stats if line.startswith("Pss:")))
    finally:
        proc.stdin.close()
        assert proc.wait(timeout=3) == 0
