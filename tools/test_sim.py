#!/usr/bin/env python3
"""Integration tests: drive the board simulator (firmware/host/sim_main.c)
over UDP and check the HID reports it would send to the PlayStation.

Usage: test_sim.py --sim PATH/TO/pshb-sim
"""

from __future__ import annotations

import argparse
import json
import os
import queue
import re
import select
import socket
import subprocess
import sys
import threading
import time
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "protocol", "tools"))
import pshb_proto as proto  # noqa: E402

SIM = None
CLI = None
SESSION = 0x1122334455667788
# How long to wait when NO answer is expected (an answer takes well under
# a millisecond on localhost; waiting longer only makes the tests slower).
NO_ANSWER = 0.2
# The version the simulator must report: MAJOR.MINOR.PATCH (from
# make, or computed the same way).
VERSION = os.environ.get("PSHB_VERSION") or subprocess.run(
    ["bash", os.path.join(os.path.dirname(os.path.abspath(__file__)), "version.sh")],
    check=True, capture_output=True, text=True).stdout.strip()

REPORT_RE = {
    "KBD": re.compile(r"KBD mods=(?P<mods>[0-9a-f]{2}) keys=(?P<keys>(?:[0-9a-f]{2} ){5}[0-9a-f]{2})"),
    "MOUSE": re.compile(r"MOUSE buttons=(?P<buttons>[0-9a-f]{2}) dx=(?P<dx>-?\d+) dy=(?P<dy>-?\d+) "
                        r"wheel=(?P<wheel>-?\d+) pan=(?P<pan>-?\d+)"),
}


KEY = bytes(range(32))
# MoveTests run their pshb-cli at the same time as InteropTests: another key
# (the CLI allows one sender per key) and their own packet counter.
MOVE_KEY = bytes(range(32, 64))


class Sim:
    """Runs the simulator and collects its report lines.

    With `key` set, packets are encrypted (protocol v1); otherwise the
    simulator must be started with --plaintext.
    """

    def __init__(self, *extra: str, key: bytes | None = None, control: bool = False,
                 fixed_session: bool = True):
        self.key = key
        if key is not None:
            extra = ("--psk", key.hex(), *extra)
        if fixed_session:
            extra = ("--session", f"{SESSION:x}", *extra)
        if control:
            extra = ("--control", *extra)
        self.proc = subprocess.Popen([SIM, "--port", "0", *extra], stdout=subprocess.PIPE, text=True,
                                     stdin=subprocess.PIPE if control else subprocess.DEVNULL)
        self.lines: queue.Queue[str] = queue.Queue()
        # Never hang the whole test run on a simulator that does not start.
        if not select.select([self.proc.stdout], [], [], 10)[0]:
            self.proc.kill()
            raise RuntimeError("simulator did not start within 10 s")
        ready = self.proc.stdout.readline()
        m = re.match(r"READY (\d+) HTTP (\d+)(?: DISCOVERY (\d+))?(?: MDNS (\d+))?", ready)
        if not m:
            raise RuntimeError(f"simulator did not start: {ready!r}")
        self.port = int(m.group(1))
        self.http_port = int(m.group(2))
        self.discovery_port = int(m.group(3) or 0)
        self.mdns_port = int(m.group(4) or 0)
        self.reader = threading.Thread(target=self._reader, daemon=True)
        self.reader.start()
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.counter = 1000

    def _reader(self):
        for line in self.proc.stdout:
            self.lines.put(line.strip())

    def command(self, line: str):
        """A command for the simulator (--control): MOVE/JUMP <addr>, REBOOT."""
        self.proc.stdin.write(line + "\n")
        self.proc.stdin.flush()

    def close(self):
        if self.proc.stdin:
            self.proc.stdin.close()
        self.proc.terminate()
        self.proc.wait(timeout=5)
        self.reader.join(timeout=5)  # ends at EOF
        self.proc.stdout.close()
        self.sock.close()

    # ---- sending

    def raw(self, data: bytes):
        self.sock.sendto(data, ("127.0.0.1", self.port))

    def packet(self, ptype: int, payload: bytes) -> bytes:
        self.counter += 1
        if self.key is None:
            return proto.plain_packet(ptype, self.counter, payload)
        return proto.seal(self.key, proto.DIR_APP_TO_BOARD, ptype, self.counter, payload)

    def send(self, ptype: int, payload: bytes):
        self.raw(self.packet(ptype, payload))

    def receive_pong(self, timeout: float = 0.5) -> proto.Pong | None:
        self.sock.settimeout(timeout)
        try:
            data, _ = self.sock.recvfrom(2048)
        except socket.timeout:
            return None
        if self.key is None:
            ptype, _, payload = proto.parse_plain(data)
        else:
            ptype, _, payload = proto.open_packet(self.key, proto.DIR_BOARD_TO_APP, data)
        assert ptype == proto.TYPE_PONG
        return proto.Pong.decode(payload)

    def send_input(self, **kw):
        self.send(proto.TYPE_INPUT, proto.Input(session_id=SESSION, **kw).encode())

    def ping(self, timeout: float = 0.5) -> proto.Pong | None:
        self.ping_seq = self.counter + 1  # send() uses this value as packet counter
        self.send(proto.TYPE_PING, proto.Ping(12345, self.ping_seq).encode())
        return self.receive_pong(timeout)

    # ---- reports

    def reports(self, kind: str, settle: float = 0.15) -> list[dict]:
        """All report lines of one kind that arrive within `settle` seconds."""
        out = []
        deadline = time.monotonic() + settle
        while True:
            left = deadline - time.monotonic()
            if left <= 0:
                break
            try:
                line = self.lines.get(timeout=left)
            except queue.Empty:
                break
            m = REPORT_RE.get(kind) and REPORT_RE[kind].fullmatch(line)
            if m:
                out.append(m.groupdict())
        return out

    def reports_all(self, settle: float = 0.3) -> dict[str, list[dict]]:
        """KBD and MOUSE reports arriving within `settle` seconds, in one pass."""
        out = {kind: [] for kind in REPORT_RE}
        deadline = time.monotonic() + settle
        while (left := deadline - time.monotonic()) > 0:
            try:
                line = self.lines.get(timeout=left)
            except queue.Empty:
                break
            for kind, rx in REPORT_RE.items():
                if m := rx.fullmatch(line):
                    out[kind].append(m.groupdict())
        return out

    def drain(self):
        self.reports("", settle=0.05)

    def wait_line(self, text: str, timeout: float) -> bool:
        deadline = time.monotonic() + timeout
        while (left := deadline - time.monotonic()) > 0:
            try:
                if self.lines.get(timeout=left) == text:
                    return True
            except queue.Empty:
                break
        return False


class PlaintextTests(unittest.TestCase):
    def setUp(self):
        self.sim = Sim("--plaintext")

    def tearDown(self):
        self.sim.close()

    def test_ping_returns_pong(self):
        pong = self.sim.ping()
        self.assertIsNotNone(pong)
        self.assertEqual(pong.seq, self.sim.ping_seq)
        self.assertEqual(pong.t_app_us, 12345)
        self.assertEqual(pong.session_id, SESSION)
        self.assertTrue(pong.status & proto.STATUS_USB_MOUNTED)
        self.assertTrue(pong.status & proto.STATUS_PLAINTEXT)
        self.assertEqual(pong.rx_ok, 1)
        self.assertEqual(pong.fw_version_str, VERSION)

    def test_keyboard_state(self):
        self.sim.send_input(mods=0x02, keys=[0x04, 0x1D])
        kbd = self.sim.reports("KBD")
        self.assertEqual(kbd[-1], {"mods": "02", "keys": "04 1d 00 00 00 00"})
        self.sim.send_input()
        kbd = self.sim.reports("KBD")
        self.assertEqual(kbd[-1], {"mods": "00", "keys": "00 00 00 00 00 00"})

    def test_motion_is_not_lost(self):
        for _ in range(10):
            self.sim.send_input(dx=7, dy=-3, wheel=1)
        mouse = self.sim.reports("MOUSE", settle=0.3)
        self.assertEqual(sum(int(m["dx"]) for m in mouse), 70)
        self.assertEqual(sum(int(m["dy"]) for m in mouse), -30)
        self.assertEqual(sum(int(m["wheel"]) for m in mouse), 10)

    def test_buttons(self):
        self.sim.send_input(buttons=0x11)
        mouse = self.sim.reports("MOUSE")
        self.assertEqual(mouse[-1]["buttons"], "11")

    def test_release_all(self):
        self.sim.send_input(mods=0x01, keys=[0x04], buttons=0x01)
        self.sim.drain()
        self.sim.send(proto.TYPE_INPUT, proto.Input(flags=proto.FLAG_RELEASE_ALL, keys=[0x05]).encode())
        self.assertEqual(self.sim.reports("KBD")[-1], {"mods": "00", "keys": "00 00 00 00 00 00"})

    def test_malformed_packets_are_counted(self):
        self.sim.raw(b"\x00")
        self.sim.raw(proto.plain_packet(proto.TYPE_INPUT, 1, b"\x00" * 5))
        self.sim.raw(proto.plain_packet(0x77, 2, b""))
        self.sim.raw(proto.plain_packet(proto.TYPE_PONG, 3, b"\x00" * proto.PONG.size))
        pong = self.sim.ping()
        self.assertEqual(pong.rx_malformed, 4)
        self.assertEqual(pong.rx_ok, 1)
        self.assertEqual(self.sim.reports("KBD"), [])


