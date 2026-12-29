"""Restart the actual exchange with a live FIX session, including a forced exit."""
import subprocess
import tempfile
import time
from pathlib import Path

from fix42_wire import Peer, ROOT, free_port


def check_restart(exe):
    with tempfile.TemporaryDirectory() as directory:
        base = Path(directory)
        cfg = base / "exchange.cfg"
        port = free_port()
        cfg.write_text(f"""[DEFAULT]
ConnectionType=acceptor
BeginString=FIX.4.2
SenderCompID=GOX
SocketAcceptPort={port}
ResetOnLogout=Y
ResetOnDisconnect=Y
PersistMessages=N
Logging=N
[SESSION]
TargetCompID=ORDERHUB
""")
        instruments = base / "instruments.txt"
        instruments.write_text("1 AAPL\n2 IBM\n")
        sent = received = 0
        for stop in ("terminate", "kill", "quit"):
            proc = subprocess.Popen([exe, "-fix", cfg, "-port", str(free_port()),
                                     "-instruments", instruments], cwd=base,
                                    stdin=subprocess.PIPE, text=True)
            try:
                for _ in range(200):
                    assert proc.poll() is None
                    try:
                        flags = [(141, "N")] if stop == "kill" else []
                        peer = Peer(port, "ORDERHUB", flags, last_sent=sent)
                        break
                    except ConnectionRefusedError:
                        time.sleep(.025)
                else:
                    raise AssertionError("exchange not ready")
                assert int(peer.logon[34]) == received + 1, (received, peer.logon)
                for expected in (received + 2, received + 3):
                    definition = peer.receive()
                    assert definition[35] == "d" and int(definition[34]) == expected
                peer.send("1", [(112, stop)])
                reply = peer.receive()
                assert reply.get(112) == stop and int(reply[34]) == received + 4, reply
                report = peer.order(stop, "1", "1", "100")
                assert report[150] == "0" and int(report[34]) == received + 5, report
                sent, received = peer.seq, int(report[34])
                if stop == "quit":
                    peer.close()
                    proc.communicate("quit\n", timeout=5)
                else:
                    getattr(proc, stop)()
                    proc.wait(timeout=5)
                    peer.socket.close()
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
        print("PASS: FIX restart after SIGTERM and SIGKILL, Logon 1/6/11, independent inbound sequence")


if __name__ == "__main__":
    check_restart(ROOT / "target/debug/exchange")
