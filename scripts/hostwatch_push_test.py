#!/usr/bin/env python3
"""Offline fixture test for hostwatch_push.collect() (no live DB, no network).

Builds a temp Ember-shaped SQLite DB with synthetic message_usage rows and
asserts collect() surfaces the exact sums, populates models[], and applies
the api_calls transition rule (usage row count once rows exist, message-kind
proxy while the table is absent/empty). Run: python3 scripts/hostwatch_push_test.py
"""
import importlib.util
import json
import sqlite3
import sys
import tempfile
import time
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent


def load_pusher():
    spec = importlib.util.spec_from_file_location(
        'hostwatch_push', HERE / 'hostwatch_push.py')
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def build_db(path, with_usage=True):
    now = time.time()
    con = sqlite3.connect(path)
    con.executescript('''
        CREATE TABLE threads (thread_id TEXT PRIMARY KEY, parent_thread_id TEXT);
        CREATE TABLE messages (thread_id TEXT NOT NULL, ord INTEGER NOT NULL,
            dedup_id TEXT NOT NULL, message_json TEXT NOT NULL,
            PRIMARY KEY (thread_id, ord));
        CREATE TABLE jobs (thread_id TEXT NOT NULL, tool_call_id TEXT NOT NULL,
            provider_call_id TEXT, name TEXT NOT NULL,
            created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
            PRIMARY KEY (thread_id, tool_call_id));
    ''')
    con.executemany('INSERT INTO threads VALUES (?, ?)',
                    [('t1', None), ('t2', 't1')])
    kinds = [('t1', 0, 'user'), ('t1', 1, 'assistant'), ('t1', 2, 'tool_call'),
             ('t1', 3, 'tool_result'), ('t1', 4, 'assistant'), ('t1', 5, 'assistant')]
    con.executemany(
        'INSERT INTO messages VALUES (?, ?, ?, ?)',
        [(t, o, f'd{o}', json.dumps({'kind': k, 'content': 'x'}))
         for t, o, k in kinds])
    con.executemany(
        'INSERT INTO jobs VALUES (?, ?, ?, ?, ?, ?)',
        [('t1', 'c1', 'call-1', 'read', int(now) - 50, int(now) - 40),
         ('t1', 'c2', None, 'run_delayed_job', int(now) - 30, int(now) - 20)])
    if with_usage:
        con.execute('''
            CREATE TABLE message_usage (
                thread_id TEXT NOT NULL, ord INTEGER NOT NULL, model TEXT,
                input_tokens INTEGER, output_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER,
                reasoning_tokens INTEGER, cost_usd REAL,
                created_at REAL NOT NULL,
                PRIMARY KEY (thread_id, ord))''')
        con.executemany(
            'INSERT INTO message_usage VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)',
            [('t1', 1, 'model-a', 100, 40, 10, None, 7, 0.5, now - 100),
             ('t1', 3, 'model-a', 200, 60, 20, 5, None, None, now - 90),
             ('t2', 1, 'model-b', 50, 25, 0, None, 3, 0.25, now - 86400),
             ('t1', 99, None, 1000, 10, 5, None, None, 1.5, now - 80)])
    con.commit()
    con.close()
    return now


class CollectTest(unittest.TestCase):
    def run_collect(self, with_usage):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        db_path = Path(tmp.name) / 'ember.db'
        now = build_db(db_path, with_usage=with_usage)
        pusher = load_pusher()
        pusher.DB = db_path
        pusher.STATE = Path(tmp.name) / 'state.json'
        return pusher.collect(now), now

    def test_usage_rows_drive_tokens_models_and_api_calls(self):
        agent, _now = self.run_collect(with_usage=True)
        self.assertEqual(agent['tokens'], {
            'input': 1350, 'output': 135, 'cache_read': 35,
            'cache_write': 5, 'reasoning': 10})
        self.assertEqual(agent['cost'], 2.25)
        # Message-kind proxy would be 4 (3 assistant + 1 tool_call); with
        # usage rows present api_calls must be the exact row count (4).
        self.assertEqual(agent['api_calls'], 4)
        models = {m['model']: m for m in agent['models']}
        self.assertEqual(models['model-a'], {
            'model': 'model-a', 'sessions': 1, 'api_calls': 2,
            'input': 300, 'output': 100, 'cache_read': 30, 'cost': 0.5})
        self.assertEqual(models['model-b']['api_calls'], 1)
        self.assertEqual(models['model-b']['cost'], 0.25)
        self.assertEqual(models[''], {
            'model': '', 'sessions': 1, 'api_calls': 1,
            'input': 1000, 'output': 10, 'cache_read': 5, 'cost': 1.5})
        # NULL-model rows form the '' group, so per-model sums reconcile
        # with the global token / api_call totals.
        self.assertEqual(sum(m['input'] for m in models.values()),
                         agent['tokens']['input'])
        self.assertEqual(sum(m['output'] for m in models.values()),
                         agent['tokens']['output'])
        self.assertEqual(sum(m['api_calls'] for m in models.values()),
                         agent['api_calls'])
        non_zero = [d for d in agent['daily'] if d['input'] or d['output']]
        self.assertEqual(sum(d['input'] for d in non_zero), 1350)
        self.assertEqual(sum(d['output'] for d in non_zero), 135)
        self.assertTrue(any(d['models'] == {
            'model-a': {'input': 300, 'output': 100},
            '': {'input': 1000, 'output': 10}}
            for d in agent['daily']))
        self.assertEqual(agent['sessions'], 2)
        self.assertEqual(agent['messages'], 6)
        self.assertEqual(agent['tool_calls'], 2)
        self.assertEqual(agent['profiles'][0]['tokens'], 1485)

    def test_absent_usage_table_keeps_proxy_and_zero_tokens(self):
        agent, _now = self.run_collect(with_usage=False)
        self.assertEqual(agent['tokens'], {
            'input': 0, 'output': 0, 'cache_read': 0,
            'cache_write': 0, 'reasoning': 0})
        self.assertEqual(agent['models'], [])
        # Proxy: assistant + tool_call kinds = 4 of the 6 messages.
        self.assertEqual(agent['api_calls'], 4)


if __name__ == '__main__':
    unittest.main(verbosity=2)
