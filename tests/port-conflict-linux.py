#!/usr/bin/env python3
"""Check that the real GUI explains a port conflict in a dialog before it exits.

Requires python3-dbus, python3-gi, dbus-run-session, Xvfb and xdotool. Build
aw-tauri, then run /usr/bin/python3 tests/port-conflict-linux.py /path/to/aw-tauri.
The script starts its own dbus-run-session and Xvfb; it never uses the live
session bus. The fake loopback server and isolated child HOME leave user data alone.
"""

import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

TITLE = "^ActivityWatch could not start$"
KEPT_ENV = (
    "PATH",
    "DISPLAY",
    "XAUTHORITY",
    "DBUS_SESSION_BUS_ADDRESS",
    "LANG",
    "LC_ALL",
    "LD_LIBRARY_PATH",
)


class Notifications(dbus.service.Object):
    """A working notification service, which the app must not use instead."""

    seen = []

    @dbus.service.method(
        "org.freedesktop.Notifications", in_signature="susssasa{sv}i", out_signature="u"
    )
    def Notify(self, app, replaces, icon, summary, body, actions, hints, timeout):
        self.seen.append(str(body))
        return 1


class InfoServer(BaseHTTPRequestHandler):
    """Answers like an ActivityWatch server, so the advice names aw-qt."""

    requests = []

    def do_GET(self):
        self.requests.append(self.path)
        if self.path != "/api/0/info":
            self.send_error(404)
            return
        body = json.dumps(
            {"hostname": "smoke", "version": "v0.14.0", "testing": False}
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format, *args):
        pass


def find_dialog(pid):
    result = subprocess.run(
        ["xdotool", "search", "--onlyvisible", "--pid", str(pid), "--name", TITLE],
        capture_output=True,
        text=True,
        check=False,
    )
    return result.stdout.split()[0] if result.returncode == 0 else None


def wait_for(check, seconds):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if (value := check()) is not None:
            return value
        time.sleep(0.05)
    return None


def run_app(binary, port, home):
    """Start the app, dismiss its dialog, and return (dialog, exit code, logs)."""
    env = {key: os.environ[key] for key in KEPT_ENV if key in os.environ}
    env["HOME"] = str(home)
    for key, subdir in (
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_RUNTIME_DIR", "runtime"),
    ):
        path = home / subdir
        path.mkdir(mode=0o700)
        env[key] = str(path)
    with tempfile.TemporaryFile(mode="w+") as output:
        proc = subprocess.Popen(
            [binary, "--port", str(port), "--profile", f"port-conflict-{os.getpid()}"],
            env=env,
            stdout=output,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        try:
            dialog = wait_for(
                lambda: find_dialog(proc.pid)
                or (proc.poll() is not None and "")
                or None,
                15,
            )
            if dialog:
                time.sleep(1)
                assert proc.poll() is None, "Exited before the dialog was dismissed"
                subprocess.run(
                    ["xdotool", "windowfocus", "--sync", dialog, "key", "Return"],
                    check=True,
                )
                wait_for(proc.poll, 10)
            code = proc.poll()
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
        output.seek(0)
        logs = output.read()
    for log_file in (home / "cache").rglob("aw-tauri.log"):
        logs += log_file.read_text()
    return dialog, code, logs


def main():
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    parent_bus = os.environ.get("AW_PORT_CONFLICT_PARENT_BUS")
    if parent_bus is None:
        env = dict(os.environ)
        env["AW_PORT_CONFLICT_PARENT_BUS"] = env.get("DBUS_SESSION_BUS_ADDRESS", "")
        command = ["dbus-run-session", "--", "xvfb-run", "-a", sys.executable]
        return subprocess.call(
            [*command, str(Path(__file__).resolve()), binary], env=env
        )
    assert os.environ.get("DBUS_SESSION_BUS_ADDRESS"), "No isolated session bus"
    assert os.environ["DBUS_SESSION_BUS_ADDRESS"] != parent_bus, (
        "Refusing to use the parent session bus"
    )

    dbus.mainloop.glib.threads_init()
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    name = dbus.service.BusName("org.freedesktop.Notifications", dbus.SessionBus())
    service = Notifications(name, "/org/freedesktop/Notifications")
    threading.Thread(target=GLib.MainLoop().run, daemon=True).start()

    with ThreadingHTTPServer(("127.0.0.1", 0), InfoServer) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            with tempfile.TemporaryDirectory(prefix="aw-port-conflict-") as home:
                port = server.server_port
                dialog, code, logs = run_app(binary, port, Path(home))
        finally:
            server.shutdown()
    assert dialog, ("No visible dialog", code, service.seen, logs)
    assert not service.seen, ("Notified instead of only the dialog", service.seen)
    assert code == 1, (code, logs)
    assert "/api/0/info" in InfoServer.requests, (InfoServer.requests, logs)
    # The dialog shows the text that is logged.
    for text in (str(port), "aw-qt", "startup entries"):
        assert text in logs, (text, logs)
    print("PASS: the port conflict stays in a dialog; dismissing it exits 1")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
