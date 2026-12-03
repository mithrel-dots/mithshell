"""Private CONNECT proxy and HTTPS origin for the desktop screenshot fixture."""
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler
import json
import os
from pathlib import Path
import random
import socketserver
import ssl
import subprocess
import sys
import threading
import time
from urllib.parse import parse_qs, urlsplit


LOGIN = "alder-studio"
CITY = "Portland"
TOKEN = "fixture-only"
PREFIX = f"/users/{LOGIN}"
HOSTS = {"geocoding-api.open-meteo.com", "api.open-meteo.com", "api.github.com", "lrclib.net"}
LYRICS = {
    ("Night Transit", "222"): """[00:04.25] Rain taps on the window
[00:09.10] All the streets turn silver
[00:18.00] Copper birds are waking
[00:35.00] Morning folds the shadows
[01:17.00] Lanterns mark the crossing
[01:20.00] Signals cross the river
[01:27.00] Paper boats drift slowly
[01:34.00] Evening fills the valley
[01:39.00] Until the road turns blue""",
    ("Glass Harbour", "189"): """[00:00.00] Steam above the water
[00:05.00] The harbor wakes in amber
[00:12.00] A bell rings in the fog""",
    ("Delayed Signal", "177"): "[00:00] Blue lights fade in sunlight",
}


def responses(now):
    today = now.date()
    commits = [
        ("alder/field-notes", "Add offline trail notes", timedelta(minutes=24)),
        ("alder/trail-map", "Label the north trailhead", timedelta(hours=3)),
        ("alder/waypoint", "Improve waypoint import", timedelta(days=1)),
    ]
    rng = random.Random(26)
    weeks = [
        {"contributionDays": [
            {"weekday": day, "contributionCount": rng.choice([0, 0, 0, 1, 2, 4, 8, 12])}
            for day in days
        ]}
        for days in ([3, 4, 5, 6], *[range(7)] * 51, [0, 1, 2])
    ]
    calendar = {
        "weeks": weeks,
        "totalContributions": sum(day["contributionCount"]
                                  for week in weeks for day in week["contributionDays"]),
    }
    return {
        ("GET", "geocoding-api.open-meteo.com", "/v1/search"): {
            "results": [{"name": CITY, "country": "United States",
                         "latitude": 45.52, "longitude": -122.68}],
        },
        ("GET", "api.open-meteo.com", "/v1/forecast"): {
            "current": {"temperature_2m": 14.2, "weather_code": 2},
            "daily": {
                "time": [(today + timedelta(days=day)).isoformat() for day in range(7)],
                "weather_code": [2, 61, 45, 0, 3, 80, 2],
                "temperature_2m_max": [16, 13, 14, 17, 15, 13, 16],
                "temperature_2m_min": [8, 7, 5, 6, 8, 7, 6],
            },
        },
        ("GET", "api.github.com", PREFIX): {
            "login": LOGIN, "public_repos": 28, "followers": 134,
        },
        ("GET", "api.github.com", "/search/commits"): {
            "items": [
                {"repository": {"full_name": repo, "private": False},
                 "commit": {"message": subject + "\n\nFixture commit body",
                            "committer": {"date": (now - age).astimezone(timezone.utc).isoformat()}}}
                for repo, subject, age in commits
            ],
        },
        ("POST", "api.github.com", "/graphql"): {
            "data": {"user": {"contributionsCollection": {"contributionCalendar": calendar}}},
        },
    }


class Origin(BaseHTTPRequestHandler):
    def __init__(self, connection, address, server, host):
        self.host = host
        super().__init__(connection, address, server)

    def serve(self):
        target = urlsplit(self.path)
        if self.host == "lrclib.net":
            self.serve_lyrics(target)
            return
        key = (self.command, self.host, target.path)
        data = self.server.responses.get(key)
        if data is None or self.headers.get("Host") != self.host:
            self.send_error(404)
            return
        if target.path == "/v1/search" and parse_qs(target.query).get("name") != [CITY]:
            self.send_error(400)
            return
        if target.path == "/search/commits" and (
                self.headers.get("Authorization") is not None
                or parse_qs(target.query) != {
                    "q": [f"author:{LOGIN} is:public"],
                    "sort": ["committer-date"], "order": ["desc"], "per_page": ["10"],
                }):
            self.send_error(400)
            return
        if self.command == "POST":
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if (self.headers.get("Authorization") != f"Bearer {TOKEN}"
                    or body.get("variables") != {"login": LOGIN}
                    or "contributionCalendar" not in body.get("query", "")):
                self.send_error(400)
                return
        self.send_json(200, data)
        with self.server.receipts.open("a") as log:
            print(self.host, target.path, file=log)

    def serve_lyrics(self, target):
        query = parse_qs(target.query)
        title, artist, duration = (query.get(key, [""])[0] for key in
                                   ("track_name", "artist_name", "duration"))
        status = 400
        data = {}
        if (self.command == "GET" and target.path == "/api/get"
                and self.headers.get("Host") == self.host
                and query.get("album_name") in (["After Hours"], None)):
            lrc = LYRICS.get((title, duration)) if artist == "Luna Vale" else None
            if title == "Glass Harbour" and "album_name" in query:
                lrc = None  # The fixture has this recording on another release.
            status = 200 if lrc else 404
            if lrc:
                # The rounded MPRIS duration is sent in the URL, while the
                # database can still report fractional seconds.
                data = {"trackName": title, "artistName": artist,
                        "duration": float(duration) + 0.4, "instrumental": False,
                        "plainLyrics": None, "syncedLyrics": lrc}
        with self.server.receipts.with_name("lyrics-receipts").open("a") as log:
            print(status, title, artist, duration, sep="\t", file=log)
        if title == "Delayed Signal":
            time.sleep(1.5)
        self.send_json(status, data)

    def send_json(self, status, data):
        payload = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    do_GET = do_POST = serve

    def log_message(self, _format, *_args):
        pass


class Proxy(socketserver.StreamRequestHandler):
    def handle(self):
        self.connection.settimeout(8)
        line = self.rfile.readline(4096).split()
        allowed = {f"{host}:443".encode(): host for host in HOSTS}
        if len(line) != 3 or line[0] != b"CONNECT" or line[1] not in allowed:
            self.wfile.write(b"HTTP/1.1 403 Forbidden\r\n\r\n")
            return
        while self.rfile.readline(4096) not in (b"\r\n", b""):
            pass
        self.wfile.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        with self.server.tls.wrap_socket(self.connection, server_side=True) as tls:
            Origin(tls, self.client_address, self.server, allowed[line[1]])


if __name__ == "__main__":
    # The proxy and daemon share an otherwise disconnected network namespace.
    # This server terminates CONNECT itself and never opens an upstream socket.
    fixture = Path("/fixture")
    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Proxy) as server:
        server.daemon_threads = True
        server.tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        server.tls.load_cert_chain(fixture / "server.pem", fixture / "server.key")
        server.receipts = fixture / "https-receipts"
        server.responses = responses(datetime.now().astimezone())
        threading.Thread(target=server.serve_forever, daemon=True).start()
        proxy = f"http://127.0.0.1:{server.server_address[1]}"
        # The sandbox reaper also owns the daemon if the fixture runner exits.
        os.environ.update(HTTPS_PROXY=proxy, MITHSHELL_GITHUB_TOKEN=TOKEN)
        sys.exit(subprocess.run(sys.argv[1:]).returncode)
