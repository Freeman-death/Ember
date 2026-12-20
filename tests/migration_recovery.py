"""Black-box, offline migration acceptance. Run after cargo build --release --locked:

EMBER_V020=/path/to/verified/published/ember CARGO_TARGET_DIR=target \
    python3 tests/migration_recovery.py -v

The crash barrier exists only in each disposable SQLite fixture. No special
build, application environment switch or production failure path is needed.
"""

from contextlib import closing
from hashlib import sha256
import json
import os
from pathlib import Path
import shutil
import signal
import sqlite3
import subprocess
import tempfile
import time
import unittest


OLD = Path(os.environ["EMBER_V020"]).resolve(strict=True)
RELEASE = (Path(os.environ["CARGO_TARGET_DIR"]) / "release/ember").resolve(strict=True)
SQL = Path(__file__).resolve().parents[1] / "src/migrations"
MARK = b"w1_uncommitted_migration_frame"


def digest(path):
    return sha256(path.read_bytes()).hexdigest()


class MigrationRecovery(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.data = self.root / "live"
        self.db = self.data / "db"
        self.assertEqual(self.cli(OLD, "--version").stdout.strip(), "ember 0.2.0")
        self.cli(OLD, "--fake", "--once", "migration witness")
        self.thread = json.loads((self.data / "settings.json").read_text())["thread_id"]
        with closing(sqlite3.connect(self.db)) as conn:
            self.messages = conn.execute("SELECT * FROM messages ORDER BY ord").fetchall()
        self.assertTrue(self.messages)
        self.assertEqual({row[0] for row in self.messages}, {self.thread})
        self.assertIn("migration witness", str(self.messages))
        self.original = self.snapshot(4)

    def command(self, exe, *args):
        env = {"HOME": str(self.root), "EMBER_DATA_DIR": str(self.data),
               "EMBER_DB": str(self.db), "EMBER_FAKE_MODEL": "1"}
        return subprocess.Popen([exe, *args], cwd=self.root, env=env, text=True,
                                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE)

    def cli(self, exe, *args, status=0):
        with self.command(exe, *args) as child:
            try:
                out, err = child.communicate(timeout=30)
            finally:
                child.kill()
        self.assertEqual(child.returncode, status, (out, err))
        return subprocess.CompletedProcess(child.args, status, out, err)

    def snapshot(self, last, corrupt=False):
        with closing(sqlite3.connect(self.db)) as conn:
            self.assertEqual(conn.execute("PRAGMA integrity_check").fetchall(), [("ok",)])
            self.assertEqual(conn.execute("PRAGMA foreign_key_check").fetchall(), [])
            self.assertEqual(conn.execute("SELECT * FROM messages ORDER BY ord").fetchall(),
                             self.messages)
            rows = conn.execute("SELECT version, checksum FROM schema_migrations ORDER BY version")
            expected = []
            for version in range(1, last + 1):
                path, = SQL.glob(f"{version:04}_*.sql")
                expected.append((version, "bad" if corrupt and version == 4 else digest(path)))
            self.assertEqual(rows.fetchall(), expected)
            return "\n".join(conn.iterdump())

    def interrupt(self, version):
        # AFTER INSERT runs after the migration SQL, but before its commit.
        # Spill more than Db::open's 16 MiB cache and hold the transaction
        # open. Only a generated row (not the trigger SQL) contains MARK.
        with closing(sqlite3.connect(self.db)) as conn:
            conn.executescript(f"""
                CREATE TABLE w1_spill(tag TEXT, payload BLOB);
                CREATE TRIGGER w1_migration_barrier AFTER INSERT ON schema_migrations
                WHEN NEW.version = {version} BEGIN
                    INSERT INTO w1_spill
                    WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<8192)
                    SELECT 'w1_uncommitted_' || 'migration_frame', zeroblob(3000) FROM n;
                    WITH RECURSIVE hold(x) AS (
                        VALUES(1) UNION ALL SELECT x+1 FROM hold WHERE x<200000000
                    )
                    SELECT sum(x) FROM hold;
                END;
            """)
        wal = self.data / "db-wal"
        with self.command(RELEASE, "roles", "list") as child:
            try:
                deadline = time.monotonic() + 30
                while not (wal.exists() and MARK in wal.read_bytes()):
                    if child.poll() is not None:
                        self.fail(f"v{version} exited before WAL barrier: {child.communicate()}")
                    self.assertLess(time.monotonic(), deadline, f"v{version} barrier timeout")
                    time.sleep(0.01)
            finally:
                child.kill()
                child.communicate()
        self.assertEqual(child.returncode, -signal.SIGKILL)
        print(f"v{version}: killed during uncommitted WAL spill", flush=True)

    def recover(self, version, table):
        self.interrupt(version)
        self.snapshot(version - 1)
        with closing(sqlite3.connect(self.db)) as conn:
            self.assertEqual(conn.execute("SELECT count(*) FROM w1_spill").fetchone(), (0,))
            self.assertIsNone(conn.execute("SELECT 1 FROM sqlite_master WHERE name=?",
                                           (table,)).fetchone())
            conn.executescript("DROP TRIGGER w1_migration_barrier; DROP TABLE w1_spill;")
        self.cli(RELEASE, "roles", "list")
        upgraded = self.snapshot(20)
        self.assertIn(f"CREATE TABLE {table} ", upgraded)
        for _ in range(2):
            self.cli(RELEASE, "roles", "list")
            self.assertEqual(self.snapshot(20), upgraded)

    def test_interrupt_runs(self):
        self.recover(9, "runs")

    def test_interrupt_claim_generations(self):
        self.recover(20, "event_claim_generations")

    def test_checksum_refusal(self):
        with closing(sqlite3.connect(self.db)) as conn:
            conn.execute("UPDATE schema_migrations SET checksum='bad' WHERE version=4")
            conn.commit()
        before = self.snapshot(4, corrupt=True)
        checksum = digest(self.db)
        result = self.cli(RELEASE, "roles", "list", status=1)
        self.assertIn("migration 4 checksum mismatch; refusing to start", result.stderr)
        self.assertEqual(self.snapshot(4, corrupt=True), before)
        self.assertEqual(digest(self.db), checksum)

    def test_paired_rollback(self):
        # All processes and connections closed. Preserve settings + database
        # together; never point the old reader at the upgraded directory.
        backup = shutil.copytree(self.data, self.root / "backup")
        self.cli(RELEASE, "roles", "list")
        upgraded = self.snapshot(20)
        preserved = self.data.rename(self.root / "upgraded")
        shutil.copytree(backup, self.data)
        self.assertEqual(self.snapshot(4), self.original)
        self.assertIn(self.thread, self.cli(OLD, "--resume").stdout)
        self.assertIn("database: sqlite opens OK", self.cli(OLD, "--doctor").stdout)
        self.assertEqual(self.snapshot(4), self.original)
        self.db = preserved / "db"
        self.assertEqual(self.snapshot(20), upgraded)

    def test_release_has_no_barrier(self):
        binary = RELEASE.read_bytes()
        for marker in (MARK, b"w1_spill", b"w1_migration_barrier"):
            self.assertFalse(marker in binary, f"shipped crash barrier: {marker!r}")


if __name__ == "__main__":
    print(f"old={OLD} sha256={digest(OLD)}\nrelease={RELEASE} sha256={digest(RELEASE)}", flush=True)
    unittest.main()
