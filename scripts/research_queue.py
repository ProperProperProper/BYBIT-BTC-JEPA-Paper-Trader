#!/usr/bin/env python3
"""Durable, single-active-task queue for bounded JEPA research hypotheses.

The queue is deliberately independent of the GUI and live-order adapters.  It
uses SQLite transactions so a crash between claim and completion can be
recovered without creating a second active backtest.
"""
from __future__ import annotations

import argparse
import json
import os
import sqlite3
import sys
import time
import uuid
from pathlib import Path

MAX_ATTEMPTS = 3
LEASE_SECONDS = 30 * 60
BACKOFF_SECONDS = (30, 120, 600)
ALLOWED_HYPOTHESIS_KEYS = {
    "task_id", "symbol", "interval", "window_days", "kind", "max_candidates",
    "causal", "paper_only", "entry_family", "exit_model", "direction", "reason",
}


def connect(path: Path) -> sqlite3.Connection:
    path.parent.mkdir(parents=True, exist_ok=True)
    db = sqlite3.connect(path, timeout=30)
    db.row_factory = sqlite3.Row
    db.execute("PRAGMA busy_timeout=30000")
    db.execute("PRAGMA journal_mode=WAL")
    db.executescript(
        """
        CREATE TABLE IF NOT EXISTS research_tasks (
          task_id TEXT PRIMARY KEY,
          hypothesis_json TEXT NOT NULL,
          status TEXT NOT NULL CHECK(status IN ('queued','running','completed','failed')),
          attempts INTEGER NOT NULL DEFAULT 0,
          progress REAL NOT NULL DEFAULT 0,
          worker_id TEXT,
          created_at INTEGER NOT NULL,
          updated_at INTEGER NOT NULL,
          lease_until INTEGER,
          next_attempt_at INTEGER NOT NULL DEFAULT 0,
          result_json TEXT,
          error_text TEXT
        );
        CREATE INDEX IF NOT EXISTS research_tasks_status_idx
          ON research_tasks(status, created_at);
        CREATE UNIQUE INDEX IF NOT EXISTS one_running_task
          ON research_tasks(status) WHERE status='running';
        CREATE TABLE IF NOT EXISTS research_task_events (
          id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL,
          event TEXT NOT NULL, detail_json TEXT NOT NULL, created_at INTEGER NOT NULL
        );
        """
    )
    # Additive migration for databases created by the first queue version.
    columns = {r[1] for r in db.execute("PRAGMA table_info(research_tasks)")}
    if "next_attempt_at" not in columns:
        db.execute("ALTER TABLE research_tasks ADD COLUMN next_attempt_at INTEGER NOT NULL DEFAULT 0")
        db.commit()
    return db


def _event(db, task_id: str, name: str, detail: object) -> None:
    db.execute("INSERT INTO research_task_events(task_id,event,detail_json,created_at) VALUES(?,?,?,?)",
               (task_id, name, json.dumps(detail, sort_keys=True), int(time.time())))


def _validate(hypothesis: dict) -> None:
    unknown = set(hypothesis) - ALLOWED_HYPOTHESIS_KEYS
    if unknown:
        raise ValueError(f"unsupported hypothesis fields: {sorted(unknown)}")
    if len(json.dumps(hypothesis).encode()) > 16_384:
        raise ValueError("hypothesis exceeds bounded size")
    if hypothesis.get("symbol", "BTCUSDT") != "BTCUSDT":
        raise ValueError("research queue is restricted to BTCUSDT")
    if hypothesis.get("interval", 4) != 4 or hypothesis.get("window_days", 5) != 5:
        raise ValueError("research queue requires 4-minute, five-day tasks")
    if hypothesis.get("paper_only", True) is not True or hypothesis.get("causal", True) is not True:
        raise ValueError("research tasks must be causal and paper-only")
    if int(hypothesis.get("max_candidates", 200_000)) > 200_000:
        raise ValueError("candidate bound exceeded")


def recover(db: sqlite3.Connection, now: int) -> int:
    cur = db.execute(
        """UPDATE research_tasks SET status='queued', worker_id=NULL, lease_until=NULL,
         updated_at=?, next_attempt_at=?, error_text=COALESCE(error_text,'') || ?
         WHERE status='running' AND (lease_until IS NULL OR lease_until < ?) AND attempts < ?""",
        (now, now + BACKOFF_SECONDS[0], "\nrecovered expired lease", now, MAX_ATTEMPTS),
    )
    for row in db.execute("SELECT task_id FROM research_tasks WHERE status='queued' AND error_text LIKE '%recovered expired lease%' AND updated_at=?", (now,)):
        _event(db, row[0], "recovered", {"backoff_seconds": BACKOFF_SECONDS[0]})
    db.commit()
    return cur.rowcount


