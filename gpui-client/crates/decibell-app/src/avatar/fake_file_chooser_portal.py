"""A stand-in for xdg-desktop-portal's FileChooser, for the avatar-file-chooser self-test only.

It owns `org.freedesktop.portal.Desktop` on a *private* session bus the test made (never the
desktop's), answers `org.freedesktop.portal.FileChooser.OpenFile` as the desktop's dialog would
after a choice, and prints every call (the title, the filters and the current filter it was given)
as one line. No window opens; nothing of the desktop is read.

    python3 -I fake_file_chooser_portal.py --bus <address> --answers <file>

<file> holds one answer per line, used in turn: `cancel` (what a dismissed dialog answers: code 1)
or the absolute path of the file "chosen". Past the last line the last answer repeats.
"""

import argparse
import sys
import urllib.parse

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

FILE_CHOOSER = "org.freedesktop.portal.FileChooser"
REQUEST = "org.freedesktop.portal.Request"
PROPS = "org.freedesktop.DBus.Properties"


def say(*words):
    print("PORTAL", *words, flush=True)


class Request(dbus.service.Object):
    @dbus.service.signal(REQUEST, signature="ua{sv}")
    def Response(self, code, results):
        pass

    @dbus.service.method(REQUEST)
    def Close(self):
        self.remove_from_connection()


def describe_filters(filters):
    out = []
    for name, rules in filters:
        kinds = [("mime " if int(kind) == 1 else "glob ") + str(value) for kind, value in rules]
        out.append(f"{name}=[{', '.join(kinds)}]")
    return "; ".join(out)


class Portal(dbus.service.Object):
    def __init__(self, bus, answers):
        super().__init__(bus, "/org/freedesktop/portal/desktop")
        self.bus = bus
        self.answers = answers
        self.calls = 0

    @dbus.service.method(PROPS, in_signature="ss", out_signature="v")
    def Get(self, interface, name):
        if interface == FILE_CHOOSER and name == "version":
            return dbus.UInt32(4)
        raise dbus.exceptions.DBusException("no such property", name="org.freedesktop.DBus.Error.UnknownProperty")

    @dbus.service.method(PROPS, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        if interface == FILE_CHOOSER:
            return {"version": dbus.UInt32(4)}
        return {}

    @dbus.service.method(FILE_CHOOSER, in_signature="ssa{sv}", out_signature="o", sender_keyword="sender")
    def OpenFile(self, parent_window, title, options, sender=None):
        token = str(options.get("handle_token", f"t{self.calls}"))
        path = f"/org/freedesktop/portal/desktop/request/{sender[1:].replace('.', '_')}/{token}"
        request = Request(self.bus, path)
        answer = self.answers[min(self.calls, len(self.answers) - 1)]
        self.calls += 1
        filters = describe_filters(options.get("filters", []))
        current = options.get("current_filter")
        current = current[0] if current else ""
        say(
            "open-file",
            f"title={title!s}",
            f"modal={bool(options.get('modal', True))}",
            f"multiple={bool(options.get('multiple', False))}",
            f"directory={bool(options.get('directory', False))}",
            f"current={current!s}",
            f"filters={filters}",
            f"answer={answer}",
        )

        def respond():
            if answer == "cancel":
                request.Response(dbus.UInt32(1), dbus.Dictionary({}, signature="sv"))
            else:
                uri = "file://" + urllib.parse.quote(answer)
                request.Response(
                    dbus.UInt32(0),
                    dbus.Dictionary({"uris": dbus.Array([uri], signature="s")}, signature="sv"),
                )
            return False

        # Answer after the call has returned (ashpd listens on the request before calling).
        GLib.timeout_add(150, respond)
        return dbus.ObjectPath(path)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--bus", required=True)
    parser.add_argument("--answers", required=True)
    args = parser.parse_args()
    with open(args.answers) as f:
        answers = [line.strip() for line in f if line.strip()]
    if not answers:
        sys.exit("no answers")
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.bus.BusConnection(args.bus)
    name = dbus.service.BusName("org.freedesktop.portal.Desktop", bus)
    Portal(bus, answers)
    say("ready")
    GLib.MainLoop().run()
    del name


if __name__ == "__main__":
    main()
