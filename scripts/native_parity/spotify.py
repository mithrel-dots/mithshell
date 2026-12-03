"""Spotify-shaped MPRIS fixture on a checked private session bus."""
from pathlib import Path
import sys
import time

import dbus
import dbus.service
from gi.repository import GLib

from player import ROOT, PLAYER, PROPS, Turntable, private_bus

SERVICE = ROOT + ".spotify"
TRACKS = (
    ("Night Transit", ["Luna Vale", "Juno Arc"], "After Hours", 222_413_000),
    ("Glass Harbour", ["Luna Vale"], "After Hours", 189_000_000),
    ("Uncharted Signal", ["Luna Vale"], "After Hours", 115_000_000),
    ("Delayed Signal", ["Luna Vale"], "After Hours", 177_000_000),
)


class Spotify(Turntable):
    playing = False
    track = 0
    position_us = 84_000_000
    started_at = 0.0

    def position(self):
        elapsed = (time.monotonic() - self.started_at) if self.playing else 0
        return min(self.position_us + int(elapsed * 1_000_000), TRACKS[self.track][3])

    @dbus.service.method(PROPS, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        properties = super().GetAll(interface)
        if interface == ROOT:
            return {"Identity": "Spotify", "DesktopEntry": "spotify"}
        if interface != PLAYER:
            return properties
        title, artists, album, duration = TRACKS[self.track]
        track_id = f"MithshellFixture{self.track:06d}"
        properties.update(Position=dbus.Int64(self.position()), CanSeek=True, Metadata=dbus.Dictionary({
            "xesam:title": title, "xesam:artist": dbus.Array(artists, signature="s"),
            "xesam:album": album, "xesam:albumArtist": dbus.Array(artists[:1], signature="s"),
            "xesam:url": f"https://open.spotify.com/track/{track_id}",
            "mpris:length": dbus.Int64(duration),
            "mpris:trackid": dbus.ObjectPath(f"/com/spotify/track/{track_id}"),
            "mpris:artUrl": self.cover,
        }, signature="sv"))
        return properties

    @dbus.service.method(PLAYER)
    def PlayPause(self):
        self.position_us = self.position()
        self.started_at = time.monotonic()
        super().PlayPause()

    @dbus.service.method(PLAYER)
    def Play(self):
        if not self.playing:
            self.PlayPause()

    @dbus.service.method(PLAYER)
    def Pause(self):
        if self.playing:
            self.PlayPause()

    @dbus.service.signal(PLAYER, signature="x")
    def Seeked(self, position):
        pass

    @dbus.service.method(PLAYER, in_signature="ox")
    def SetPosition(self, track_id, position):
        if track_id == self.GetAll(PLAYER)["Metadata"]["mpris:trackid"]:
            self.position_us = max(0, min(position, TRACKS[self.track][3]))
            self.started_at = time.monotonic()
            self.Seeked(dbus.Int64(self.position_us))

    @dbus.service.method(PLAYER)
    def Next(self):
        self.track = (self.track + 1) % len(TRACKS)
        self.position_us = 0
        self.started_at = time.monotonic()
        self.PropertiesChanged(PLAYER, {"Metadata": self.GetAll(PLAYER)["Metadata"]}, [])


if __name__ == "__main__":
    cover, expected_bus_pid = sys.argv[1:]
    bus = private_bus(expected_bus_pid)
    name = dbus.service.BusName(SERVICE, bus=bus, do_not_queue=True)
    player = Spotify(name, "/org/mpris/MediaPlayer2")
    player.cover = Path(cover).resolve(strict=True).as_uri()
    player.title = TRACKS[0][0]
    GLib.MainLoop().run()