class EncryptedTests(unittest.TestCase):
    def setUp(self):
        self.sim = Sim(key=KEY)

    def tearDown(self):
        self.sim.close()

    def test_ping_and_input(self):
        pong = self.sim.ping()
        self.assertIsNotNone(pong)
        self.assertEqual(pong.session_id, SESSION)
        self.assertFalse(pong.status & proto.STATUS_PLAINTEXT)
        self.assertTrue(pong.status & proto.STATUS_FAILSAFE)  # nothing received yet
        self.sim.send_input(keys=[0x04], dx=5)
        self.assertEqual(self.sim.reports("KBD")[-1]["keys"], "04 00 00 00 00 00")
        pong = self.sim.ping()
        self.assertFalse(pong.status & proto.STATUS_FAILSAFE)
        self.assertEqual(pong.rx_ok, 3)

    def test_plaintext_is_rejected(self):
        self.sim.raw(proto.plain_packet(proto.TYPE_INPUT, 99, proto.Input(SESSION, keys=[4]).encode()))
        self.assertEqual(self.sim.reports("KBD"), [])
        self.assertEqual(self.sim.ping().rx_malformed, 1)

    def test_wrong_key_is_rejected(self):
        self.sim.counter += 1
        self.sim.raw(proto.seal(bytes(32), proto.DIR_APP_TO_BOARD, proto.TYPE_INPUT, self.sim.counter,
                                proto.Input(SESSION, keys=[4]).encode()))
        self.assertEqual(self.sim.reports("KBD"), [])
        self.assertEqual(self.sim.ping().rx_auth_fail, 1)

    def test_replay_is_rejected(self):
        pkt = self.sim.packet(proto.TYPE_INPUT, proto.Input(SESSION, dx=10).encode())
        self.sim.raw(pkt)
        self.sim.raw(pkt)
        mouse = self.sim.reports("MOUSE")
        self.assertEqual(sum(int(m["dx"]) for m in mouse), 10)
        self.assertEqual(self.sim.ping().rx_replay, 1)

    def test_wrong_session_gets_hint(self):
        self.sim.send(proto.TYPE_INPUT, proto.Input(0xDEAD, keys=[4]).encode())
        hint = self.sim.receive_pong()
        self.assertIsNotNone(hint)
        self.assertEqual((hint.t_app_us, hint.seq), (0, 0))
        self.assertEqual(hint.session_id, SESSION)
        self.assertEqual(self.sim.reports("KBD"), [])

    def test_failsafe_releases_keys(self):
        self.sim.send_input(keys=[0x04], buttons=0x01)
        self.assertEqual(self.sim.reports("KBD")[-1]["keys"], "04 00 00 00 00 00")
        self.assertTrue(self.sim.wait_line("FAILSAFE", timeout=1.0))
        kbd = self.sim.reports("KBD")
        self.assertEqual(kbd[-1]["keys"], "00 00 00 00 00 00")

    def test_heartbeat_keeps_keys_pressed(self):
        self.sim.send_input(keys=[0x04])
        for _ in range(12):  # 600 ms of heartbeats every 50 ms
            time.sleep(0.05)
            self.sim.send(proto.TYPE_HEARTBEAT, proto.Input(SESSION, keys=[0x04]).encode())
        self.assertFalse(self.sim.wait_line("FAILSAFE", timeout=0.05))
        self.assertTrue(self.sim.wait_line("FAILSAFE", timeout=1.0))


class InteropTests(unittest.TestCase):
    """Rust desktop core (pshb-cli) against the C firmware core (simulator)."""

    def setUp(self):
        if not os.environ.get("PSHB_CLI"):
            self.skipTest("no --cli given")
        self.sim = Sim(key=KEY)
        self.board = f"127.0.0.1:{self.sim.port}"

    def tearDown(self):
        self.sim.close()

    def cli(self, *args: str, key: bytes = KEY) -> subprocess.CompletedProcess:
        return subprocess.run([os.environ["PSHB_CLI"], args[0], "--board", self.board, "--psk", key.hex(),
                               *args[1:]], capture_output=True, text=True, timeout=20)

    def test_ping(self):
        r = self.cli("ping", "--count", "2")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn(f"session {SESSION:016x}", r.stdout)
        self.assertIn("USB connected", r.stdout)

    def test_send_keys_and_motion(self):
        r = self.cli("send", "--keys", "04,1d", "--mods", "02", "--dx", "30", "--dy", "-7", "--hold-ms", "100")
        self.assertEqual(r.returncode, 0, r.stderr)
        kbd = self.sim.reports("KBD", settle=0.3)
        self.assertIn({"mods": "02", "keys": "04 1d 00 00 00 00"}, kbd)
        self.assertEqual(kbd[-1], {"mods": "00", "keys": "00 00 00 00 00 00"})  # released at the end

    def test_motion_sum(self):
        r = self.cli("send", "--dx", "40000", "--dy", "-3", "--hold-ms", "50")
        self.assertEqual(r.returncode, 0, r.stderr)
        mouse = self.sim.reports("MOUSE", settle=0.3)
        self.assertEqual(sum(int(m["dx"]) for m in mouse), 40000)
        self.assertEqual(sum(int(m["dy"]) for m in mouse), -3)

    def test_replay_script_end_to_end(self):
        """evdev-like events -> engine (hotkey, grab rules) -> link -> C core -> HID reports."""
        import tempfile
        script = """
            tap A                 # inactive: must not arrive
            combo Ctrl+Alt+P      # activate (100 ms after all keys are released)
            wait 150
            key LEFTSHIFT down
            tap H
            key LEFTSHIFT up
            move 30 -10
            wheel 1
            button BTN_LEFT down
            button BTN_LEFT up
            wait 30
            combo Ctrl+Alt+P      # deactivate
            wait 30
            tap B                 # inactive again
        """
        with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as f:
            f.write(script)
        try:
            r = self.cli("replay", f.name, "--config", f.name + ".none.toml")
        finally:
            os.unlink(f.name)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("Bridge ON", r.stdout)
        self.assertIn("Bridge OFF", r.stdout)
        rep = self.sim.reports_all()
        kbd, mouse = rep["KBD"], rep["MOUSE"]
        keys = [k["keys"].split()[0] for k in kbd]
        self.assertIn({"mods": "02", "keys": "0b 00 00 00 00 00"}, kbd)  # Shift+H
        for code in ("04", "05", "13"):  # A, B (inactive) and P (trigger key)
            self.assertNotIn(code, keys)
        self.assertEqual(kbd[-1], {"mods": "00", "keys": "00 00 00 00 00 00"})
        self.assertEqual(sum(int(m["dx"]) for m in mouse), 30)
        self.assertEqual(sum(int(m["dy"]) for m in mouse), -10)
        self.assertEqual(sum(int(m["wheel"]) for m in mouse), 1)
        self.assertIn("01", [m["buttons"] for m in mouse])  # the click arrived
        self.assertEqual(mouse[-1]["buttons"], "00")

    def test_firmware_update_with_the_key(self):
        import tempfile
        self.sim.close()
        self.sim = Sim("--http-port", "0", key=KEY)
        self.board = f"127.0.0.1:{self.sim.port}"
        uf2 = make_uf2(30)
        with tempfile.NamedTemporaryFile(suffix=".uf2") as f:
            f.write(uf2)
            f.flush()
            r = self.cli("update", "--firmware", "--file", f.name, "--http-port", str(self.sim.http_port))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn(f"The board runs firmware {VERSION}", r.stdout)
        self.assertTrue(self.sim.wait_line("OTA OK 30", timeout=2))

    def test_name_the_board(self):
        self.sim.close()
        self.sim = Sim("--http-port", "0", key=KEY)
        self.board = f"127.0.0.1:{self.sim.port}"
        r = self.cli("board", "--name", "Wohnzimmer PS5", "--http-port", str(self.sim.http_port))
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn('"Wohnzimmer PS5"', r.stdout)
        self.assertIn("wohnzimmer-ps5", r.stdout)
        r = self.cli("board", "--name", "x" * 40, "--http-port", str(self.sim.http_port))
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("31 bytes", r.stderr)

    def test_wrong_key(self):
        r = self.cli("ping", "--count", "1", "--timeout-ms", "300", key=bytes(32))
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("No answer", r.stderr)


DISCOVERY_REQUEST = b"PSHBDISC\x01\x01" + bytes(54)


def move_script(seconds: float) -> str:
    """Bridge on, "A" held, the mouse moving every 10 ms for `seconds`; then
    everything let go and the bridge off."""
    # On 100 ms after the combination is let go (engine::SETTLE).
    steps = ["combo Ctrl+Alt+P", "wait 150", "key A down"]
    steps += ["move 1 0", "wait 10"] * int(seconds * 100)
    steps += ["key A up", "wait 50", "combo Ctrl+Alt+P", "wait 100"]
    return "\n".join(steps) + "\n"


class Timed:
    """Lines of a process's output with the time they arrived."""

    def __init__(self, stream):
        self.lines: list[tuple[float, str]] = []
        self.lock = threading.Lock()
        self.thread = threading.Thread(target=self._read, args=(stream,), daemon=True)
        self.thread.start()

    def _read(self, stream):
        for line in stream:
            with self.lock:
                self.lines.append((time.monotonic(), line.strip()))

    def snapshot(self) -> list[tuple[float, str]]:
        with self.lock:
            return list(self.lines)

    def wait_for(self, pred, timeout: float, since: float = 0.0) -> tuple[float, str] | None:
        """The first line from `since` on that `pred` likes (waiting for it)."""
        deadline = time.monotonic() + timeout
        seen = 0
        while True:
            lines = self.snapshot()
            for t, line in lines[seen:]:
                if t >= since and pred(line):
                    return t, line
            seen = len(lines)
            if time.monotonic() >= deadline:
                return None
            time.sleep(0.01)


