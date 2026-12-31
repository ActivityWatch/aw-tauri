#!/usr/bin/env python3
"""Exercise the real Linux WebKit download callback with synthetic exports.

From the checkout, build with the test dashboard, then run in an isolated HOME:

    AW_WEBUI_DIR="$PWD/tests/fixtures/export-smoke" cargo build --manifest-path src-tauri/Cargo.toml
    python3 tests/export-cleanup-linux.py src-tauri/target/debug/aw-tauri

Requires dbus-run-session, Xvfb and xdotool. No installed ActivityWatch data,
watchers or login entries are used. The output directory is retained for inspection.
"""

import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time


def run(binary, root):
    home = root / "home"
    config = home / ".config/activitywatch/aw-tauri"
    config.mkdir(parents=True)
    (config / "config.toml").write_text(
        "discovery_paths = []\n[autostart]\nenabled = false\n"
        "minimized = true\nmodules = []\n[updates]\ncheck = false\n"
    )
    runtime = home / "runtime"
    runtime.mkdir(mode=0o700)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    keep = (
        "PATH",
        "DISPLAY",
        "XAUTHORITY",
        "DBUS_SESSION_BUS_ADDRESS",
        "LANG",
        "LC_ALL",
        "LD_LIBRARY_PATH",
    )
    env = {key: os.environ[key] for key in keep if key in os.environ}
    env.update(
        HOME=str(home),
        XDG_CONFIG_HOME=str(home / ".config"),
        XDG_DATA_HOME=str(home / ".local/share"),
        XDG_CACHE_HOME=str(home / ".cache"),
        XDG_RUNTIME_DIR=str(runtime),
        GDK_BACKEND="x11",
        AW_DISABLE_AUTO_UPDATE="1",
    )
    with (root / "app.log").open("w") as log:
        app = subprocess.Popen(
            [str(binary), "--profile", "default", "--port", str(port)],
            env=env,
            stdout=log,
            stderr=subprocess.STDOUT,
        )
        try:

            def dialog(title):
                deadline = time.monotonic() + 30
                while time.monotonic() < deadline:
                    found = subprocess.run(
                        ["xdotool", "search", "--name", title],
                        capture_output=True,
                        text=True,
                    ).stdout.splitlines()
                    if found:
                        return found[0]
                    if app.poll() is not None:
                        raise RuntimeError(f"App exited; see {root / 'app.log'}")
                    time.sleep(0.15)
                raise RuntimeError(f"Missing dialog {title}; see {root / 'app.log'}")

            failed = dialog("^Export failed$")
            assert not list((home / "Downloads").glob("*")), (
                "Empty export was left behind"
            )
            subprocess.run(["xdotool", "key", "--window", failed, "Return"], check=True)
            saved = dialog("^Export saved$")
            files = list((home / "Downloads").glob("*"))
            assert len(files) == 1, files
            assert json.loads(files[0].read_text()) == {"buckets": {}}
            subprocess.run(["xdotool", "key", "--window", saved, "Return"], check=True)
            print("PASS: empty export removed, next export saved in the same window")
        finally:
            app.terminate()
            try:
                app.wait(timeout=10)
            except subprocess.TimeoutExpired:
                app.kill()
                app.wait()


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--inside":
        root = Path(tempfile.mkdtemp(prefix="aw-export-cleanup-"))
        print(f"Evidence directory: {root}", flush=True)
        run(Path(sys.argv[2]), root)
    elif len(sys.argv) == 2:
        binary = Path(sys.argv[1]).resolve(strict=True)
        raise SystemExit(
            subprocess.call(
                [
                    "dbus-run-session",
                    "--",
                    "xvfb-run",
                    "-a",
                    sys.executable,
                    str(Path(__file__).resolve()),
                    "--inside",
                    str(binary),
                ]
            )
        )
    else:
        raise SystemExit("Usage: export-cleanup-linux.py /path/to/aw-tauri")
