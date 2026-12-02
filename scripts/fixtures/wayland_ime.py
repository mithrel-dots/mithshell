"""One-seat zwp_input_method_v2 fixture. Takes an already verified Wayland socket.

Only registry, seat and input-method messages are needed; no keyboard grab,
popup, display discovery or file descriptors are requested.
"""
import struct


class InputMethod:
    def __init__(self, sock, stream):
        self.sock, self.stream = sock, stream
        self.globals = {}
        self.callback = 2
        self.active = False
        self.serial = 0
        self.send(1, 1, 2)  # wl_display.get_registry
        self.sync()
        for interface, proxy in (("wl_seat", 4), ("zwp_input_method_manager_v2", 5)):
            matches = self.globals.get(interface, [])
            if len(matches) != 1:
                raise RuntimeError(f"expected one {interface} on the private display")
            name, = matches
            self.send(2, 0, name, interface, 1, proxy)  # wl_registry.bind at version 1
        self.send(5, 0, 4, 6)  # manager.get_input_method(seat, new_id)
        self.callback = 6
        self.sync()

    def send(self, proxy, opcode, *fields):
        args = bytearray()
        for field in fields:
            if isinstance(field, str):
                data = field.encode() + b"\0"
                args.extend(struct.pack("=I", len(data)) + data + b"\0" * (-len(data) % 4))
            else:
                args.extend(struct.pack("=I", field))
        self.sock.sendall(struct.pack("=II", proxy, (len(args) + 8) << 16 | opcode) + args)

    def sync(self):
        self.callback += 1
        self.send(1, 0, self.callback)  # wl_display.sync
        while True:
            proxy, header = struct.unpack("=II", self.stream.read(8))
            opcode, size = header & 0xffff, header >> 16
            if size < 8 or size % 4:
                raise RuntimeError("invalid private Wayland event")
            data = self.stream.read(size - 8)
            if proxy == self.callback and opcode == 0:
                return
            if proxy == 1 and opcode == 0:
                raise RuntimeError(f"Wayland error: {data!r}")
            if proxy == 2 and opcode == 0:  # wl_registry.global
                name, length = struct.unpack_from("=II", data)
                interface = data[8:8 + length - 1].decode()
                self.globals.setdefault(interface, []).append(name)
            if proxy == 6:  # activate / deactivate / done / unavailable
                if opcode in (0, 1):
                    self.active = opcode == 0
                elif opcode == 5:
                    self.serial += 1
                elif opcode == 6:
                    raise RuntimeError("private seat already has an input method")

    def text(self, value, preedit=False):
        self.sync()
        if not self.active or not self.serial:
            raise AssertionError("no focused text-input-v3 client enabled the private IME")
        if preedit:
            end = len(value.encode())
            self.send(6, 1, value, end, end)  # set_preedit_string; cursor is in bytes
        else:
            self.send(6, 0, value)  # commit_string
        self.send(6, 3, self.serial)  # commit this double-buffered change
        self.sync()
