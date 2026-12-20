import unittest
import rc_soak as soak


class SoakTest(unittest.TestCase):
    def rows(self):
        return [dict(elapsed=i*10, threads=5, rss=20_000_000, fds=20,
                     cpu_ns=i*100, pending=128 if i == 6 else 0, claimed=0,
                     done=i*10 + (128 if i > 6 else 0),
                     sent=i*10 + (128 if i >= 6 else 0), db=200*i, wal=0)
                for i in range(1, 721)]

    def test_gate(self):
        soak.validate(self.rows())
        for key, value in dict(elapsed=7199, threads=6, rss=200_000_000,
                               cpu_ns=0, fds=200, db=10**9, wal=10**9,
                               done=0, pending=1, claimed=1).items():
            with self.subTest(key=key), self.assertRaises(ValueError):
                rows = self.rows()
                rows[-1][key] = value
                soak.validate(rows)

    def test_missing_or_no_backlog(self):
        with self.assertRaises(ValueError):
            soak.validate(self.rows()[:-1])
        rows = self.rows()
        rows[5].update(pending=0, done=188)
        with self.assertRaises(ValueError):
            soak.validate(rows)

    def test_shutdown(self):
        soak.check_exit(0, 1, True)
        for args in [(1, 1, True), (0, 31, True), (0, 1, False)]:
            with self.assertRaises(ValueError):
                soak.check_exit(*args)
