"""Exercise an extracted Linux bundle in a disposable X11 and D-Bus session."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import dbus
from Xlib import X, display, protocol


def wait_for(read, name, child):
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline and child.poll() is None:
        value = read()
        if value:
            return value
        time.sleep(0.25)
    raise RuntimeError(f"Could not find {name}. Client exit status {child.poll()}")


def control(bus, name):
    pending = [("org.a11y.atspi.Registry", "/org/a11y/atspi/accessible/root")]
    seen = set()
    while pending:
        destination, path = pending.pop()
        if (destination, path) in seen:
            continue
        seen.add((destination, path))
        item = bus.get_object(destination, path, introspect=False)
        try:
            label = item.Get("org.a11y.atspi.Accessible", "Name",
                             dbus_interface="org.freedesktop.DBus.Properties")
            if label == name:
                return item
            pending.extend(item.GetChildren(dbus_interface="org.a11y.atspi.Accessible"))
        except dbus.DBusException:
            continue


def run(executable, profile):
    x11 = display.Display()
    session = dbus.SessionBus()
    accessibility = session.get_object("org.a11y.Bus", "/org/a11y/bus")
    accessibility.Set("org.a11y.Status", "IsEnabled", dbus.Boolean(True),
                      dbus_interface="org.freedesktop.DBus.Properties")
    bus = dbus.bus.BusConnection(accessibility.GetAddress(dbus_interface="org.a11y.Bus"))
    env = dict(os.environ, T3_NATIVE_PROFILE_DIR=profile, PATH="/usr/bin:/bin", XDG_SESSION_TYPE="x11")
    for key in ("WAYLAND_DISPLAY", "T3_NATIVE_SESSION_TOKEN", "T3_NATIVE_SERVER_URL"):
        env.pop(key, None)
    with subprocess.Popen([executable, "--local"], cwd=executable.parent, env=env) as child:
        try:
            def mapped_window():
                for window in x11.screen().root.query_tree().children:
                    if window.get_wm_name() == "T3 Code" and window.get_attributes().map_state == X.IsViewable:
                        return window
            window = wait_for(mapped_window, "the mapped T3 Code window", child)
            def button(name):
                return wait_for(lambda: control(bus, name), name, child)
            def click(name):
                assert button(name).DoAction(0, dbus_interface="org.a11y.atspi.Action")
            click("Add project")
            button("Folder on the connected server")
            click("Cancel")
            click("Settings")
            button("Appearance on this device")
            click("Back to workspace")
            button("Add project")
            event = protocol.event.ClientMessage(
                window=window, client_type=x11.intern_atom("WM_PROTOCOLS"),
                data=(32, [x11.intern_atom("WM_DELETE_WINDOW"), X.CurrentTime, 0, 0, 0]),
            )
            window.send_event(event)
            x11.flush()
            assert child.wait(timeout=25) == 0
        finally:
            if child.poll() is None:
                child.terminate()
                child.wait(timeout=15)
            x11.close()


if __name__ == "__main__":
    if len(sys.argv) != 2 or not os.environ.get("DBUS_SESSION_BUS_ADDRESS") or not os.environ.get("DISPLAY"):
        sys.exit("Usage: xvfb-run -a dbus-run-session -- python3 native-window-smoke-linux.py <executable>")
    with tempfile.TemporaryDirectory(prefix="t3-native-linux-ui-") as profile:
        run(Path(sys.argv[1]).resolve(strict=True), profile)
    print("PASS Linux local startup, accessible Settings navigation and clean window close")