class MoveTests(unittest.TestCase):
    """The board gets another address (DHCP) while the bridge is on: the C
    core in the simulator tells the app (MOVED) or not, pshb-cli (the
    desktop core) follows. Every address 127.0.0.x is this machine."""

    def setUp(self):
        if not os.environ.get("PSHB_CLI"):
            self.skipTest("no --cli given")
        self.procs = []
        self.readers = []
        self.files = []

    def tearDown(self):
        for p in self.procs:
            if p.poll() is None:
                p.kill()
            p.wait(timeout=5)
        for r in self.readers:
            r.thread.join(timeout=5)  # ends at EOF
        for p in self.procs:
            p.stdout.close()
        for sim in getattr(self, "sims", []):
            sim.close()
        for f in self.files:
            os.unlink(f)

    def start(self, addr: str, *extra: str, fixed_session: bool = True) -> tuple[Sim, Timed]:
        sim = Sim("--bind", addr, "--discovery-port", "0", *extra, key=MOVE_KEY, control=True,
                  fixed_session=fixed_session)
        self.sims = getattr(self, "sims", []) + [sim]
        # The reader thread of Sim takes the lines: listen to its queue.
        timed = Timed(iter(sim.lines.get, None))
        return sim, timed

    def replay(self, board: str, seconds: float, *extra: str) -> Timed:
        import tempfile
        with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as f:
            f.write(move_script(seconds))
        self.files.append(f.name)
        state = tempfile.mkdtemp()  # the packet counter of these runs
        env = {**os.environ, "XDG_STATE_HOME": state}
        p = subprocess.Popen([os.environ["PSHB_CLI"], "replay", f.name, "--board", board, "--psk", MOVE_KEY.hex(),
                              "--config", f.name + ".none.toml", *extra],
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=env)
        self.procs.append(p)
        timed = Timed(p.stdout)
        self.readers.append(timed)
        return timed

    def held(self, line: str) -> bool:
        return line.startswith("KBD") and "keys=04" in line

    def after(self, timed: Timed, t0: float, pred) -> list[tuple[float, str]]:
        return [(t, line) for t, line in timed.snapshot() if t >= t0 and pred(line)]

    def test_the_board_tells_the_app(self):
        sim, out = self.start("127.0.0.2")
        cli = self.replay(f"127.0.0.2:{sim.port}", 3, "--discovery-host", "127.0.0.2",
                          "--discovery-port", str(sim.discovery_port))
        self.assertIsNotNone(out.wait_for(self.held, 5), "bridge on, A held")
        time.sleep(0.5)
        sim.command("MOVE 127.0.0.3")
        moved = out.wait_for(lambda l: l.startswith("MOVED"), 2)
        self.assertEqual(moved[1], "MOVED 127.0.0.3 NOTICE", "the app was told")
        later = out.wait_for(lambda l: l.startswith("MOUSE"), 2, since=moved[0])
        self.assertIsNotNone(later, "input goes on at the new address")
        gap = later[0] - moved[0]
        print(f"  notice: input again after {gap * 1000:.0f} ms")
        self.assertLess(gap, 0.25)
        self.assertIsNotNone(cli.wait_for(lambda l: l == f"Board moved to 127.0.0.3:{sim.port} (notice)", 2))
        self.assertIsNotNone(out.wait_for(lambda l: l == "KBD mods=00 keys=00 00 00 00 00 00", 6, since=moved[0]),
                             "let go at the end (at the new address)")
        self.assertEqual(self.after(out, moved[0], lambda l: l == "FAILSAFE"), [],
                         "never a pause long enough for the board to let go")
        self.assertEqual(self.procs[-1].wait(timeout=10), 0)

    def test_a_silent_move_is_found_by_the_mac_address(self):
        sim, out = self.start("127.0.0.4")
        cli = self.replay(f"127.0.0.4:{sim.port}", 6, "--discovery-host", "127.0.0.4",
                          "--discovery-host", "127.0.0.5", "--discovery-port", str(sim.discovery_port))
        self.assertIsNotNone(out.wait_for(self.held, 5))
        time.sleep(0.5)  # the app has asked who the board is meanwhile
        sim.command("JUMP 127.0.0.5")
        jumped = out.wait_for(lambda l: l.startswith("JUMPED"), 2)
        self.assertIsNotNone(out.wait_for(lambda l: l == "FAILSAFE", 1, since=jumped[0]), "the board lets go")
        back = out.wait_for(self.held, 5, since=jumped[0])
        self.assertIsNotNone(back, "found again: A held again")
        gap = back[0] - jumped[0]
        print(f"  silent move: input again after {gap * 1000:.0f} ms")
        self.assertLess(gap, 3)
        self.assertIsNotNone(cli.wait_for(lambda l: l == f"Board moved to 127.0.0.5:{sim.port} (discovery)", 2))
        self.assertEqual(self.procs[-1].wait(timeout=15), 0)

    def test_a_board_that_restarts_at_another_address(self):
        sim, out = self.start("127.0.0.6", fixed_session=False)
        cli = self.replay(f"127.0.0.6:{sim.port}", 6, "--discovery-host", "127.0.0.6",
                          "--discovery-host", "127.0.0.7", "--discovery-port", str(sim.discovery_port))
        self.assertIsNotNone(out.wait_for(self.held, 5))
        time.sleep(0.5)
        sim.command("JUMP 127.0.0.7")
        sim.command("REBOOT")
        rebooted = out.wait_for(lambda l: l == "REBOOT", 2)
        back = out.wait_for(self.held, 5, since=rebooted[0])
        self.assertIsNotNone(back, "the new session gets the keys held")
        print(f"  restart elsewhere: input again after {(back[0] - rebooted[0]) * 1000:.0f} ms")
        self.assertLess(back[0] - rebooted[0], 3.5)
        self.assertIsNotNone(cli.wait_for(lambda l: l.startswith("Board moved to 127.0.0.7"), 2))
        self.assertEqual(self.procs[-1].wait(timeout=15), 0)


class NameMoveTests(MoveTests):
    """The board set up under a name whose lookup is stale (a cache still
    has the old address). Needs root: rewrites /etc/hosts (make test-sim
    runs it in a container of its own)."""

    HOSTS = "/etc/hosts"

    def setUp(self):
        if os.geteuid() != 0:
            self.skipTest("needs root (writes /etc/hosts)")
        super().setUp()
        with open(self.HOSTS) as f:
            self.original = f.read()

    def tearDown(self):
        super().tearDown()
        if hasattr(self, "original"):
            with open(self.HOSTS, "w") as f:  # in place: Docker mounts the file
                f.write(self.original)

    def point(self, name: str, addr: str):
        with open(self.HOSTS, "w") as f:
            f.write(self.original + f"\n{addr} {name}\n")

    # The cases above are not repeated here.
    test_the_board_tells_the_app = None
    test_a_silent_move_is_found_by_the_mac_address = None
    test_a_board_that_restarts_at_another_address = None

    def test_an_old_address_from_a_cache_does_not_count(self):
        self.point("board.test", "127.0.0.8")
        sim, out = self.start("127.0.0.8")
        # Discovery gets no answer (nothing at .20): only the name is left.
        cli = self.replay(f"board.test:{sim.port}", 12, "--discovery-host", "127.0.0.20",
                          "--discovery-port", str(sim.discovery_port))
        self.assertIsNotNone(out.wait_for(self.held, 5))
        time.sleep(0.5)
        sim.command("JUMP 127.0.0.9")
        jumped = out.wait_for(lambda l: l.startswith("JUMPED"), 2)
        # The name still gives the old address: nothing found.
        time.sleep(3)
        self.assertEqual(self.after(out, jumped[0], self.held), [], "not found under the old address")
        self.assertIsNone(cli.wait_for(lambda l: l.startswith("Board moved"), 0.1))
        # The name catches up: the next search finds the board there.
        self.point("board.test", "127.0.0.9")
        back = out.wait_for(self.held, 6, since=jumped[0])
        self.assertIsNotNone(back, "found under the name's new address")
        print(f"  stale name: input again {(back[0] - jumped[0]):.1f} s after the move")
        self.assertIsNotNone(cli.wait_for(lambda l: l == f"Board moved to 127.0.0.9:{sim.port} (name)", 2))
        self.assertEqual(self.procs[-1].wait(timeout=20), 0)


