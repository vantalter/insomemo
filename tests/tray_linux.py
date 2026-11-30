#!/usr/bin/env python3
"""Exercise late/restarted tray hosts and Cinnamon's PNG + SNI pixel paths.
Run: dbus-run-session -- xvfb-run -a python3 tests/tray_linux.py BINARY
Requires python3-gi and gir1.2-gdkpixbuf-2.0, only for this test.
"""
import ctypes
import json
import os
import shlex
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import gi

gi.require_version("GdkPixbuf", "2.0")
from gi.repository import Gio, GLib, GdkPixbuf

WATCHER = "org.kde.StatusNotifierWatcher"
ITEM = "org.kde.StatusNotifierItem"
PROPS = "org.freedesktop.DBus.Properties"
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
registrations = []
notifications = []


def registered(connection, sender, path, interface, method, parameters, invocation):
    registrations.append((sender, parameters.unpack()[0]))
    invocation.return_value(None)


info = Gio.DBusNodeInfo.new_for_xml("""<node>
<interface name="org.kde.StatusNotifierWatcher">
<method name="RegisterStatusNotifierItem"><arg type="s" direction="in"/></method>
</interface></node>""")
bus.register_object("/StatusNotifierWatcher", info.interfaces[0], registered, None, None)


def notified(connection, sender, path, interface, method, parameters, invocation):
    notifications.append(parameters.unpack()[4])
    invocation.return_value(GLib.Variant("(u)", (1,)))


notify_info = Gio.DBusNodeInfo.new_for_xml("""<node>
<interface name="org.freedesktop.Notifications">
<method name="Notify">
<arg type="s" direction="in"/><arg type="u" direction="in"/>
<arg type="s" direction="in"/><arg type="s" direction="in"/>
<arg type="s" direction="in"/><arg type="as" direction="in"/>
<arg type="a{sv}" direction="in"/><arg type="i" direction="in"/>
<arg type="u" direction="out"/>
</method></interface></node>""")
bus.register_object("/org/freedesktop/Notifications", notify_info.interfaces[0], notified, None, None)


def call(destination, path, interface, method, parameters=None):
    return bus.call_sync(destination, path, interface, method, parameters, None,
                         Gio.DBusCallFlags.NONE, 3000, None).unpack()


def own(method):
    signature, args = ("(su)", (WATCHER, 0)) if method == "RequestName" else ("(s)", (WATCHER,))
    result = call("org.freedesktop.DBus", "/org/freedesktop/DBus",
                  "org.freedesktop.DBus", method, GLib.Variant(signature, args))
    assert result == (1,), result


def wait_for(predicate, process):
    deadline = time.monotonic() + 5
    while not predicate():
        assert process.poll() is None, "daemon exited"
        assert time.monotonic() < deadline, "timed out waiting for tray update"
        GLib.MainContext.default().iteration(False)
        time.sleep(.01)


def pixels(properties):
    path = Path(properties["IconName"])
    assert path.is_absolute() and path.suffix == ".png", path
    image = GdkPixbuf.Pixbuf.new_from_file(str(path))
    width, height, wire = properties["IconPixmap"][0]
    assert (width, height) == (image.get_width(), image.get_height())
    assert len(wire) == width * height * 4
    rgba = image.get_pixels()
    stride = image.get_rowstride()
    for y in range(height):
        for x in range(width):
            i, j = y * stride + x * 4, (y * width + x) * 4
            r, g, b, a = rgba[i:i + 4]
            assert tuple(wire[j:j + 4]) == (a, r, g, b), "incorrect SNI ARGB byte order"
    alpha = wire[::4]
    assert min(alpha) == 0 and max(alpha) == 255, "invisible or opaque rectangular icon"
    return bytes(wire)


