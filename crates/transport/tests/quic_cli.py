#!/usr/bin/env python3
"""Linux loopback smoke test using the real native CLI, a private CA and synthetic frames."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import pwd
import secrets
import select
import socket
import subprocess as sp
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[3]
BIN = Path(os.environ.get("XB_QUIC_BIN", ROOT / "target" / "debug")).resolve()
SERVER = BIN / "xb-server"
CLIENT = BIN / "xb-client"
SUITE = ROOT / "build" / "traces" / "suite"


def run(*args, password=None):
    p = sp.run(args, input=password, stdout=sp.PIPE, text=True, timeout=45, check=True)
    return p.stdout.strip()


def cli(*args, password=None):
    return json.loads(run(CLIENT, *args, password=password).splitlines()[-1])


def wine_replay(work, ep, auth, server_options):
    sys.path.insert(0, str(ROOT / "tests"))
    from wine import BIN as WINDOWS_BIN, native, wine_display

    exe = WINDOWS_BIN / "xb-client.exe"
    with wine_display(work, work / "wine-x11.log") as env:
        assert native(env, [exe, "--auto", ep, *auth, "whoami"], True)["transport"] == "quic"
        direct = [exe, "--quic", ep, *auth]
        item = native(env, [*direct, "create", "QUIC Wine"], True)
        result = native(env, [exe, "--tls", "quic://" + ep, *auth, "attach", item["id"],
                              "--verify", SUITE / "stock", "--invalidate", "4"], True)
        assert result["verified"] and result["applied"] == 35 and result["resets"] == 2, result
        native(env, [*direct, "terminate", item["id"], "--epoch", "1"], True)
        print("Windows QUIC client under Wine", result)
        # Leave a real UDP socket bound but silent, like a path that drops
        # datagrams. Windows must still log in to the same site over TCP.
        fallback = work / "tcp-only"
        fallback.mkdir(mode=0o700)
        with serve(fallback, "--no-quic", *server_options) as tcp_ep:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
                udp.bind(("127.0.0.1", int(tcp_ep.rsplit(":", 1)[1])))
                status = native(env, [exe, "--auto", tcp_ep, *auth, "whoami"], True)
                assert status["transport"] == "tcp", status
                print("Windows automatic TCP fallback on silent UDP passed")


@contextmanager
def serve(work, *options):
    cmd = [SERVER, "serve", "--socket", work / "service.sock",
           "--listen", "127.0.0.1:0", "--trace", SUITE / "probe",
           "--cluster-dir", work / "cluster", "--owner-home", work, *options]
    with sp.Popen(cmd, stdout=sp.PIPE, text=True) as srv:
        try:
            assert select.select([srv.stdout], [], [], 12)[0], "no readiness line"
            line = srv.stdout.readline().strip()
            assert line.startswith("ready tls=127.0.0.1:"), line
            yield line.split("=", 1)[1]
        finally:
            srv.terminate()
            try:
                srv.wait(8)
            except sp.TimeoutExpired:
                srv.kill()
                srv.wait()


def check(work):
    # Limit the generated files, including trust material, to this test.
    os.environ.update(HOME=str(work), XDG_CONFIG_HOME=str(work / "config"),
                      XDG_RUNTIME_DIR=str(work))
    root = work / "ca"
    run(SERVER, "init-tls", "--output", root, "--host", "127.0.0.1")
    srv = root / "server"
    client = root / "client"
    server_options = ["--ca", srv / "ca.pem", "--cert", srv / "server.pem",
                      "--key", srv / "server.key", "--allow-client", srv / "client.pem"]
    with serve(work, *server_options) as ep:
        auth = ["--ca", client / "ca.pem", "--cert", client / "client.pem",
                "--key", client / "client.key"]
        assert cli("--auto", ep, *auth, "whoami")["transport"] == "quic"
        assert cli("--tls", "tcp://" + ep, *auth, "whoami")["transport"] == "tcp"
        item = cli("--quic", ep, *auth, "create", "QUIC")
        assert cli("--tls", ep, *auth, "list")[0]["id"] == item["id"]
        result = cli("--tls", "quic://" + ep, *auth, "attach", item["id"],
                     "--verify", SUITE / "stock", "--invalidate", "4")
        assert result["verified"] and result["applied"] == 35 and result["resets"] == 2, result
        print("Static mTLS, TCP co-listener, QUIC attach with invalidation", result)
        if os.environ.get("XB_QUIC_WINE") == "1":
            wine_replay(work, ep, auth, server_options)
    with serve(work, "--no-quic", *server_options) as ep:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
            udp.bind(("127.0.0.1", int(ep.rsplit(":", 1)[1])))
            assert isinstance(cli("--tls", ep, *auth, "list"), list)
            assert cli("--auto", ep, *auth, "whoami")["transport"] == "tcp"
            assert cli("--tls", "auto://" + ep, *auth, "whoami")["transport"] == "tcp"
    user = pwd.getpwuid(os.getuid()).pw_name
    secret = secrets.token_urlsafe(24) + "\n"
    password = work / "passwd"
    run(SERVER, "passwd", "--file", password, "--user", user, "--stdin", password=secret)
    device = work / "paired"
    with serve(work, "--quic", "--auto-tls", "--tls-dir", work / "tls", "--authorized-dir", work / "allowed",
               "--password-auth", "passwd", "--passwd-file", password) as ep:
        identified = cli("--quic", ep, "--tofu", "--user", user, "--password-stdin",
                         "--pair-cert-out", device, "whoami", password=secret)
        assert identified["authenticated"] and identified["user"] == user
        fingerprint = (device / "server.sha256").read_text().strip()
        paired = cli("--quic", ep, "--server-fingerprint", fingerprint, "--cert", device / "client.pem",
                     "--key", device / "client.key", "whoami")
        assert paired["authenticated"] and paired["user"] == user and paired["paired_fingerprint"]
        print("Dynamic password, device pairing and mTLS reconnect passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="xb-quic-") as temp:
        check(Path(temp))
