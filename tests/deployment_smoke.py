"""Real Linux release-archive acceptance; no synthetic tar or source-tree binary.

Without --archive, run the complete packager against target's musl release bins.
Windows skips explicitly; use startup_validation.py for native startup regression.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tarfile
import time
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target" / "test-runs" / "deployment-smoke" / str(time.time_ns())


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def extract(archive, destination):
    destination.mkdir(parents=True)
    with tarfile.open(archive) as bundle:
        entries = bundle.getmembers()
        top_names = {Path(entry.name).parts[0] for entry in entries}
        assert len(top_names) == 1, "one package root required"
        for entry in entries:
            name = Path(entry.name)
            assert not name.is_absolute() and ".." not in name.parts
            assert entry.isdir() or entry.isfile(), "links/devices are not payload files"
        # Paths and member kinds were checked above; supports Python 3.8+.
        bundle.extractall(destination)
    return destination / top_names.pop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path)
    args = parser.parse_args()
    if not sys.platform.startswith("linux"):
        print("SKIP: real Linux musl archive acceptance requires Linux; no archive deployment was validated")
        return
    import pwd

    assert os.geteuid() != 0, "run archive acceptance as an ordinary deployment user"
    OUT.mkdir(parents=True)
    archive = args.archive.resolve() if args.archive else None
    if archive is None:
        subprocess.run(["bash", str(ROOT / "scripts/package-linux.sh"), "smoke", str(ROOT / "target"), str(OUT / "dist")], cwd=ROOT, check=True)
        archive = OUT / "dist/rust-trader-smoke-linux-x86_64-musl.tar.gz"
    checksum_file = archive.with_name(archive.name + ".sha256")
    expected_hash = checksum_file.read_text().split()[0]
    assert hashlib.sha256(archive.read_bytes()).hexdigest() == expected_hash
    install = extract(archive, OUT / "selected install path")
    caller = OUT / "caller without source files"
    caller.mkdir()
    subprocess.run(["sha256sum", "-c", "SHA256SUMS"], cwd=install, check=True, stdout=subprocess.DEVNULL)
    required = [
        "bin/exchange", "bin/client", "bin/playback", "traderctl", "FEATURES.md",
        "configs/runtime.env", "configs/qf_exchange_settings", "configs/qf_connector_settings",
        "configs/instruments.txt", "examples/playback.txt", "systemd/rust-trader.service.in",
        "BUILD-INFO.json",
    ]
    assert all((install / name).is_file() for name in required)
    for path in (install / "configs").iterdir():
        assert path.stat().st_uid == os.getuid() and os.access(path, os.W_OK)
        assert (install / "defaults" / path.name).read_bytes() == path.read_bytes()
    assert os.access(install / "traderctl", os.X_OK)
    assert "candidate" in json.loads((install / "BUILD-INFO.json").read_text())["acceptance"]
    fix_port, rest_port = free_port(), free_port()
    while fix_port == rest_port:
        rest_port = free_port()
    bind_ip = "127.0.0.2"
    cfg = install / "configs/qf_exchange_settings"
    runtime = install / "configs/runtime.env"
    runtime.write_text(
        runtime.read_text()
        .replace("BIND_IP=0.0.0.0", f"BIND_IP={bind_ip}")
        .replace("FIX_PORT=5001", f"FIX_PORT={fix_port}")
        .replace("REST_PORT=8080", f"REST_PORT={rest_port}")
    )
    instruments = install / "configs/instruments.txt"
    expected_symbols = sorted(
        line.split()[1]
        for line in instruments.read_text().splitlines()
        if line.strip() and not line.lstrip().startswith(("#", "//"))
    )
    ctl = install / "traderctl"
    results = []
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def run(action, success=True):
        result = subprocess.run([str(ctl), action], cwd=caller, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=25)
        results.append({"action": action, "exit_code": result.returncode, "output": result.stdout})
        assert (result.returncode == 0) == success, results[-1]
        return result

    def query(path, host=bind_ip):
        with opener.open(f"http://{host}:{rest_port}{path}", timeout=3) as response:
            return json.load(response)

    def listeners_available(host=bind_ip):
        assert query("/api/instruments/", host) == expected_symbols
        with socket.create_connection((host, fix_port), timeout=3):
            pass

    def no_listeners(host=bind_ip):
        for port in (fix_port, rest_port):
            with socket.socket() as probe:
                assert probe.connect_ex((host, port)) != 0, f"unexpected listener {host}:{port}"

    def run_client(*options, env=None):
        result = subprocess.run(
            [str(install / "bin/client"), *options],
            cwd=caller,
            input="quit\n",
            capture_output=True,
            text=True,
            env=env,
            timeout=15,
        )
        assert result.returncode == 0, result.stderr
        assert "we are logged out!" in result.stdout, result.stdout

    try:
        run("check")
        no_listeners()
        old_console = install / "logs/app/console-2000-01-01.log"
        old_console.write_text("expired controller log\n")
        unrelated_log = install / "logs/app/keep-me.txt"
        unrelated_log.write_text("unrelated user file\n")
        run("start")
        assert not old_console.exists() and unrelated_log.exists()
        listeners_available()
        no_listeners("127.0.0.1")  # Both new listeners must respect BIND_IP.
        run_client()
        playback = subprocess.Popen([str(install / "bin/playback"), "-speed", "25"], cwd=caller)
        try:
            deadline = time.monotonic() + 3
            while time.monotonic() < deadline and playback.poll() is None:
                book = query("/api/book/700")
                if book["bids"] and book["asks"]:
                    assert (book["bids"][0]["price"], book["asks"][0]["price"]) == (430, 431), book
                    break
                time.sleep(.02)
            else:
                raise AssertionError("packaged playback quote never appeared in the REST book")
            assert playback.wait(timeout=10) == 0
        finally:
            if playback.poll() is None:
                playback.kill()
                playback.wait(timeout=5)

        connector = caller / "explicit peer settings"
        connector.write_text(
            (install / "configs/qf_connector_settings")
            .read_text()
            .replace("SocketConnectHost=localhost", f"SocketConnectHost={bind_ip}")
            .replace("SocketConnectPort=5001", f"SocketConnectPort={fix_port}")
        )
        run_client("-fix", str(connector), env={**os.environ, "BIND_IP": "127.0.0.3", "FIX_PORT": "1"})
        first_identity = (install / "run/exchange.pid").read_text()
        run("status")
        run("start", success=False)
        assert (install / "run/exchange.pid").read_text() == first_identity
        from fix42_wire import Peer
        peer = Peer(fix_port, "ORDERHUB", host=bind_ip)
        peer.send("1", [(112, "before-restart")])
        last = peer.until(lambda msg: msg.get(112) == "before-restart")
        run("restart")
        peer.socket.close()
        listeners_available()
        peer = Peer(fix_port, "ORDERHUB", [(141, "N")], last_sent=peer.seq, host=bind_ip)
        assert int(peer.logon[34]) == int(last[34]) + 1, (peer.logon, last)
        peer.send("1", [(112, "after-restart")])
        reply = peer.until(lambda msg: msg[35] != "d")
        assert reply.get(112) == "after-restart", reply
        print(f"PASS: traderctl restart FIX sequence {last[34]} -> {peer.logon[34]}")
        peer.close()
        assert (install / "run/exchange.pid").read_text() != first_identity
        # Invalid edited runtime must not prevent status/stop of a live process.
        saved_runtime = runtime.read_text()
        for invalid_runtime in ("malformed\n", "STOP_TIMEOUT=0\n", "STOP_TIMEOUT=abc\n"):
            runtime.write_text(invalid_runtime)
            run("status")
            run("stop")
            runtime.write_text(saved_runtime)
            assert run("status", success=False).returncode == 3
            no_listeners()
            if invalid_runtime != "STOP_TIMEOUT=abc\n":
                run("start")

        # A live unrelated PID/starttime must never be signalled.
        sentinel = subprocess.Popen(["sleep", "30"], cwd=caller)
        try:
            start_time = Path(f"/proc/{sentinel.pid}/stat").read_text().split()[21]
            (install / "run/exchange.pid").write_text(f"{sentinel.pid} {start_time}\n")
            assert run("status", success=False).returncode == 3
            run("stop")
            assert sentinel.poll() is None
            run("start")
            listeners_available()
            run("stop")
            assert sentinel.poll() is None
        finally:
            sentinel.terminate()
            sentinel.wait(timeout=5)

        # Missing config is rejected before either listener opens.
        saved_instruments = instruments.read_text()
        instruments.unlink()
        run("check", success=False)
        run("start", success=False)
        no_listeners()
        instruments.write_text(saved_instruments)
        saved_fix = cfg.read_text()
        cfg.write_text("not a FIX config\n")
        run("start", success=False)
        no_listeners()
        cfg.write_text(saved_fix)

        # Invalid network settings fail check before either listener opens.
        for entry, bad in ((f"BIND_IP={bind_ip}", "BIND_IP=invalid"), (f"FIX_PORT={fix_port}", "FIX_PORT=0")):
            runtime.write_text(saved_runtime.replace(entry, bad))
            run("check", success=False)
            no_listeners()
        runtime.write_text(saved_runtime)

        # Real ordinary-user permissions: a non-writable FIX directory fails check.
        denied = install / "denied log directory"
        denied.mkdir()
        denied.chmod(0o500)
        try:
            cfg.write_text(saved_fix.replace("FileLogPath=logs/fix/exchange", f"FileLogPath={denied}").replace("FileLogPath=logs/exchange", f"FileLogPath={denied}"))
            assert str(denied) in cfg.read_text(), "fixture must override the real configured log path"
            run("check", success=False)
            run("start", success=False)
            no_listeners()
        finally:
            denied.chmod(0o700)
            cfg.write_text(saved_fix)

        # A bound FIX port prevents readiness and successful start.
        with socket.socket() as occupied:
            occupied.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            occupied.bind((bind_ip, fix_port))
            occupied.listen()
            run("start", success=False)
        assert run("status", success=False).returncode == 3
        run("start")
        listeners_available()
        run("stop")
        assert any((install / "logs/app").glob("*.log")), "runtime output must be persisted"
        assert any(path.is_file() for path in (install / "logs").rglob("*event*")), "FIX connection event must be persisted"

        # A preserved pre-upgrade config still supplies endpoints and symbols.
        runtime.write_text(
            "\n".join(line for line in saved_runtime.splitlines() if not line.startswith(("BIND_IP=", "FIX_PORT="))) + "\n"
        )
        cfg.write_text(saved_fix.replace("SocketAcceptPort=5001", f"SocketAcceptPort={fix_port}"))
        instruments.write_text("101 DEPLOYMENT_SMOKE\n")
        expected_symbols = ["DEPLOYMENT_SMOKE"]
        run("check")
        run("start")
        listeners_available("127.0.0.1")
        run("stop")

        unit = run("systemd-unit").stdout
        assert f"User={pwd.getpwuid(os.getuid()).pw_name}" in unit
        assert str(install) in unit and "@ROOT@" not in unit
        assert 'traderctl" run' in unit
        # Emulate documented upgrade: binaries/templates/controller, never configs.
        fresh = extract(archive, OUT / "upgrade source")
        before = {p.name: p.read_bytes() for p in (install / "configs").iterdir()}
        for directory in ("bin", "defaults", "systemd"):
            for path in (fresh / directory).iterdir():
                shutil.copy2(path, install / directory / path.name)
        for name in ("traderctl", "DEPLOY.md", "LICENSE", "BUILD-INFO.json"):
            shutil.copy2(fresh / name, install / name)
        assert before == {p.name: p.read_bytes() for p in (install / "configs").iterdir()}
        run("check")
        run("start")
        listeners_available()
        run("stop")
        print(f"PASS: real musl archive deploy from one network config, REST/FIX/client/playback, lifecycle, permissions, legacy config and upgrade; {OUT}")
    finally:
        try:
            run("stop")
        finally:
            (OUT / "results.json").write_text(json.dumps({"archive": str(archive), "sha256": expected_hash, "ordinary_uid": os.getuid(), "checks": results}, indent=2))


if __name__ == "__main__":
    main()