with tempfile.TemporaryDirectory(prefix="insomemo-tray-") as directory:
    root = Path(__file__).resolve().parent.parent
    data = (root / "assets/TrayTemplate.png").read_bytes()
    Path(directory, "tray_icon.h").write_text(
        "static const unsigned char tray_icon[] = {" + ",".join(map(str, data)) + "};\n")
    flags = subprocess.check_output([
        "pkg-config", "--cflags", "--libs", "gio-unix-2.0", "x11",
        "json-glib-1.0", "xkbcommon", "gdk-pixbuf-2.0"], text=True)
    executable = str(Path(directory, "icon-tests"))
    subprocess.run(["cc", "-std=c11", "-Wall", "-Wextra", "-Werror",
                    str(root / "tests/linux_icons.c"), str(root / "native/linux_icon.c"),
                    "-I" + directory, "-o", executable, *shlex.split(flags)], check=True)
    subprocess.run([executable, directory], check=True)
    installed = subprocess.check_output([sys.argv[1], "--version"], text=True).strip().split()[-1]
    # A release candidate such as 0.3.0-rc.1 is up to date with any older
    # final release; Insomemo ignores pre-release tags when checking.
    base, _, candidate = installed.partition("-")
    major, minor, patch = map(int, base.split("."))
    current = "v0.0.0" if candidate else f"v{installed}"
    newer = f"v{major}.{minor}.{patch + 1}"
    fake_curl = Path(directory, "curl")
    fake_curl.write_text("#!/usr/bin/python3\nimport json\nfrom pathlib import Path\n"
                         "marker = Path(" + repr(str(Path(directory, "checked"))) + ")\n"
                         f"version = {newer!r} if marker.exists() else {current!r}\n"
                         "marker.touch()\n"
                         "print(json.dumps({'tag_name': version, 'prerelease': False}))\n")
    fake_curl.chmod(0o755)
    env = os.environ.copy()
    env["PATH"] = directory + os.pathsep + env["PATH"]
    for key in ("WAYLAND_DISPLAY", "SWAYSOCK", "HYPRLAND_INSTANCE_SIGNATURE"):
        env.pop(key, None)
    env.update(XDG_SESSION_TYPE="x11", XDG_CURRENT_DESKTOP="X-Cinnamon",
               XDG_RUNTIME_DIR=directory)
    process = subprocess.Popen([sys.argv[1], "--state-dir", directory + "/state"], env=env)
    try:
        # Start the daemon before a tray host exists, as at desktop login.
        wait_for(lambda: Path(directory, "insomemo/icons/insomemo-symbolic.svg").exists(), process)
        own("RequestName")
        assert call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                    "RequestName", GLib.Variant("(su)", ("org.freedesktop.Notifications", 0))) == (1,)
        wait_for(lambda: len(registrations) == 1, process)
        owner, path = registrations[0]
        assert path == "/StatusNotifierItem", path

        def properties():
            return call(owner, path, PROPS, "GetAll", GLib.Variant("(s)", (ITEM,)))[0]

        initial = properties()
        assert initial["Status"] == "Active"
        normal = pixels(initial)
        def menu():
            return str(call(owner, "/MenuBar", "com.canonical.dbusmenu", "GetLayout",
                            GLib.Variant("(iias)", (0, -1, []))))

        def click(item):
            call(owner, "/MenuBar", "com.canonical.dbusmenu", "Event",
                 GLib.Variant("(isvu)", (item, "clicked", GLib.Variant("i", 0), 0)))

        def action_items(parent):
            reply = bus.call_sync(owner, "/MenuBar", "com.canonical.dbusmenu", "GetLayout",
                                  GLib.Variant("(iias)", (parent, -1, [])), None,
                                  Gio.DBusCallFlags.NONE, 3000, None)
            children = reply.get_child_value(1).get_child_value(2)
            return [children.get_child_value(i).get_variant().unpack()
                    for i in range(children.n_children())]

        def layout_action_ids():
            return [item[0] for item in action_items(3)]

        assert "Check for Updates" in menu()
        assert "Automatically Check for Updates" in menu()
        assert "Report a Problem" in menu()
        assert menu().count("separator") == 3
        click(12)
        wait_for(lambda: any("Insomemo is up to date" in n for n in notifications), process)
        assert "Insomemo is up to date" not in menu()
        assert "Checking for updates" not in menu()
        click(12)
        wait_for(lambda: f"Version {newer} available" in menu(), process)
        wait_for(lambda: any(f"Version {newer} is available" in n for n in notifications), process)
        # Without a notification service, as on a bare Sway session, an "up to
        # date" result has no other place to show, so the menu keeps it.
        assert call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                    "ReleaseName", GLib.Variant("(s)", ("org.freedesktop.Notifications",))) == (1,)
        notifications.clear()
        Path(directory, "checked").unlink()  # the next fake check reports no newer version
        click(12)
        wait_for(lambda: "Insomemo is up to date." in menu(), process)
        assert not notifications
        click(12)  # a new check removes the old result
        wait_for(lambda: "Insomemo is up to date." not in menu(), process)
        assert call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
                    "RequestName", GLib.Variant("(su)", ("org.freedesktop.Notifications", 0))) == (1,)
        click(13)
        state_file = Path(directory, "state/state.json")
        wait_for(lambda: state_file.exists() and
                 json.loads(state_file.read_text()).get("auto_check_updates") is True, process)

        # Exercise an actual X11 focus change while holding a menu action from
        # the previous window. It must not pin the newly focused application.
        x11 = ctypes.CDLL("libX11.so.6")
        display_type, window_type = ctypes.c_void_p, ctypes.c_ulong
        signatures = {
            "XOpenDisplay": ([ctypes.c_char_p], display_type),
            "XDefaultRootWindow": ([display_type], window_type),
            "XCreateSimpleWindow": ([display_type, window_type, ctypes.c_int, ctypes.c_int,
                                     ctypes.c_uint, ctypes.c_uint, ctypes.c_uint,
                                     ctypes.c_ulong, ctypes.c_ulong], window_type),
            "XInternAtom": ([display_type, ctypes.c_char_p, ctypes.c_int], ctypes.c_ulong),
            "XChangeProperty": ([display_type, window_type, ctypes.c_ulong, ctypes.c_ulong,
                                 ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_int], ctypes.c_int),
            "XFlush": ([display_type], ctypes.c_int),
            "XCloseDisplay": ([display_type], ctypes.c_int),
        }
        for name, (arguments, result) in signatures.items():
            getattr(x11, name).argtypes = arguments
            getattr(x11, name).restype = result
        display = x11.XOpenDisplay(None)
        assert display
        try:
            root_window = x11.XDefaultRootWindow(display)
            def focus_app(name):
                window = x11.XCreateSimpleWindow(display, root_window, 0, 0, 10, 10, 0, 0, 0)
                wm_class = name.encode() + b"\0" + name.encode() + b"\0"
                x11.XChangeProperty(display, window, x11.XInternAtom(display, b"WM_CLASS", 0),
                                    31, 8, 0, wm_class, len(wm_class))
                active = window_type(window)
                x11.XChangeProperty(display, root_window,
                                    x11.XInternAtom(display, b"_NET_ACTIVE_WINDOW", 0),
                                    33, 32, 0, ctypes.byref(active), 1)
                x11.XFlush(display)
                wait_for(lambda: f"This App ({name})" in menu(), process)

            focus_app("first-test-app")
            stale = next(item[0] for item in action_items(7)
                         if "This App" in item[1]["label"])
            focus_app("second-test-app")
            click(stale)
            app_action = next(item for item in action_items(7) if "This App" in item[1]["label"])
            assert app_action[1]["toggle-state"] == 0, "stale click pinned the new app"
            click(app_action[0])
            app_action = next(item for item in action_items(7) if "This App" in item[1]["label"])
            assert app_action[1]["toggle-state"] == 1, "current click did not pin the app"
            click(app_action[0])
        finally:
            x11.XCloseDisplay(display)

        old_layout_ids = layout_action_ids()
        assert old_layout_ids
        click(2)
        assert set(old_layout_ids).isdisjoint(layout_action_ids())
        paused = properties()
        assert paused["Title"] == "Insomemo (Paused)"
        assert pixels(paused) != normal, "pause did not change the fallback icon"
        own("ReleaseName")
        # Both ownership changes must reach the daemon, even if queued together.
        own("RequestName")
        wait_for(lambda: len(registrations) == 2, process)
        assert registrations[1] == registrations[0]
        assert pixels(properties()) == pixels(paused)
        print("PASS: tray pixels, manual result feedback, saved automatic preference, stale context clicks, pause and host restart")
    finally:
        process.terminate()
        process.wait(timeout=5)