class DiscoveryTests(unittest.TestCase):
    """Discovery (protocol/SPEC.md "Discovery"): answered without the key."""

    def setUp(self):
        self.sim = Sim("--discovery-port", "0", key=KEY)
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.settimeout(NO_ANSWER)

    def tearDown(self):
        self.sock.close()
        self.sim.close()

    def ask(self, data: bytes) -> bytes | None:
        self.sock.sendto(data, ("127.0.0.1", self.sim.discovery_port))
        try:
            return self.sock.recvfrom(2048)[0]
        except socket.timeout:
            return None

    def test_answer(self):
        a = self.ask(DISCOVERY_REQUEST)
        self.assertIsNotNone(a)
        self.assertEqual(len(a), 64)
        self.assertEqual(a[:10], b"PSHBDISC\x01\x02")
        self.assertEqual(a[10], 0x01)  # key set
        self.assertEqual(a[12:18], bytes([0x02, 0x00, 0x00, 0x51, 0x4D, 0x00]))
        self.assertEqual(int.from_bytes(a[18:20], "little"), self.sim.port)
        major, minor, patch = (int(x) for x in VERSION.split("."))
        self.assertEqual(int.from_bytes(a[20:24], "little"), (major << 24) | (minor << 16) | patch)
        self.assertEqual(a[24:56].rstrip(b"\0"), b"ps-hid-bridge-514d00")

    def test_answer_carries_the_name(self):
        self.sim.close()
        self.sim = Sim("--discovery-port", "0", "--http-port", "0", key=KEY)
        web = Web(self.sim.http_port)
        self.assertEqual(web.login("ps-hid-bridge")[0], 200)
        self.assertEqual(web.req("POST", "/api/password", {"old": "ps-hid-bridge", "new": "a-long-password"})[0], 200)
        self.assertEqual(web.req("POST", "/api/name", {"name": "Küche"})[0], 200)
        a = self.ask(DISCOVERY_REQUEST)
        self.assertEqual(a[24:56].rstrip(b"\0").decode(), "Küche")

    def test_only_exact_requests(self):
        self.assertIsNone(self.ask(DISCOVERY_REQUEST[:63]))
        self.assertIsNone(self.ask(DISCOVERY_REQUEST + b"\0"))
        self.assertIsNone(self.ask(b"PSHBDISC\x01\x02" + bytes(54)))  # an answer, no request

    def test_cli_discover(self):
        if not os.environ.get("PSHB_CLI"):
            self.skipTest("no --cli given")
        r = subprocess.run([os.environ["PSHB_CLI"], "discover", "--host", "127.0.0.1",
                            "--port", str(self.sim.discovery_port), "--json"],
                           capture_output=True, text=True, timeout=20)
        self.assertEqual(r.returncode, 0, r.stderr)
        boards = json.loads(r.stdout)
        self.assertEqual(len(boards), 1)
        b = boards[0]
        self.assertEqual(b["name"], "ps-hid-bridge-514d00")
        self.assertEqual(b["address"], f"127.0.0.1:{self.sim.port}")
        self.assertEqual(b["mac"], "02:00:00:51:4d:00")
        self.assertEqual(b["firmware"], VERSION)
        self.assertTrue(b["key_set"])


def dns_query(name: str, qtype: int = 1, qid: int = 0x1234) -> bytes:
    """A plain DNS question (unicast, as from a resolver's own port)."""
    import struct
    q = b"".join(bytes([len(label)]) + label.encode() for label in name.split(".")) + b"\0"
    return struct.pack(">6H", qid, 0, 1, 0, 0, 0) + q + struct.pack(">2H", qtype, 1)


class MdnsTests(unittest.TestCase):
    """mDNS: the board answers as <network name>.local (simulator: unicast)."""

    def setUp(self):
        self.sim = Sim("--mdns-port", "0", "--http-port", "0", key=KEY)
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.settimeout(NO_ANSWER)

    def tearDown(self):
        self.sock.close()
        self.sim.close()

    def name_in_use(self, timeout: float = 5) -> str:
        """Waits for the simulator's "MDNS <name>.local" line (after probing)."""
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            try:
                line = self.sim.lines.get(timeout=end - time.monotonic())
            except queue.Empty:
                break
            if line.startswith("MDNS "):
                return line.split()[1]
        self.fail("the simulator did not start answering by name")

    def ask(self, data: bytes) -> bytes | None:
        self.sock.sendto(data, ("127.0.0.1", self.sim.mdns_port))
        try:
            return self.sock.recvfrom(2048)[0]
        except socket.timeout:
            return None

    def test_answers_its_name(self):
        name = self.name_in_use()
        self.assertEqual(name, "ps-hid-bridge-514d00.local")
        a = self.ask(dns_query(name))
        self.assertIsNotNone(a)
        self.assertEqual(a[:2], b"\x12\x34")  # the question's ID
        self.assertTrue(a[2] & 0x80)  # an answer
        self.assertGreaterEqual(int.from_bytes(a[6:8], "big"), 1)
        self.assertIn(bytes([127, 0, 0, 1]), a)
        # Case does not matter; other names get no answer.
        self.assertIsNotNone(self.ask(dns_query(name.upper(), qid=7)))
        self.assertIsNone(self.ask(dns_query("someone-else.local")))

    def test_status_shows_the_name_and_follows_a_rename(self):
        self.name_in_use()
        web = Web(self.sim.http_port)
        self.assertEqual(web.login("ps-hid-bridge")[0], 200)
        self.assertEqual(web.req("POST", "/api/password", {"old": "ps-hid-bridge", "new": NEW_PW})[0], 200)
        self.assertEqual(web.req("GET", "/api/status")[1]["local_name"], "ps-hid-bridge-514d00.local")
        self.assertEqual(web.req("POST", "/api/name", {"name": "Wohnzimmer PS5"})[0], 200)
        self.assertEqual(self.name_in_use(), "wohnzimmer-ps5.local")
        self.assertIsNotNone(self.ask(dns_query("wohnzimmer-ps5.local")))


class PairTests(unittest.TestCase):
    """pshb-cli pair: the key from the board with its web password."""

    def setUp(self):
        if not os.environ.get("PSHB_CLI"):
            self.skipTest("no --cli given")
        import tempfile
        self.tmp = tempfile.mkdtemp()
        self.sim = Sim("--http-port", "0", "--settings", os.path.join(self.tmp, "flash.bin"))
        self.env = {**os.environ, "XDG_CONFIG_HOME": self.tmp, "XDG_STATE_HOME": self.tmp}

    def tearDown(self):
        self.sim.close()
        import shutil
        shutil.rmtree(self.tmp, ignore_errors=True)

    def pair(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run([os.environ["PSHB_CLI"], "--config", os.path.join(self.tmp, "config.toml"),
                               "pair", "--board", f"127.0.0.1:{self.sim.port}",
                               "--http-port", str(self.sim.http_port), *args],
                              capture_output=True, text=True, timeout=30, env=self.env)

    def stored_key(self) -> bytes:
        with open(os.path.join(self.tmp, "ps-hid-bridge", "psk")) as f:
            return bytes.fromhex(f.read().strip())

    def test_pair_with_the_factory_password(self):
        # The browser is logged in meanwhile: pairing must not end its session.
        browser = Web(self.sim.http_port)
        self.assertEqual(browser.login("ps-hid-bridge")[0], 200)

        r = self.pair("--password", "ps-hid-bridge")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("factory password", r.stderr)
        r = self.pair("--password", "wrong-password")
        self.assertIn("Wrong password", r.stderr)

        r = self.pair("--password", "ps-hid-bridge", "--new-password", NEW_PW)
        self.assertEqual(r.returncode, 0, r.stderr)
        key = self.stored_key()
        self.sim.key = key
        self.assertIsNotNone(self.sim.ping())

        # Pairing again with the own password makes another key.
        r = self.pair("--password", NEW_PW)
        self.assertEqual(r.returncode, 0, r.stderr)
        key2 = self.stored_key()
        self.assertNotEqual(key, key2)
        self.sim.key = key2
        self.assertIsNotNone(self.sim.ping())
        # The app logged out each time: a fresh browser login still finds a free session.
        again = Web(self.sim.http_port)
        self.assertEqual(again.login(NEW_PW)[0], 200)
        self.assertEqual(again.req("GET", "/api/status")[0], 200)


class FilterTests(unittest.TestCase):
    def test_disallowed_sender_is_ignored(self):
        sim = Sim("--plaintext", "--allow", "10.9.9.9")
        try:
            sim.send_input(keys=[0x04])
            self.assertIsNone(sim.ping(NO_ANSWER))
            self.assertEqual(sim.reports("KBD"), [])
        finally:
            sim.close()

    def test_allowed_subnet_option(self):
        sim = Sim("--plaintext", "--allow", "127.0.0.0/8")
        try:
            self.assertIsNotNone(sim.ping())
        finally:
            sim.close()
        sim = Sim("--plaintext", "--allow", "10.0.0.0/8")
        try:
            self.assertIsNone(sim.ping(NO_ANSWER))
        finally:
            sim.close()

    def test_plaintext_rejected_by_default(self):
        sim = Sim()
        try:
            sim.send_input(keys=[0x04])
            self.assertIsNone(sim.ping(NO_ANSWER))
            self.assertEqual(sim.reports("KBD"), [])
        finally:
            sim.close()


class Web:
    """Minimal HTTP client for the board API (manual cookie handling)."""

    def __init__(self, port: int):
        self.base = f"http://127.0.0.1:{port}"
        self.cookie = ""

    def req(self, method: str, path: str, body=None, csrf: bool = True):
        import urllib.error
        import urllib.request
        data = None if body is None else json.dumps(body).encode()
        r = urllib.request.Request(self.base + path, data=data, method=method)
        if data is not None:
            r.add_header("Content-Type", "application/json")
        if csrf and method == "POST":
            r.add_header("X-PSHB", "1")
        if self.cookie:
            r.add_header("Cookie", self.cookie)
        try:
            with urllib.request.urlopen(r, timeout=5) as resp:
                status, headers, raw = resp.status, resp.headers, resp.read()
        except urllib.error.HTTPError as e:
            status, headers, raw = e.code, e.headers, e.read()
        for c in headers.get_all("Set-Cookie") or []:
            name_value = c.split(";", 1)[0]
            self.cookie = "" if name_value.endswith("=") else name_value
        if headers.get("Content-Encoding") == "gzip":
            import gzip
            raw = gzip.decompress(raw)
        try:
            payload = json.loads(raw) if raw else {}
        except ValueError:
            payload = raw
        return status, payload, headers

    def upload(self, path: str, data: bytes, crc: int | None):
        import urllib.error
        import urllib.request
        r = urllib.request.Request(self.base + path, data=data, method="POST")
        r.add_header("X-PSHB", "1")
        r.add_header("Content-Type", "application/octet-stream")
        if crc is not None:
            r.add_header("X-PSHB-CRC32", f"{crc:x}")
        if self.cookie:
            r.add_header("Cookie", self.cookie)
        try:
            with urllib.request.urlopen(r, timeout=10) as resp:
                return resp.status, json.loads(resp.read() or b"{}")
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"{}")
        except (ConnectionResetError, BrokenPipeError):
            return 0, {}

    def login(self, password: str):
        return self.req("POST", "/api/login", {"password": password})


