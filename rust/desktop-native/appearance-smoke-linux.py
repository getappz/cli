"""Check native Light and Dark pixels and sidebar text through a disposable X11 session."""

from collections import Counter
from importlib.util import module_from_spec, spec_from_file_location
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import time
import zlib

import dbus
from Xlib import X, display, protocol

smoke_spec = spec_from_file_location("native_window_smoke", Path(__file__).with_name("native-window-smoke-linux.py"))
smoke = module_from_spec(smoke_spec)
smoke_spec.loader.exec_module(smoke)


def luminance(rgb):
    def linear(channel):
        value = channel / 255
        return value / 12.92 if value <= 0.04045 else ((value + 0.055) / 1.055) ** 2.4
    return sum(linear(c) * w for c, w in zip(rgb, (0.2126, 0.7152, 0.0722)))


def colors(window, x, y, w, h):
    image = window.get_image(x, y, w, h, X.ZPixmap, 0xFFFFFFFF)
    if len(image.data) != w * h * 4:
        raise RuntimeError("Pixel checks require a 24-bit TrueColor Xvfb display with 32-bit storage")
    return Counter(zip(image.data[2::4], image.data[1::4], image.data[0::4]))


def capture(window, directory, name):
    if directory is None:
        return
    directory.mkdir(parents=True, exist_ok=True)
    geometry = window.get_geometry()
    w, h = geometry.width, geometry.height
    pixels = window.get_image(0, 0, w, h, X.ZPixmap, 0xFFFFFFFF).data
    scanlines = []
    for y in range(h):
        row = pixels[y * w * 4:(y + 1) * w * 4]
        rgb = bytearray(w * 3)
        rgb[::3], rgb[1::3], rgb[2::3] = row[2::4], row[1::4], row[::4]
        scanlines.append(b"\0" + rgb)

    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))

    (directory / (name + ".png")).write_bytes(
        b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">2I5B", w, h, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(b"".join(scanlines))) + chunk(b"IEND", b""))


def run(executable, profile, output):
    x11 = display.Display()
    session = dbus.SessionBus()
    access = session.get_object("org.a11y.Bus", "/org/a11y/bus")
    access.Set("org.a11y.Status", "IsEnabled", dbus.Boolean(True), dbus_interface="org.freedesktop.DBus.Properties")
    bus = dbus.bus.BusConnection(access.GetAddress(dbus_interface="org.a11y.Bus"))
    env = dict(os.environ, T3_NATIVE_PROFILE_DIR=profile, PATH="/usr/bin:/bin", XDG_SESSION_TYPE="x11")
    for key in ("WAYLAND_DISPLAY", "T3_NATIVE_SESSION_TOKEN", "T3_NATIVE_SERVER_URL"):
        env.pop(key, None)
    with subprocess.Popen([executable, "--local"], cwd=executable.parent, env=env) as child:
        try:
            def window_if_ready():
                return next((w for w in x11.screen().root.query_tree().children if
                             w.get_wm_name() == "T3 Code" and w.get_attributes().map_state == X.IsViewable), None)

            def find(name):
                return smoke.wait_for(lambda: smoke.control(bus, name), name, child)

            def click(name):
                assert find(name).DoAction(0, dbus_interface="org.a11y.atspi.Action"), name

            window = smoke.wait_for(window_if_ready, "T3 Code", child)
            find("Add project")
            click("Settings")
            for mode in ("Light", "Dark"):
                click("Appearance")
                find("Color scheme")
                click(mode)
                # The backend preview, popup and navigation repaint on the next pass.
                time.sleep(0.7)
                geom = window.get_geometry()
                counts = colors(window, 0, 0, geom.width, geom.height)
                light_fraction = sum(n for rgb, n in counts.items() if luminance(rgb) > 0.40) / counts.total()
                print(f"{mode} light pixels across the full window: {light_fraction:.1%}", flush=True)
                capture(window, output, "settings-" + mode.lower())
                assert light_fraction > 0.70 if mode == "Light" else light_fraction < 0.30
                nav = find("Providers")
                x, y, w, h = nav.GetExtents(dbus.UInt32(1), dbus_interface="org.a11y.atspi.Component")
                # Ignore the widget border and any leading icon in the navigation row.
                row = colors(window, x + 32, y + h // 4, min(w - 36, 70), max(1, h // 2))
                bg = row.most_common(1)[0][0]
                bg_luma = luminance(bg)
                def contrast(rgb):
                    ink = luminance(rgb)
                    return (max(ink, bg_luma) + 0.05) / (min(ink, bg_luma) + 0.05)
                ink_pixels = sum(n for rgb, n in row.items() if contrast(rgb) >= 4.5)
                print(f"{mode} Providers row background {bg}, {ink_pixels} pixels with at least 4.5:1 contrast", flush=True)
                assert ink_pixels >= 16, "Sidebar label has insufficient contrast"
                click("Close settings")
                find("Add project")
                time.sleep(0.5)
                capture(window, output, "workspace-" + mode.lower())
                counts = colors(window, 0, 0, geom.width, geom.height)
                light_fraction = sum(n for rgb, n in counts.items() if luminance(rgb) > 0.40) / counts.total()
                assert light_fraction > 0.70 if mode == "Light" else light_fraction < 0.30
                canvas, sidebar = ((252, 250) if mode == "Light" else (10, 0))
                canvas_fraction = counts[(canvas,) * 3] / counts.total()
                sidebar_fraction = counts[(sidebar,) * 3] / counts.total()
                print(f"{mode} workspace canvas #{canvas:02x}{canvas:02x}{canvas:02x} {canvas_fraction:.1%}, "
                      f"sidebar #{sidebar:02x}{sidebar:02x}{sidebar:02x} {sidebar_fraction:.1%}", flush=True)
                assert canvas_fraction > 0.40 and sidebar_fraction > 0.08, "Workspace palette differs from T3 Code"
                if mode == "Light":
                    click("Settings")
            window.send_event(protocol.event.ClientMessage(
                window=window, client_type=x11.intern_atom("WM_PROTOCOLS"),
                data=(32, [x11.intern_atom("WM_DELETE_WINDOW"), X.CurrentTime, 0, 0, 0])))
            x11.flush()
            assert child.wait(timeout=25) == 0
        finally:
            if child.poll() is None:
                child.terminate()
                child.wait(timeout=20)
            x11.close()


if __name__ == "__main__":
    if not 2 <= len(sys.argv) <= 3:
        sys.exit("Usage: xvfb-run -a dbus-run-session -- python3 appearance-smoke-linux.py executable [screenshot-directory]")
    with tempfile.TemporaryDirectory(prefix="t3-native-theme-") as profile:
        run(Path(sys.argv[1]).resolve(strict=True), profile, Path(sys.argv[2]) if len(sys.argv) == 3 else None)
    print("PASS native appearance switching, workspace surfaces and rendered sidebar contrast")
