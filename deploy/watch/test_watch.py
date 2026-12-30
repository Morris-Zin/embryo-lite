"""Exercise the actual HTTP sender and separate poll/collector processes on loopback."""

import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest.mock import patch

import exposure
import watch

SCRIPT = str(Path(__file__).with_name("watch.py").resolve())


class Recipient(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_response(self.server.health)
        self.end_headers()

    def do_POST(self):
        event = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.events.append((event, self.headers["Idempotency-Key"]))
        self.send_response(self.server.delivery)
        self.end_headers()


class TestWatch(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.folder = Path(temp.name)
        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Recipient)
        self.server.events = []
        self.server.health = self.server.delivery = 200
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        url = f"http://127.0.0.1:{self.server.server_port}"
        self.job = self.folder / "nightly"
        self.collector = self.folder / "collector.json"
        self.collector.write_text(
            json.dumps({"disk": str(self.folder), "jobs": {"nightly": str(self.job)}})
        )
        self.conf = {
            "site": "test",
            "state": str(self.folder / "state"),
            "health": url + "/health",
            "notify": url + "/notify",
            "collect": [sys.executable, SCRIPT, "collect", str(self.collector)],
            "min_free_percent": 0.01,
            "max_age_seconds": {"nightly": 3600},
        }
        self.mark()

    def mark(self, result="success", destination="local:mock"):
        subprocess.run(
            [sys.executable, SCRIPT, "mark", str(self.job), "nightly"],
            check=True,
            env=dict(os.environ, SERVICE_RESULT=result, EMBRYO_COPY_TO=destination),
        )

    def poll(self, code=0):
        conf = self.folder / "monitor.json"
        conf.write_text(json.dumps(self.conf))
        run = subprocess.run([sys.executable, SCRIPT, "poll", str(conf)], check=False)
        self.assertEqual(run.returncode, code)

    def events(self):
        for e, key in self.server.events:
            self.assertEqual(e["id"], key)
        return [(e["check"], e["state"]) for e, _ in self.server.events]

    def incident(self, check, fail, recover):
        self.poll()
        fail()
        self.poll()
        self.poll()
        recover()
        self.poll()
        self.poll()
        self.assertEqual(self.events(), [(check, "failure"), (check, "recovery")])

    def test_bad_http(self):
        for error in (
            http.client.BadStatusLine("bad"),
            http.client.IncompleteRead(b""),
        ):
            with patch.object(watch, "request", side_effect=error):
                self.assertEqual(
                    watch.observations(self.conf)["server"], "health check failed"
                )
                self.assertEqual(watch.poll(self.conf, Path(self.conf["state"])), 1)
        self.poll()
        self.assertEqual(self.events(), [("server", "failure"), ("server", "recovery")])

    def test_server(self):
        self.incident(
            "server",
            lambda: setattr(self.server, "health", 503),
            lambda: setattr(self.server, "health", 200),
        )

    def test_failed_backup_or_copy(self):
        self.incident("backup", lambda: self.mark("exit-code"), self.mark)

    def test_copy_disabled(self):
        self.incident("backup", lambda: self.mark(destination=""), self.mark)

    def test_late_backup(self):
        def late():
            self.job.write_text(
                json.dumps({"ok": True, "time": int(time.time()) - 4000})
            )

        self.incident("backup", late, self.mark)

    def test_disk(self):
        # Cross a configured byte threshold on the real test filesystem without filling it.
        self.incident(
            "disk",
            lambda: self.conf.update(min_free_bytes=2**62),
            lambda: self.conf.update(min_free_bytes=0),
        )

    def test_archive_and_standby(self):
        probe = self.folder / "check"
        self.conf["max_age_seconds"]["check"] = 180
        self.collector.write_text(
            json.dumps(
                {
                    "disk": str(self.folder),
                    "jobs": {"nightly": str(self.job), "check": str(probe)},
                }
            )
        )

        proof = self.folder / "continuity"
        def probe_at(t, result="success", code="0"):
            proof.write_text(json.dumps({"through": f"{int(t * 1000):024X}", "system": "123", "generation": "a" * 32}))
            watch.save(probe.with_suffix(".start"), int(t))
            with patch.dict(os.environ, SERVICE_RESULT=result, EXIT_STATUS=code, EMBRYO_CONTINUITY=str(proof)):
                watch.mark(probe, "check")

        probe_at(time.time())
        self.poll()
        probe_at(time.time() - 400)
        self.poll()
        probe_at(time.time(), code="75")
        self.assertTrue(json.loads(probe.read_text())["standby"])
        self.poll()
        probe_at(time.time(), result="exit-code", code="1")
        self.poll()
        self.assertIn("minutes", self.server.events[0][0]["reason"])
        probe_at(time.time())
        self.poll()
        self.assertEqual(
            self.events(), [("archive", "failure"), ("archive", "recovery")]
        )

    def test_two_probes_and_gap(self):
        probe = self.folder / "check"
        proof = self.folder / "continuity"
        wal = "00000001000000000000001A"
        def boundary(number, generation="a", system="123"):
            proof.write_text(json.dumps({"through": f"00000001{number:016X}", "system": system,
                                         "generation": generation * 32}))

        boundary(26)
        self.conf["max_age_seconds"]["check"] = 180
        self.collector.write_text(json.dumps({
            "disk": str(self.folder), "jobs": {"nightly": str(self.job), "check": str(probe)}
        }))

        def finish(code):
            watch.save(probe.with_suffix(".start"), int(time.time()))
            result = "success" if code == 0 else "exit-code"
            with patch.dict(os.environ, SERVICE_RESULT=result, EXIT_STATUS=str(code),
                            EMBRYO_CONTINUITY=str(proof)):
                watch.mark(probe, "check")
            self.poll()

        finish(0)
        self.assertEqual(json.loads(Path(self.conf["state"]).read_text())["archive_proof"]["through"], wal)
        finish(1)
        self.poll()
        self.poll()
        boundary(27)
        finish(0)
        finish(1)
        self.assertEqual(self.events(), [])
        finish(1)
        self.poll()
        self.assertEqual(self.events(), [("archive", "failure")])
        proof.write_text(json.dumps({"gap": "detected"}))
        finish(76)
        finish(0)  # raw pgBackRest success alone cannot clear a recorded loss
        self.assertEqual(self.events()[-1], ("archive_gap", "failure"))
        self.assertEqual(len(self.events()), 2)
        boundary(27)
        finish(0)
        boundary(28)
        finish(0)
        boundary(29, "b", "234")
        finish(0)
        self.assertEqual(len(self.events()), 2)
        boundary(30, "b")
        finish(0)
        self.assertEqual(set(self.events()[2:]), {("archive_gap", "recovery"), ("archive", "recovery")})
        finish(76)
        self.assertEqual(self.events()[-1], ("archive_gap", "failure"))

    def test_repeated_proof_after_missing_report(self):
        state = {"active": {"archive": True}, "archive_proof": {
            "through": f"{25:024X}", "system": "123",
            "generation": "a" * 32, "safe_since": 100,
        }}
        stale = dict(state["archive_proof"])
        self.assertFalse(watch.advance(state, stale))
        self.assertTrue(watch.advance(state, dict(stale, through=f"{26:024X}", safe_since=110)))
        self.assertFalse(watch.advance(state, stale))
        self.assertEqual(state["archive_proof"]["through"], f"{26:024X}")

    def test_exposure(self):
        rows = [
            {"key": key, "confirmed_at": "2026-01-01T00:0" + minute + ":00+00:00"}
            for key, minute in [("a", "1"), ("b", "3"), ("b", "4"), ("c", "8")]
        ]
        self.assertEqual(
            exposure.exposure(
                rows,
                exposure.utc("2026-01-01T00:03:00+00:00"),
                exposure.utc("2026-01-01T00:08:00+00:00"),
            ),
            (5, 2),
        )

    def test_journal_needs_its_header(self):
        path = self.folder / "journal.csv"
        ask = [sys.executable, SCRIPT.replace("watch.py", "exposure.py"), str(path),
               "2026-01-01T12:00:00+00:00", "2026-01-01T12:05:00+00:00"]
        for text in ("", "transaction-a,2026-01-01T12:02:00+00:00\n",
                     "key,key,confirmed_at\na,x,2026-01-01T12:02:00+00:00\n"):
            path.write_text(text)
            self.assertNotEqual(subprocess.run(ask, capture_output=True).returncode, 0)
        path.write_text("key,confirmed_at\n")
        self.assertIn(b"0 distinct", subprocess.run(ask, capture_output=True, check=True).stdout)
        path.write_text("key,confirmed_at\ntransaction-a,2026-01-01T12:02:00+00:00\n")
        self.assertIn(b"1 distinct", subprocess.run(ask, capture_output=True, check=True).stdout)

    def test_collect_full(self):
        with patch("shutil.disk_usage") as usage:
            usage.return_value.total, usage.return_value.free = 100, 2
            self.assertEqual(watch.collect("/", {})["free"], 2)

    def test_no_clear_on_silence(self):
        self.mark("exit-code")
        self.poll()
        command = self.conf["collect"]
        self.conf["collect"] = ["/missing-collector"]
        self.poll()
        self.poll()
        self.assertEqual(
            self.events(), [("backup", "failure"), ("telemetry", "failure")]
        )
        self.conf["collect"] = command
        self.mark()
        self.poll()
        self.assertEqual(
            self.events()[-2:], [("telemetry", "recovery"), ("backup", "recovery")]
        )

    def test_delivery_retry_preserves_order_and_id(self):
        self.server.health = self.server.delivery = 503
        self.poll(code=1)
        self.server.health = self.server.delivery = 200
        self.poll()
        self.assertEqual(
            self.events(),
            [("server", "failure"), ("server", "failure"), ("server", "recovery")],
        )
        ids = [key for _, key in self.server.events]
        self.assertEqual(ids[0], ids[1])
        self.assertNotEqual(ids[1], ids[2])


if __name__ == "__main__":
    unittest.main()