NEW_PW = "SicheresPasswort1"


def make_uf2(blocks: int, abs_block: bool = True) -> bytes:
    """Synthetic UF2 for the RP2350 (plus the SDK's RP2350-E10 absolute block)."""
    import struct

    def block(addr, no, total, family, fill):
        payload = bytes((fill + i) & 0xFF for i in range(256)).ljust(476, b"\0")
        return struct.pack("<8I", 0x0A324655, 0x9E5D5157, 0x2000, addr, 256, no, total, family) + payload + \
            struct.pack("<I", 0x0AB16F30)

    out = b""
    if abs_block:
        out += block(0x10FFFF00, 0, 1, 0xE48BFF57, 0xEE)
    for i in range(blocks):
        out += block(0x10000000 + 256 * i, i, blocks, 0xE48BFF59, i)
    return out


class WebTests(unittest.TestCase):
    def setUp(self):
        import tempfile
        self.tmp = tempfile.mkdtemp()
        self.settings = os.path.join(self.tmp, "flash.bin")
        self.sim = Sim("--http-port", "0", "--settings", self.settings)
        self.web = Web(self.sim.http_port)

    def tearDown(self):
        self.sim.close()
        import shutil
        shutil.rmtree(self.tmp, ignore_errors=True)

    def setup_password(self):
        self.assertEqual(self.web.login("ps-hid-bridge")[0], 200)
        self.assertEqual(self.web.req("POST", "/api/password", {"old": "ps-hid-bridge", "new": NEW_PW})[0], 200)

    def test_static_files_and_headers(self):
        status, body, headers = self.web.req("GET", "/")
        self.assertEqual(status, 200)
        self.assertIn(b"PS HID Bridge", body)
        self.assertIn("default-src 'self'", headers["Content-Security-Policy"])
        self.assertEqual(headers["X-Frame-Options"], "DENY")
        self.assertEqual(self.web.req("GET", "/app.js")[0], 200)
        self.assertEqual(self.web.req("GET", "/nope")[0], 404)

    def test_login_and_forced_password_change(self):
        st = self.web.req("GET", "/api/state")[1]
        self.assertEqual(st, {"logged_in": False, "must_change_password": True})
        self.assertEqual(self.web.req("GET", "/api/status")[0], 401)
        self.assertEqual(self.web.req("POST", "/api/login", {"password": "ps-hid-bridge"}, csrf=False)[0], 403)
        self.assertEqual(self.web.login("falsch")[0], 401)
        status, r, _ = self.web.login("ps-hid-bridge")
        self.assertEqual(status, 200)
        self.assertTrue(r["must_change_password"])
        self.assertTrue(self.web.cookie.startswith("pshb_session="))
        # Nothing but the password change works yet.
        self.assertEqual(self.web.req("GET", "/api/status")[0], 403)
        self.assertEqual(self.web.req("POST", "/api/password", {"old": "ps-hid-bridge", "new": "kurz"})[0], 400)
        self.assertEqual(self.web.req("POST", "/api/password", {"old": "ps-hid-bridge", "new": "ps-hid-bridge"})[0], 400)
        self.assertEqual(self.web.req("POST", "/api/password", {"old": "x", "new": NEW_PW})[0], 403)
        self.assertEqual(self.web.req("POST", "/api/password", {"old": "ps-hid-bridge", "new": NEW_PW})[0], 200)
        status, st, _ = self.web.req("GET", "/api/status")
        self.assertEqual(status, 200)
        self.assertFalse(st["psk_set"])
        self.assertEqual(st["udp_port"], 45045)
        self.assertEqual(st["firmware"], VERSION)
        # Latency diagnostics are part of the status (the simulator has no USB timing).
        for k in ("lat_usb_count", "lat_usb_p50_us", "lat_usb_p95_us", "lat_usb_max_us",
                  "lat_rx_p50_us", "lat_rx_max_us", "mouse_inputs", "mouse_waits",
                  "mouse_misses", "mouse_lead_us"):
            self.assertEqual(st[k], 0, k)
        # Logout, then only the new password works.
        self.assertEqual(self.web.req("POST", "/api/logout", {})[0], 200)
        self.assertEqual(self.web.req("GET", "/api/status")[0], 401)
        self.assertEqual(self.web.login("ps-hid-bridge")[0], 401)
        self.assertEqual(self.web.login(NEW_PW)[0], 200)

    def test_login_lockout(self):
        for _ in range(3):
            self.assertEqual(self.web.login("falsch")[0], 401)
        status, r, _ = self.web.login("ps-hid-bridge")
        self.assertEqual(status, 429)
        self.assertIn("wait", r["error"])

    def login_from(self, source: str, password: str) -> int:
        """Status of POST /api/login sent from another local address (127.0.0.x)."""
        body = json.dumps({"password": password}).encode()
        head = (f"POST /api/login HTTP/1.1\r\nHost: 127.0.0.1:{self.sim.http_port}\r\nX-PSHB: 1\r\n"
                f"Content-Type: application/json\r\nContent-Length: {len(body)}\r\n\r\n")
        with socket.create_connection(("127.0.0.1", self.sim.http_port), timeout=5,
                                      source_address=(source, 0)) as s:
            s.sendall(head.encode() + body)
            line = s.makefile("rb").readline().decode()
        return int(line.split()[1])

    def test_login_lockout_is_per_address(self):
        # Someone guessing at one address does not lock the owner out at another.
        for _ in range(3):
            self.assertEqual(self.login_from("127.0.0.2", "falsch"), 401)
        self.assertEqual(self.login_from("127.0.0.2", "ps-hid-bridge"), 429)
        self.assertEqual(self.web.login("ps-hid-bridge")[0], 200)

    def test_login_lockout_holds_across_many_addresses(self):
        # More addresses than the board keeps apart (8): the others share one
        # count, so rotating through addresses does not avoid the lockout.
        for i in range(2, 10):
            self.assertEqual(self.login_from(f"127.0.0.{i}", "falsch"), 401)
        for i in range(10, 13):
            self.assertEqual(self.login_from(f"127.0.0.{i}", "falsch"), 401)
        self.assertEqual(self.login_from("127.0.0.13", "falsch"), 429)
        # An address with its own entry keeps its own count.
        self.assertEqual(self.login_from("127.0.0.2", "falsch"), 401)

    def test_password_change_counts_towards_the_lockout(self):
        self.assertEqual(self.web.login("ps-hid-bridge")[0], 200)
        for _ in range(3):
            self.assertEqual(self.web.req("POST", "/api/password", {"old": "x", "new": NEW_PW})[0], 403)
        status, r, _ = self.web.req("POST", "/api/password", {"old": "ps-hid-bridge", "new": NEW_PW})
        self.assertEqual(status, 429)
        self.assertIn("wait", r["error"])

    def test_password_change_ends_other_sessions(self):
        # Someone logged in with the factory password must not keep access afterwards.
        other = Web(self.sim.http_port)
        self.assertEqual(other.login("ps-hid-bridge")[0], 200)
        self.setup_password()
        self.assertEqual(self.web.req("GET", "/api/status")[0], 200)
        self.assertEqual(other.req("GET", "/api/status")[0], 401)
        self.assertEqual(other.req("POST", "/api/psk/generate", {})[0], 401)

    def test_generated_psk_is_used_by_the_input_path(self):
        self.setup_password()
        status, r, _ = self.web.req("POST", "/api/psk/generate", {})
        self.assertEqual(status, 200)
        key = bytes.fromhex(r["psk"])
        self.sim.key = key
        pong = self.sim.ping()
        self.assertIsNotNone(pong)
        self.sim.key = bytes(32)
        self.assertIsNone(self.sim.ping(NO_ANSWER))
        self.assertTrue(self.web.req("GET", "/api/status")[1]["psk_set"])

    def test_allowed_sender(self):
        self.setup_password()
        self.web.req("POST", "/api/psk", {"psk": KEY.hex()})
        self.sim.key = KEY
        self.assertEqual(self.web.req("POST", "/api/allowed-sender", {"ip": "10.1.2.3"})[0], 200)
        self.assertIsNone(self.sim.ping(NO_ANSWER))
        self.assertEqual(self.web.req("POST", "/api/allowed-sender", {"ip": "127.0.0.1"})[0], 200)
        self.assertIsNotNone(self.sim.ping())
        self.assertEqual(self.web.req("POST", "/api/allowed-sender", {"ip": "999.1.1.1"})[0], 400)
        self.assertEqual(self.web.req("GET", "/api/status")[1]["allowed_sender"], "127.0.0.1")

    def test_allowed_subnet(self):
        self.setup_password()
        self.web.req("POST", "/api/psk", {"psk": KEY.hex()})
        self.sim.key = KEY
        for bad in ("10.0.0.0/33", "10.0.0.0/", "10.0.0.0/8x", "10.0.0.0/-1", "10.0.0.0/8/8", "0.0.0.0/8"):
            self.assertEqual(self.web.req("POST", "/api/allowed-sender", {"ip": bad})[0], 400, bad)
        self.assertEqual(self.web.req("POST", "/api/allowed-sender", {"ip": "10.0.0.0/8"})[0], 200)
        self.assertIsNone(self.sim.ping(NO_ANSWER))
        # Host bits are cleared: 127.0.0.9/8 is stored as 127.0.0.0/8.
        self.assertEqual(self.web.req("POST", "/api/allowed-sender", {"ip": "127.0.0.9/8"})[0], 200)
        self.assertEqual(self.web.req("GET", "/api/status")[1]["allowed_sender"], "127.0.0.0/8")
        self.assertIsNotNone(self.sim.ping())
        # /32 is a single address, /0 means any sender.
        self.assertEqual(self.web.req("POST", "/api/allowed-sender", {"ip": "127.0.0.1/32"})[0], 200)
        self.assertEqual(self.web.req("GET", "/api/status")[1]["allowed_sender"], "127.0.0.1")
        self.assertEqual(self.web.req("POST", "/api/allowed-sender", {"ip": "10.1.2.3/0"})[0], 200)
        self.assertEqual(self.web.req("GET", "/api/status")[1]["allowed_sender"], "")
        self.assertIsNotNone(self.sim.ping())

    def test_network_settings_validation_and_reboot(self):
        self.setup_password()
        bad = {"mode": "static", "ip": "192.168.1.50", "mask": "255.0.255.0", "gateway": "", "dns": "",
               "udp_port": 45045}
        self.assertEqual(self.web.req("POST", "/api/network", bad)[0], 400)
        self.assertEqual(self.web.req("POST", "/api/network", {**bad, "mask": "255.255.255.0", "udp_port": 0})[0], 400)
        good = {**bad, "mask": "255.255.255.0", "gateway": "192.168.1.1", "udp_port": 45050}
        status, r, _ = self.web.req("POST", "/api/network", good)
        self.assertEqual((status, r), (200, {"ok": True, "reboot": True}))
        self.assertTrue(self.sim.wait_line("REBOOT", timeout=2))
        # Sessions do not survive a reboot.
        self.assertEqual(self.web.req("GET", "/api/status")[0], 401)
        self.assertEqual(self.web.login(NEW_PW)[0], 200)
        st = self.web.req("GET", "/api/status")[1]
        self.assertEqual((st["ip_mode"], st["static_ip"], st["udp_port"]), ("static", "192.168.1.50", 45050))

    def test_factory_reset(self):
        self.setup_password()
        self.web.req("POST", "/api/psk/generate", {})
        self.assertEqual(self.web.req("POST", "/api/factory-reset", {})[0], 200)
        self.assertTrue(self.sim.wait_line("REBOOT", timeout=2))
        status, r, _ = self.web.login("ps-hid-bridge")
        self.assertEqual(status, 200)
        self.assertTrue(r["must_change_password"])

    def test_firmware_upload(self):
        import zlib
        self.setup_password()
        uf2 = make_uf2(100)
        status, r = self.web.upload("/api/ota", uf2, zlib.crc32(uf2))
        self.assertEqual((status, r), (200, {"ok": True, "reboot": True}))
        self.assertTrue(self.sim.wait_line("OTA OK 100", timeout=2))
        self.assertTrue(self.sim.wait_line("REBOOT", timeout=2))

    def test_firmware_upload_rejects_bad_files(self):
        import zlib
        self.setup_password()
        uf2 = make_uf2(10)
        status, r = self.web.upload("/api/ota", uf2, zlib.crc32(uf2) ^ 1)
        self.assertEqual(status, 400)
        self.assertIn("Checksum", r["error"])
        junk = bytes(range(256)) * 4
        status, r = self.web.upload("/api/ota", junk, zlib.crc32(junk))
        self.assertEqual(status, 400)
        self.assertIn("UF2", r["error"])
        status, r = self.web.upload("/api/ota", uf2, None)
        self.assertEqual(status, 400)
        self.assertFalse(self.sim.wait_line("REBOOT", timeout=0.3))

    def test_only_one_firmware_upload_at_a_time(self):
        import zlib
        self.setup_password()
        uf2 = make_uf2(100)
        # First upload: headers and part of the body, connection kept open.
        first = socket.create_connection(("127.0.0.1", self.sim.http_port), timeout=5)
        head = (f"POST /api/ota HTTP/1.1\r\nHost: 127.0.0.1\r\nX-PSHB: 1\r\nCookie: {self.web.cookie}\r\n"
                f"X-PSHB-CRC32: {zlib.crc32(uf2):x}\r\nContent-Length: {len(uf2)}\r\n\r\n")
        first.sendall(head.encode() + uf2[:4096])
        self.assertTrue(self.sim.wait_line(f"OTA BEGIN {len(uf2)}", timeout=2))
        status, r = self.web.upload("/api/ota", uf2, zlib.crc32(uf2))
        self.assertEqual(status, 409)
        self.assertIn("in progress", r["error"])
        # The interrupted upload is aborted when its connection goes away.
        first.close()
        time.sleep(0.2)
        status, r = self.web.upload("/api/ota", uf2, zlib.crc32(uf2))
        self.assertEqual((status, r), (200, {"ok": True, "reboot": True}))

    def signed_upload(self, image: bytes, key: bytes, nonce: bytes | None = None, *, v2: bool = True,
                      signed_image: bytes | None = None, name_nonce: bool = False):
        """POST /api/ota signed with `key` (no login) as the app does it: the signature over the
        file's hash (v2) and the old one over the file (for boards before 1.0.9). The nonce comes
        from a fresh challenge unless given; `signed_image` signs another file than the one sent."""
        import urllib.error
        import urllib.request
        import zlib
        if nonce is None:
            status, r, _ = Web(self.sim.http_port).req("GET", "/api/ota/challenge")
            self.assertEqual(status, 200)
            nonce = bytes.fromhex(r["nonce"])
        signed = image if signed_image is None else signed_image
        req = urllib.request.Request(f"http://127.0.0.1:{self.sim.http_port}/api/ota", data=image, method="POST")
        req.add_header("X-PSHB-CRC32", f"{zlib.crc32(image):x}")
        if v2:
            req.add_header("X-PSHB-OTA-Hash", proto.ota_hash(signed).hex())
            req.add_header("X-PSHB-OTA-Auth2", proto.ota_mac2(key, nonce, signed).hex())
        req.add_header("X-PSHB-OTA-Auth", proto.ota_mac(key, nonce, signed).hex())
        if name_nonce:
            req.add_header("X-PSHB-Nonce", nonce.hex())
        try:
            with urllib.request.urlopen(req, timeout=10) as resp:
                return resp.status, json.loads(resp.read() or b"{}")
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"{}")

    def setup_key(self) -> bytes:
        self.setup_password()
        key = bytes(range(32, 64))
        self.assertEqual(self.web.req("POST", "/api/psk", {"psk": key.hex()})[0], 200)
        return key

    def test_signed_firmware_upload_needs_no_login(self):
        key = self.setup_key()
        uf2 = make_uf2(50)
        status, r = self.signed_upload(uf2, key)
        self.assertEqual((status, r), (200, {"ok": True, "reboot": True}))
        self.assertTrue(self.sim.wait_line("OTA OK 50", timeout=2))
        self.assertTrue(self.sim.wait_line("REBOOT", timeout=2))

    def test_signed_upload_is_checked_before_writing(self):
        key = self.setup_key()
        uf2 = make_uf2(400)
        # Wrong key: refused before a single byte reaches the flash (and the answer arrives
        # while the file is still being sent). The challenge stays: a forged request must not
        # take the app's away.
        nonce = bytes.fromhex(Web(self.sim.http_port).req("GET", "/api/ota/challenge")[1]["nonce"])
        status, r = self.signed_upload(uf2, bytes(32), nonce, name_nonce=True)
        self.assertEqual(status, 403)
        self.assertIn("Signature", r["error"])
        self.assertEqual(self.signed("GET", "/api/status", key, nonce=nonce, name_nonce=True)[0], 200)
        self.assertEqual(self.signed("GET", "/api/status", key, nonce=nonce, name_nonce=True)[0], 403)
        # Only the old signature (an app before 1.0.9), checked after the data: refused even with
        # the right key, otherwise anyone could write files into the flash.
        status, r = self.signed_upload(uf2, key, v2=False)
        self.assertEqual(status, 403)
        self.assertIn("update the app", r["error"])
        self.assertFalse(self.sim.wait_line(f"OTA BEGIN {len(uf2)}", timeout=0.3))

    def test_signed_upload_must_match_the_signed_hash(self):
        key = self.setup_key()
        uf2 = make_uf2(20)
        other = uf2[:1000] + bytes([uf2[1000] ^ 1]) + uf2[1001:]  # one bit changed
        status, r = self.signed_upload(uf2, key, signed_image=other)
        self.assertEqual(status, 403)
        self.assertIn("does not match", r["error"])
        self.assertTrue(self.sim.wait_line("OTA ABORT", timeout=2))
        self.assertFalse(self.sim.wait_line("REBOOT", timeout=0.3))

    def test_signed_upload_is_checked(self):
        key = self.setup_key()
        uf2 = make_uf2(20)
        # A challenge works only once: replaying an old upload fails.
        status, r = Web(self.sim.http_port).req("GET", "/api/ota/challenge")[:2]
        nonce = bytes.fromhex(r["nonce"])
        self.assertEqual(self.signed_upload(uf2, key, nonce)[0], 200)
        self.assertTrue(self.sim.wait_line("OTA OK 20", timeout=2))
        status, r = self.signed_upload(uf2, key, nonce)
        self.assertEqual(status, 403)
        self.assertIn("Challenge", r["error"])

    def test_signed_upload_needs_a_key(self):
        status, _, _ = Web(self.sim.http_port).req("GET", "/api/ota/challenge")
        self.assertEqual(status, 403)
        status, r = self.signed_upload(make_uf2(4), bytes(32), nonce=bytes(16))
        self.assertEqual(status, 403)

    def test_udp_port_rules(self):
        self.setup_password()
        body = {"mode": "dhcp", "udp_port": 68}
        self.assertEqual(self.web.req("POST", "/api/network", body)[0], 400)
        body["udp_port"] = 67
        self.assertEqual(self.web.req("POST", "/api/network", body)[0], 400)
        body["udp_port"] = 45046  # the discovery port
        self.assertEqual(self.web.req("POST", "/api/network", body)[0], 400)
        # "12abc" is not 12
        import urllib.error
        import urllib.request
        req = urllib.request.Request(self.web.base + "/api/network", data=b'{"mode":"dhcp","udp_port":12abc}',
                                     method="POST", headers={"X-PSHB": "1", "Cookie": self.web.cookie,
                                                             "Content-Type": "application/json"})
        with self.assertRaises(urllib.error.HTTPError) as e:
            urllib.request.urlopen(req, timeout=5)
        self.assertEqual(e.exception.code, 400)
        # 80 is a TCP port: no conflict for UDP input.
        self.assertEqual(self.web.req("POST", "/api/network", {"mode": "dhcp", "udp_port": 80})[0], 200)

    def test_latency_diagnostics(self):
        self.assertEqual(self.web.req("GET", "/api/diag")[0], 401)
        self.setup_password()
        status, d, _ = self.web.req("GET", "/api/diag")
        self.assertEqual(status, 200)
        for stage in ("ready", "ready1", "detect", "bus", "spi", "handle", "usb", "gap", "armed"):
            for part in ("n", "min", "p50", "p99", "max"):
                self.assertIn(f"{stage}_{part}", d)
        for k in ("rounds", "datagrams", "core0_spi", "cr_busy", "mouse_inputs", "mouse_waits",
                  "mouse_fetches", "mouse_misses", "mouse_lead_us", "mouse_host_skips", "mouse_floor_us",
                  "mouse_cutoff_us",
                  "crypto_min_ns", "crypto_avg_ns",
                  "crypto_max_ns", "crypto_fast", "crypto_helped", "crypto_alone", "spi_hz", "bus_timeouts"):
            self.assertIn(k, d)
        self.assertEqual(d["rounds"], 0)
        # Reset reaches the backend (the simulator counts it in "rounds").
        self.assertEqual(self.web.req("POST", "/api/diag/reset", {})[0], 200)
        self.assertEqual(self.web.req("GET", "/api/diag")[1]["rounds"], 1)

    def test_largest_answers_fit(self):
        # Every count and time at its largest: status and diagnostics still fit their buffer.
        self.sim.close()
        self.sim = Sim("--http-port", "0", "--settings", self.settings, "--max-values")
        self.web = Web(self.sim.http_port)
        self.setup_password()
        status, d, _ = self.web.req("GET", "/api/diag")
        self.assertEqual(status, 200, d)
        self.assertEqual((d["ready_p99"], d["bus_timeouts"], d["crypto_fast"]), (4294967295, 4294967295, True))
        # The longest name, every byte escaped in JSON.
        self.assertEqual(self.web.req("POST", "/api/name", {"name": '"' * 31})[0], 200)
        status, st, _ = self.web.req("GET", "/api/status")
        self.assertEqual(status, 200, st)
        self.assertEqual(st["mouse_lead_us"], 4294967295)
        self.assertEqual(st["name"], '"' * 31)

    def test_bench_sink_takes_uploads_only_when_logged_in(self):
        body = bytes(range(256)) * 300  # 75 KiB
        self.assertEqual(self.web.upload("/api/bench/sink", body, None)[0], 401)
        self.setup_password()
        status, r = self.web.upload("/api/bench/sink", body, None)
        self.assertEqual((status, r), (200, {"ok": True, "bytes": len(body)}))
        self.assertFalse(self.sim.wait_line(f"OTA BEGIN {len(body)}", timeout=0.2))

    def signed(self, method: str, path: str, key: bytes, body: bytes = b"", nonce: bytes | None = None,
               *, name_nonce: bool = False, signed_as: tuple[str, str, bytes] | None = None):
        """A request signed with the key, as the app sends it (no login). `name_nonce`: say which
        challenge (X-PSHB-Nonce, newer apps); `signed_as`: sign this method, path and body
        instead of what is sent."""
        import urllib.error
        import urllib.request
        if nonce is None:
            status, r, _ = Web(self.sim.http_port).req("GET", "/api/ota/challenge")
            self.assertEqual(status, 200)
            nonce = bytes.fromhex(r["nonce"])
        req = urllib.request.Request(f"http://127.0.0.1:{self.sim.http_port}{path}",
                                     data=body if method == "POST" else None, method=method)
        if method == "POST":
            req.add_header("X-PSHB", "1")
            req.add_header("Content-Type", "application/json")
        sm, sp, sb = signed_as or (method, path, body)
        req.add_header("X-PSHB-Auth", proto.request_mac(key, nonce, sm, sp, sb).hex())
        if name_nonce:
            req.add_header("X-PSHB-Nonce", nonce.hex())
        try:
            with urllib.request.urlopen(req, timeout=5) as resp:
                return resp.status, json.loads(resp.read() or b"{}")
        except urllib.error.HTTPError as e:
            return e.code, json.loads(e.read() or b"{}")

    def test_clock_settings(self):
        anon = Web(self.sim.http_port)
        status, c, _ = anon.req("GET", "/api/clock")  # readable without login
        self.assertEqual(status, 200)
        self.assertEqual((c["cpu_mhz"], c["spi_fast"], c["cpu_hz"], c["spi_hz"]), (150, False, 150000000, 25000000))
        self.assertEqual(anon.req("POST", "/api/clock", {"cpu_mhz": 200})[0], 401)
        self.setup_password()
        self.assertEqual(self.web.req("POST", "/api/clock", {"cpu_mhz": 175})[0], 400)
        # Unchanged: no restart.
        self.assertEqual(self.web.req("POST", "/api/clock", {"cpu_mhz": 150})[1], {"ok": True, "reboot": False})
        status, r, _ = self.web.req("POST", "/api/clock", {"cpu_mhz": 200, "spi_fast": True})
        self.assertEqual((status, r), (200, {"ok": True, "reboot": True}))
        self.assertTrue(self.sim.wait_line("REBOOT", timeout=2))
        c = anon.req("GET", "/api/clock")[1]
        self.assertEqual((c["cpu_mhz"], c["spi_fast"], c["cpu_hz"]), (200, True, 200000000))

    def test_signed_requests(self):
        key = self.setup_key()
        # The app reads status and diagnostics and sets the clock with the key.
        status, st = self.signed("GET", "/api/status", key)
        self.assertEqual(status, 200)
        self.assertEqual(st["udp_port"], 45045)
        self.assertEqual(self.signed("GET", "/api/diag", key)[0], 200)
        self.assertEqual(self.signed("POST", "/api/diag/reset", key, b"{}"), (200, {"ok": True}))
        body = json.dumps({"spi_fast": True}).encode()
        self.assertEqual(self.signed("POST", "/api/clock", key, body), (200, {"ok": True, "reboot": True}))
        self.assertTrue(self.sim.wait_line("REBOOT", timeout=2))
        # A wrong key, a used-up challenge, another body than signed: refused.
        status, r = self.signed("GET", "/api/status", bytes(32))
        self.assertEqual(status, 403)
        self.assertIn("Signature", r["error"])
        nonce = bytes.fromhex(Web(self.sim.http_port).req("GET", "/api/ota/challenge")[1]["nonce"])
        self.assertEqual(self.signed("GET", "/api/status", key, nonce=nonce)[0], 200)
        self.assertEqual(self.signed("GET", "/api/status", key, nonce=nonce)[0], 403)
        # The app names the board with the key.
        body = json.dumps({"name": "Wohnzimmer"}).encode()
        self.assertEqual(self.signed("POST", "/api/name", key, body),
                         (200, {"ok": True, "name": "Wohnzimmer", "hostname": "wohnzimmer"}))
        # Password, key and network stay with the login.
        status, r = self.signed("POST", "/api/psk/generate", key, b"{}")
        self.assertEqual(status, 403)
        self.assertIn("Not allowed", r["error"])

    def test_signed_requests_cover_method_path_and_body(self):
        key = self.setup_key()
        body = json.dumps({"spi_fast": True}).encode()
        for sent, signed_as in (
                (("POST", "/api/clock", body), ("POST", "/api/clock", b'{"spi_fast": false}')),
                (("POST", "/api/clock", body), ("POST", "/api/diag/reset", body)),
                (("GET", "/api/status", b""), ("POST", "/api/status", b""))):
            status, r = self.signed(*sent[:2], key, sent[2], signed_as=signed_as)
            self.assertEqual(status, 403, (sent, signed_as))
            self.assertIn("Signature", r["error"])
        self.assertFalse(self.sim.wait_line("REBOOT", timeout=0.2))
        # Other methods are refused before a challenge is used up.
        nonce = bytes.fromhex(Web(self.sim.http_port).req("GET", "/api/ota/challenge")[1]["nonce"])
        self.assertEqual(self.signed("PUT", "/api/status", key, nonce=nonce, name_nonce=True)[0], 405)
        self.assertEqual(self.signed("GET", "/api/status", key, nonce=nonce, name_nonce=True)[0], 200)

    def test_several_challenges_at_once(self):
        # The app, pshb-cli and an update each fetch a challenge; naming it, none takes another's.
        key = self.setup_key()
        anon = Web(self.sim.http_port)
        n1, n2, n3 = (bytes.fromhex(anon.req("GET", "/api/ota/challenge")[1]["nonce"]) for _ in range(3))
        self.assertEqual(self.signed("GET", "/api/status", key, nonce=n2, name_nonce=True)[0], 200)
        self.assertEqual(self.signed("GET", "/api/diag", key, nonce=n1, name_nonce=True)[0], 200)
        status, r = self.signed("GET", "/api/status", key, nonce=n1, name_nonce=True)  # used up
        self.assertEqual(status, 403)
        self.assertIn("Challenge", r["error"])
        # Without naming it (older apps) the newest one counts, as before.
        self.assertEqual(self.signed("GET", "/api/status", key, nonce=n3)[0], 200)
        # Only the last four are kept.
        old = [bytes.fromhex(anon.req("GET", "/api/ota/challenge")[1]["nonce"]) for _ in range(5)]
        self.assertEqual(self.signed("GET", "/api/status", key, nonce=old[0], name_nonce=True)[0], 403)
        self.assertEqual(self.signed("GET", "/api/status", key, nonce=old[1], name_nonce=True)[0], 200)
        status, r = self.signed_upload(make_uf2(20), key, old[4], name_nonce=True)
        self.assertEqual((status, r), (200, {"ok": True, "reboot": True}))

    def challenge_from(self, source: str) -> int:
        """Status of GET /api/ota/challenge sent from another local address (127.0.0.x)."""
        with socket.create_connection(("127.0.0.1", self.sim.http_port), timeout=5,
                                      source_address=(source, 0)) as s:
            s.sendall(f"GET /api/ota/challenge HTTP/1.1\r\nHost: 127.0.0.1:{self.sim.http_port}\r\n\r\n".encode())
            line = s.makefile("rb").readline().decode()
        return int(line.split()[1])

    def test_challenges_cannot_be_taken_away(self):
        key = self.setup_key()
        anon = Web(self.sim.http_port)
        mine = bytes.fromhex(anon.req("GET", "/api/ota/challenge")[1]["nonce"])
        # Another address asking again and again replaces only its own challenges ...
        for _ in range(10):
            self.assertEqual(self.challenge_from("127.0.0.2"), 200)
        # ... and a request with a wrong signature does not use one up.
        self.assertEqual(self.signed("GET", "/api/status", bytes(32), nonce=mine, name_nonce=True)[0], 403)
        self.assertEqual(self.signed("GET", "/api/status", key, nonce=mine, name_nonce=True)[0], 200)

    def raw_status(self, host: str | None, path: str = "/api/clock") -> int:
        """Status of a GET with exactly this Host header (None: none at all)."""
        with socket.create_connection(("127.0.0.1", self.sim.http_port), timeout=5) as s:
            head = f"GET {path} HTTP/1.1\r\n" + (f"Host: {host}\r\n" if host is not None else "") + "\r\n"
            s.sendall(head.encode())
            line = s.makefile("rb").readline().decode()
        return int(line.split()[1])

    def test_host_must_be_an_address_or_the_boards_name(self):
        # Against DNS rebinding: a page under another name must not reach the API.
        for host in ("127.0.0.1", "127.0.0.1:8080", "[::1]:80", "localhost:8080", None,
                     "ps-hid-bridge-514d00", "PS-HID-Bridge-514D00.fritz.box", "ps-hid-bridge-514d00.local:80",
                     "ps-hid-bridge-514d00.home.arpa", "ps-hid-bridge-514d00.local.", "ps-hid-bridge-514d00.LAN"):
            self.assertEqual(self.raw_status(host), 200, host)
        # Also not the board's name under any domain: a page's own name
        # ("<name>.attacker.example") would get in.
        for host in ("evil.example", "evil.example:80", "ps-hid-bridge-514d00x", "x.ps-hid-bridge-514d00",
                     "127.0.0.1.evil.example", "a" * 70, "ps-hid-bridge-514d00.evil.example",
                     "ps-hid-bridge-514d00.local.evil.example", "ps-hid-bridge-514d00.box",
                     "ps-hid-bridge-514d00..local"):
            self.assertEqual(self.raw_status(host), 421, host)
        self.assertEqual(self.raw_status("evil.example", "/"), 421)

    def test_board_name(self):
        self.setup_password()
        st = self.web.req("GET", "/api/status")[1]
        self.assertEqual((st["name"], st["name_set"], st["hostname"], st["default_name"]),
                         ("ps-hid-bridge-514d00", False, "ps-hid-bridge-514d00", "ps-hid-bridge-514d00"))
        status, r, _ = self.web.req("POST", "/api/name", {"name": "  Wohnzimmer PS5 "})
        self.assertEqual((status, r), (200, {"ok": True, "name": "Wohnzimmer PS5", "hostname": "wohnzimmer-ps5"}))
        st = self.web.req("GET", "/api/status")[1]
        self.assertEqual((st["name"], st["name_set"], st["hostname"]), ("Wohnzimmer PS5", True, "wohnzimmer-ps5"))
        # Reached by the new network name and still by the default one.
        for host in ("wohnzimmer-ps5", "WOHNZIMMER-PS5.fritz.box:80", "ps-hid-bridge-514d00"):
            self.assertEqual(self.raw_status(host), 200, host)
        self.assertEqual(self.raw_status("wohnzimmer-ps5x"), 421)
        self.assertEqual(self.raw_status("wohnzimmer-ps5.attacker.example"), 421)
        # Umlauts, as a browser sends them.
        status, r, _ = self.web.req("POST", "/api/name", {"name": "Küche Süd"})
        self.assertEqual((status, r["name"], r["hostname"]), (200, "Küche Süd", "kueche-sued"))
        for bad in ("x" * 32, "ä" * 16, "tab\there", "line\nbreak"):
            status, r, _ = self.web.req("POST", "/api/name", {"name": bad})
            self.assertEqual(status, 400, bad)
        self.assertEqual(self.web.req("POST", "/api/name", {})[0], 400)
        self.assertEqual(self.web.req("GET", "/api/status")[1]["name"], "Küche Süd")
        # Kept across a restart; empty = the default name again.
        self.assertEqual(self.web.req("POST", "/api/reboot", {})[0], 200)
        self.assertTrue(self.sim.wait_line("REBOOT", timeout=2))
        self.assertEqual(self.web.login(NEW_PW)[0], 200)
        self.assertEqual(self.web.req("GET", "/api/status")[1]["name"], "Küche Süd")
        status, r, _ = self.web.req("POST", "/api/name", {"name": ""})
        self.assertEqual((status, r["name"], r["hostname"]), (200, "ps-hid-bridge-514d00", "ps-hid-bridge-514d00"))

    def test_password_with_umlauts(self):
        import urllib.request
        self.assertEqual(self.web.login("ps-hid-bridge")[0], 200)
        pw = "Passwört-" + "ü" * 55  # 64 characters, 120 bytes
        # Escaped (\u00f6, as json.dumps sends it) ...
        self.assertEqual(self.web.req("POST", "/api/password", {"old": "ps-hid-bridge", "new": pw})[0], 200)
        self.assertEqual(self.web.req("POST", "/api/password", {"old": pw, "new": pw + "x"})[0], 400)
        # ... and raw UTF-8 (as a browser sends it) are the same password.
        req = urllib.request.Request(f"http://127.0.0.1:{self.sim.http_port}/api/login", method="POST",
                                     data=json.dumps({"password": pw}, ensure_ascii=False).encode())
        req.add_header("X-PSHB", "1")
        req.add_header("Content-Type", "application/json")
        with urllib.request.urlopen(req, timeout=5) as resp:
            self.assertEqual(resp.status, 200)

    def test_firmware_upload_needs_login(self):
        import zlib
        uf2 = make_uf2(400)  # 200 KiB: still being sent when the answer comes
        status, r = self.web.upload("/api/ota", uf2, zlib.crc32(uf2))
        self.assertEqual(status, 401)  # the answer arrives, not a reset connection
        self.assertIn("log in", r["error"])
        self.assertFalse(self.sim.wait_line(f"OTA BEGIN {len(uf2)}", timeout=0.3))

    def test_settings_survive_restart(self):
        self.setup_password()
        self.sim.close()
        self.sim = Sim("--http-port", "0", "--settings", self.settings)
        self.web = Web(self.sim.http_port)
        self.assertEqual(self.web.login("ps-hid-bridge")[0], 401)
        self.assertEqual(self.web.login(NEW_PW)[0], 200)