def enqueue(db: sqlite3.Connection, hypothesis: dict) -> str:
    _validate(hypothesis)
    # A stable hypothesis key makes retries/idempotent scheduler calls safe.
    task_id = hypothesis.get("task_id") or "jepa-" + uuid.uuid4().hex
    payload = dict(hypothesis)
    payload["task_id"] = task_id
    now = int(time.time())
    db.execute(
        """INSERT OR IGNORE INTO research_tasks(task_id,hypothesis_json,status,created_at,updated_at)
         VALUES(?,?, 'queued', ?, ?)""",
        (task_id, json.dumps(payload, sort_keys=True), now, now),
    )
    _event(db, task_id, "enqueued", hypothesis)
    db.commit()
    return task_id


def claim(db: sqlite3.Connection, worker_id: str) -> sqlite3.Row | None:
    now = int(time.time())
    recover(db, now)
    db.execute("BEGIN IMMEDIATE")
    if db.execute("SELECT 1 FROM research_tasks WHERE status='running' LIMIT 1").fetchone():
        db.rollback()
        return None
    row = db.execute(
        """SELECT * FROM research_tasks WHERE status='queued' AND attempts < ?
         AND next_attempt_at<=? ORDER BY created_at LIMIT 1""", (MAX_ATTEMPTS, now)
    ).fetchone()
    if row is None:
        db.rollback()
        return None
    db.execute(
        """UPDATE research_tasks SET status='running', attempts=attempts+1,
         worker_id=?, progress=0, updated_at=?, lease_until=? WHERE task_id=? AND status='queued'""",
        (worker_id, now, now + LEASE_SECONDS, row["task_id"]),
    )
    _event(db, row["task_id"], "claimed", {"worker": worker_id, "attempt": row["attempts"] + 1})
    db.commit()
    return db.execute("SELECT * FROM research_tasks WHERE task_id=?", (row["task_id"],)).fetchone()


def update(db: sqlite3.Connection, task_id: str, progress: float) -> None:
    now = int(time.time())
    db.execute(
        """UPDATE research_tasks SET progress=?, updated_at=?, lease_until=?
         WHERE task_id=? AND status='running'""",
        (max(0.0, min(1.0, progress)), now, now + LEASE_SECONDS, task_id),
    )
    _event(db, task_id, "progress", {"progress": max(0.0, min(1.0, progress))})
    db.commit()


def finish(db: sqlite3.Connection, task_id: str, status: str, value: object) -> None:
    if status not in ("completed", "failed"):
        raise ValueError(status)
    now = int(time.time())
    field = "result_json" if status == "completed" else "error_text"
    attempts = db.execute("SELECT attempts FROM research_tasks WHERE task_id=?", (task_id,)).fetchone()[0]
    next_attempt = now + BACKOFF_SECONDS[min(max(attempts - 1, 0), len(BACKOFF_SECONDS) - 1)] if status == "failed" else 0
    db.execute(
        f"""UPDATE research_tasks SET status=?, progress=?, updated_at=?, lease_until=NULL,
            next_attempt_at=?, {field}=? WHERE task_id=? AND status='running'""",
        (status, 1.0 if status == "completed" else 0.0,
         now, next_attempt, json.dumps(value, sort_keys=True) if status == "completed" else str(value), task_id),
    )
    _event(db, task_id, status, value)
    db.commit()


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("--db", type=Path, required=True)
    sub = p.add_subparsers(dest="command", required=True)
    e = sub.add_parser("enqueue"); e.add_argument("hypothesis")
    c = sub.add_parser("claim"); c.add_argument("worker")
    u = sub.add_parser("progress"); u.add_argument("task_id"); u.add_argument("progress", type=float)
    f = sub.add_parser("finish"); f.add_argument("task_id"); f.add_argument("status", choices=("completed", "failed")); f.add_argument("value")
    sub.add_parser("recover")
    args = p.parse_args()
    db = connect(args.db)
    if args.command == "enqueue":
        print(enqueue(db, json.loads(args.hypothesis)))
    elif args.command == "claim":
        row = claim(db, args.worker)
        print(json.dumps(dict(row)) if row else "")
    elif args.command == "progress":
        update(db, args.task_id, args.progress)
    elif args.command == "finish":
        finish(db, args.task_id, args.status, args.value)
    else:
        print(recover(db, int(time.time())))
    return 0


if __name__ == "__main__":
    sys.exit(main())
