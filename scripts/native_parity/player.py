"""One synthetic track, one private MPRIS bus name, no media or audio backend."""
import os
from pathlib import Path
import sys

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

ROOT = "org.mpris.MediaPlayer2"
PLAYER = ROOT + ".Player"
PROPS = "org.freedesktop.DBus.Properties"
SERVICE = ROOT + ".turntable"


class Turntable(dbus.service.Object):
    playing = True

    @dbus.service.method(PROPS, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        if interface == ROOT:
            return {"Identity": "Turntable", "DesktopEntry": "multimedia-player"}
        if interface != PLAYER:
            return {}
        return {"PlaybackStatus": "Playing" if self.playing else "Paused",
                "Position": dbus.Int64(84_000_000), "CanPlay": True, "CanPause": True,
                "CanGoNext": True, "CanGoPrevious": True, "CanControl": True,
                "Metadata": dbus.Dictionary({
                     "xesam:title": self.title, "xesam:artist": dbus.Array(["Luna Vale"], signature="s"),
                    "xesam:album": "After Hours", "mpris:length": dbus.Int64(222_000_000),
                    "mpris:trackid": dbus.ObjectPath("/turntable/night_transit"), "mpris:artUrl": self.cover,
                }, signature="sv")}

    @dbus.service.method(PROPS, in_signature="ss", out_signature="v")
    def Get(self, interface, key):
        return self.GetAll(interface)[key]

    @dbus.service.signal(PROPS, signature="sa{sv}as")
    def PropertiesChanged(self, interface, values, invalid):
        pass

    @dbus.service.method(PLAYER)
    def PlayPause(self):
        self.playing = not self.playing
        status = "Playing" if self.playing else "Paused"
        print(status, flush=True)
        self.PropertiesChanged(PLAYER, {"PlaybackStatus": status}, [])

    @dbus.service.method(PLAYER)
    def Next(self):
        print("Next", flush=True)

    @dbus.service.method(PLAYER)
    def Previous(self):
        print("Previous", flush=True)


def private_bus(expected_bus_pid):
    DBusGMainLoop(set_as_default=True)
    bus = dbus.bus.BusConnection(os.environ["DBUS_SESSION_BUS_ADDRESS"])
    daemon = "org.freedesktop.DBus"
    if int(bus.call_blocking(daemon, "/org/freedesktop/DBus", daemon, "GetConnectionUnixProcessID",
                             "s", (daemon,))) != int(expected_bus_pid):
        sys.exit("unexpected session bus")
    return bus


if __name__ == "__main__":
    cover, expected_bus_pid = sys.argv[1:]
    bus = private_bus(expected_bus_pid)
    name = dbus.service.BusName(SERVICE, bus=bus, do_not_queue=True)
    player = Turntable(name, "/org/mpris/MediaPlayer2")
    player.cover = Path(cover).resolve(strict=True).as_uri() if cover else ""
    player.title = os.getenv("MITHSHELL_TEST_TRACK_TITLE", "Night Transit")
    GLib.MainLoop().run()
