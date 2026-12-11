import json
import sqlite3
import tempfile
import time
import unittest
from pathlib import Path

import research_queue as q


class ResearchQueueTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.db = q.connect(Path(self.tmp.name) / "queue.sqlite3")

    def tearDown(self):
        self.db.close(); self.tmp.cleanup()

    def test_duplicate_enqueue_is_idempotent(self):
        h = {"task_id": "fixed", "interval": 4, "window_days": 5}
        self.assertEqual(q.enqueue(self.db, h), "fixed")
        self.assertEqual(q.enqueue(self.db, h), "fixed")
        self.assertEqual(self.db.execute("select count(*) from research_tasks").fetchone()[0], 1)

    def test_only_one_task_can_be_running(self):
        q.enqueue(self.db, {"task_id": "a"})
        q.enqueue(self.db, {"task_id": "b"})
        self.assertIsNotNone(q.claim(self.db, "w1"))
        self.assertIsNone(q.claim(self.db, "w2"))

    def test_expired_lease_is_recovered(self):
        q.enqueue(self.db, {"task_id": "a"})
        row = q.claim(self.db, "w1")
        self.db.execute("update research_tasks set lease_until=? where task_id='a'", (int(time.time()) - 1,)); self.db.commit()
        self.assertEqual(q.recover(self.db, int(time.time())), 1)
        # Recovery applies backoff; it must not hot-loop a failed task.
        self.assertIsNone(q.claim(self.db, "w2"))
        self.db.execute("update research_tasks set next_attempt_at=0 where task_id='a'"); self.db.commit()
        self.assertIsNotNone(q.claim(self.db, "w2"))

    def test_result_and_error_are_persistent(self):
        q.enqueue(self.db, {"task_id": "a"}); q.claim(self.db, "w")
        q.update(self.db, "a", .5); q.finish(self.db, "a", "completed", {"pnl": 1})
        row = self.db.execute("select * from research_tasks where task_id='a'").fetchone()
        self.assertEqual(json.loads(row["result_json"])["pnl"], 1)
        self.assertEqual(row["status"], "completed")


if __name__ == "__main__":
    unittest.main()
