"""Use separate mark, collect and poll processes, retaining only their files."""
import json
import os
import subprocess
import sys
import time
import unittest
from pathlib import Path

import test_watch


class ColdStart(unittest.TestCase):
    setUp = test_watch.TestWatch.setUp
    mark = test_watch.TestWatch.mark
    poll = test_watch.TestWatch.poll
    events = test_watch.TestWatch.events

    def probe(self, wal=50, system="111", generation="a", age=0, gap=False):
        check = self.folder / "check"
        self.conf["max_age_seconds"]["check"] = 180
        self.collector.write_text(json.dumps({
            "disk": str(self.folder), "jobs": {"check": str(check), "nightly": str(self.job)}
        }))
        record = {"system": system, "generation": generation * 32,
                  "through": f"00000001{wal:016X}"}
        proof = self.folder / "proof"
        proof.write_text(json.dumps({"gap": "missing"} if gap else record))
        check.with_suffix(".start").write_text(str(int(time.time()) - age))
        subprocess.run(
            [sys.executable, test_watch.SCRIPT, "mark", str(check), "check"],
            env=dict(os.environ, EMBRYO_CONTINUITY=str(proof),
                     SERVICE_RESULT="exit-code" if gap else "success",
                     EXIT_STATUS="76" if gap else "0"), check=True)
        self.poll()

    def state(self):
        return json.loads(Path(self.conf["state"]).read_text())

    def cold(self, stale, **candidate):
        failures = []
        if stale:
            self.probe(age=400)
            failures.append(("archive", "failure"))
        self.probe(gap=True)
        failures.append(("archive_gap", "failure"))
        self.assertEqual(self.events(), failures)
        self.probe(**candidate)
        self.assertEqual(self.events(), failures)
        self.poll()
        self.probe(55, generation="c")
        self.assertEqual(self.events(), failures)
        self.assertTrue(self.state()["active"]["archive_gap"])
        self.assertNotIn("archive_proof", self.state())

    def test_stale_gap_same(self):
        self.cold(True)

    def test_first_gap_same(self):
        self.cold(False)

    def test_unrelated_lower(self):
        self.cold(True, system="222", generation="b", wal=49)

    def test_unaccepted_probe_is_no_boundary(self):
        self.probe(gap=True)
        self.probe(50, generation="b", age=5)
        self.assertNotIn("archive_proof", self.state())
        path = self.folder / "check"
        for _ in range(2):
            subprocess.run([sys.executable, test_watch.SCRIPT, "mark", str(path), "check"],
                           env=dict(os.environ, SERVICE_RESULT="exit-code", EXIT_STATUS="1"),
                           check=True)
        self.poll()
        check, state = self.events()[-1]
        self.assertEqual((check, state), ("archive", "failure"))
        reason = self.server.events[-1][0]["reason"]
        self.assertIn("unknown", reason)
        self.assertNotIn("minutes", reason)

    def test_first_failure_without_accepted_boundary(self):
        def fail_once():
            subprocess.run([sys.executable, test_watch.SCRIPT, "mark",
                            str(self.folder / "check"), "check"],
                           env=dict(os.environ, SERVICE_RESULT="exit-code", EXIT_STATUS="1"),
                           check=True)
            self.poll()

        self.probe(50, age=5)
        state = Path(self.conf["state"])
        known = state.read_text()
        fail_once()
        self.assertEqual(self.events(), [])
        # The same report, but this monitor is new, or what it accepted is too old.
        state.unlink()
        self.poll()
        self.assertEqual(self.events(), [("archive", "failure")])
        self.assertIn("unknown", self.server.events[-1][0]["reason"])
        old = json.loads(known)
        old["archive_proof"]["safe_since"] -= 10 * self.conf["max_age_seconds"]["check"]
        state.write_text(json.dumps(old))
        self.poll()
        self.assertEqual(self.events(), [("archive", "failure")] * 2)

    def test_gap_found_by_backup(self):
        backup = self.folder / "backup"
        self.probe(50, age=20)
        jobs = json.loads(self.collector.read_text())
        jobs["jobs"]["backup"] = str(backup)
        def finish(code):
            subprocess.run([sys.executable, test_watch.SCRIPT, "mark", str(backup), "backup"],
                           env=dict(os.environ, EXIT_STATUS=str(code),
                                    SERVICE_RESULT="success" if not code else "exit-code"),
                           check=True)
            self.collector.write_text(json.dumps(jobs))
            self.conf["max_age_seconds"]["backup"] = 3600
            self.poll()

        finish(0)
        self.assertEqual(self.events(), [])
        finish(76)
        self.assertEqual(self.events(), [("archive_gap", "failure"), ("backup", "failure")])
        # A good check from before that backup must not clear it.
        self.poll()
        self.assertTrue(self.state()["active"]["archive_gap"])
        # A check that began later, on the replacement, does.
        record = json.loads(backup.read_text())
        record["time"] -= 10
        backup.write_text(json.dumps(record))
        self.probe(55, generation="b", age=0)
        self.collector.write_text(json.dumps(jobs))
        self.poll()
        self.assertFalse(self.state()["active"]["archive_gap"])
        # The backup's old record stays until the next day and must not open it again.
        path = self.folder / "check"
        good = path.read_text()
        for after in (dict(SERVICE_RESULT="exit-code", EXIT_STATUS="1"),
                      dict(SERVICE_RESULT="exit-code", EXIT_STATUS="75")):
            path.write_text(good)
            subprocess.run([sys.executable, test_watch.SCRIPT, "mark", str(path), "check"],
                           env=dict(os.environ, **after), check=True)
            self.poll()
            self.assertFalse(self.state()["active"]["archive_gap"])
        self.probe(56, generation="b")
        self.collector.write_text(json.dumps(jobs))
        self.poll()
        self.assertFalse(self.state()["active"]["archive_gap"])
        # A new gap found by a later backup counts.
        finish(76)
        self.assertTrue(self.state()["active"]["archive_gap"])

    def attest(self, expected=0):
        run = subprocess.run([
            sys.executable, test_watch.SCRIPT, "reestablish", str(self.folder / "monitor.json"),
            "111", "b" * 32, "000000010000000000000034", "--restored-and-reconciled"
        ], capture_output=True)
        self.assertEqual(run.returncode, expected)

    def test_verified_replacement(self):
        self.probe(gap=True)
        self.attest()
        self.probe(53, generation="b", age=10)
        self.probe(52, generation="b")
        self.probe(53, generation="c")
        self.probe(53, generation="b", system="222")
        self.assertEqual(self.events(), [("archive_gap", "failure")])
        self.assertNotIn("archive_proof", self.state())
        time.sleep(1.1)
        self.probe(53, generation="b")
        self.poll()
        self.assertEqual(self.events(), [("archive_gap", "failure"), ("archive_gap", "recovery")])
        self.assertNotIn("verified_replacement", self.state())
        self.assertEqual(self.state()["archive_proof"]["through"], "000000010000000000000035")

    def test_new_gap_revokes_attestation(self):
        self.probe(gap=True)
        self.attest()
        self.probe(gap=True)
        self.assertNotIn("verified_replacement", self.state())
        self.probe(53, generation="b")
        self.assertEqual(self.events(), [("archive_gap", "failure")])

    def test_no_override_of_established_proof(self):
        self.probe()
        self.probe(gap=True)
        self.attest(expected=1)
        self.assertNotIn("verified_replacement", self.state())

    def test_established(self):
        self.probe()
        self.probe(gap=True)
        self.probe(49, generation="b")
        self.probe(51, generation="b", system="222")
        self.probe(51)
        self.assertEqual(self.events(), [("archive_gap", "failure")])
        self.probe(51, generation="b")
        self.poll()
        self.assertEqual(self.events(), [("archive_gap", "failure"), ("archive_gap", "recovery")])


if __name__ == "__main__":
    unittest.main()