def main() -> int:
    global SIM
    ap = argparse.ArgumentParser()
    ap.add_argument("--sim", required=True)
    ap.add_argument("--cli", help="pshb-cli binary for the Rust/C interop tests")
    args, rest = ap.parse_known_args()
    SIM = os.path.abspath(args.sim)
    if args.cli:
        os.environ["PSHB_CLI"] = os.path.abspath(args.cli)
    if rest:  # particular tests (or unittest options): run them here
        prog = unittest.main(argv=[sys.argv[0], *rest], exit=False, verbosity=2)
        return 0 if prog.result.wasSuccessful() else 1
    # Every test class in its own process at the same time: each starts its
    # own simulators on free ports; InteropTests and MoveTests use pshb-cli,
    # each with a key and packet counter of its own.
    classes = [name for name, obj in globals().items()
               if isinstance(obj, type) and issubclass(obj, unittest.TestCase)]
    cmd = [sys.executable, os.path.abspath(__file__), "--sim", SIM]
    if args.cli:
        cmd += ["--cli", os.path.abspath(args.cli)]
    procs = {c: subprocess.Popen([*cmd, c], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
             for c in classes}
    failed = []
    for name, proc in procs.items():
        out, _ = proc.communicate(timeout=600)
        print(f"===== {name}\n{out}", end="", flush=True)
        if proc.returncode != 0:
            failed.append(name)
    print(f"FAILED: {', '.join(failed)}" if failed else f"OK: {len(classes)} test classes")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
