"""Small control-flow tests. The shell tests use real PostgreSQL and pgBackRest."""
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch

guard = runpy.run_path(str(Path(__file__).with_name("run")))
main = guard["main"]
Gap = guard["Gap"]


def segment(n):
    return f"0000000100000000{n:08X}"


class Guard(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.archive = {"max": segment(3), "id": "18-1"}
        settings = patch.dict(
            main.__globals__,
            HOME=root,
            STATE=root / "state",
            POLICY=root / "policy",
            leader=lambda: ("123", segment(3)),
            repository=lambda: ({"db": [{"system-id": 123}]}, self.archive),
            back=lambda *args: "\n".join(segment(i) + "-" + "a" * 40 for i in (2, 3)),
        )
        settings.start()
        self.addCleanup(settings.stop)
        self.initial = dict(system="123", through=segment(2), floor=segment(1), generation="old")
        guard["save"](self.initial)

    def test_discard_requires_explicit_consent(self):
        policy = main.__globals__["POLICY"]
        option = guard["queue_option"]
        self.assertEqual(option(), "--reset-archive-push-queue-max")
        for bad in ("", "discard-above 32MiB", "discard-above 0MiB ACCEPT-RECOVERY-GAPS"):
            policy.write_text(bad)
            with self.assertRaises(ValueError):
                option()
        policy.write_text("discard-above 32MiB ACCEPT-RECOVERY-GAPS")
        self.assertEqual(option(), "--archive-push-queue-max=32MiB")
        policy.write_text("keep")
        self.assertEqual(option(), "--reset-archive-push-queue-max")

    def test_no_progress_does_not_refresh_proof_or_require_repair(self):
        self.archive["max"] = segment(2)
        with self.assertRaises(RuntimeError):
            main(["check"])
        self.assertEqual(guard["read"](), self.initial)
        self.archive["max"] = segment(3)
        self.assertEqual(main(["check"]), 0)
        self.assertEqual(guard["read"]()["through"], segment(3))

    def test_leader_changed_during_probe(self):
        roles = iter([("123", segment(3)), ("456", segment(4))])
        with patch.dict(main.__globals__, leader=lambda: next(roles)):
            with self.assertRaises(Gap):
                main(["check"])
        self.assertIn("gap", guard["read"]())

    def test_older_object_loss_found_before_next_backup(self):
        full = {"database": {"id": 1}, "type": "full", "archive": {"start": segment(1)}}
        info = {"db": [{"id": 1}], "backup": [full]}
        with self.assertRaises(Gap):
            guard["history"](info, self.archive, self.initial)
        self.assertIn("gap", guard["read"]())

    def test_drop_during_confirmation_wins(self):
        guard["save"]({"gap": "new"})
        with self.assertRaises(RuntimeError):
            guard["save"]({"through": segment(4)}, self.initial)
        self.assertEqual(guard["read"](), {"gap": "new"})


if __name__ == "__main__":
    unittest.main()
