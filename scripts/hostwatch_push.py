#!/usr/bin/env python3
"""Push Ember (Rust agent) activity to Hostwatch every minute.

Reads Ember's SQLite store (~/.ember/ember.db, or $EMBER_DB) read-only and
POSTs one sanitized agent report to Hostwatch /api/agents/report, using
Ember-native credentials (~/.config/ember/hostwatch-push.env, override
with $HOSTWATCH_PUSH_ENV; copy an existing Hermes pusher env there or
set the override — this script no longer reads the Hermes home, T17):

    HOSTWATCH_URL=https://hostwatch.freeman.science
    HOSTWATCH_USER=monitor
    HOSTWATCH_PASS=...
    HOSTWATCH_INGEST_TOKEN=...

Only aggregate counts leave the machine — no message content, tool args, or
results are read. Token fields come from Ember's `message_usage` table
(per-call provider-reported usage; fields the provider did not report are
NULL and sum as 0). Messages stored before usage persistence have no rows
and contribute nothing — never estimated or backfilled.

`api_calls` transition: while `message_usage` is empty/absent it is proxied
from stored message kinds (`assistant` + `tool_call`); once usage rows exist
it reports the exact row count. Expect a one-time discontinuity at that
point (the proxy counted pre-feature calls that have no usage rows).
"""
import base64
import json
import os
import sqlite3
import ssl
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

HOME = Path.home()
CONFIG = Path(os.environ.get('HOSTWATCH_PUSH_ENV', HOME / '.config' / 'ember' / 'hostwatch-push.env'))
LOG = HOME / 'Library' / 'Logs' / 'ember-hostwatch-push.log'
STATE = HOME / '.ember' / 'hostwatch-state.json'
DB = Path(os.environ.get('EMBER_DB', HOME / '.ember' / 'ember.db'))
AGENT = {'id': 'ember-agent', 'name': 'Ember Agent', 'role': 'Rust agent · Mac'}
DAYS = 30
ACTIVE_WINDOW = 15 * 60


def setting(name):
    try:
        for line in CONFIG.read_text().splitlines():
            key, _, value = line.partition('=')
            if key.strip() == name:
                return value.strip()
    except OSError:
        pass
    return None


def table_exists(con, name):
    return con.execute(
        "select count(*) from sqlite_master where type='table' and name=?", (name,)
    ).fetchone()[0] > 0


def collect(now):
    con = sqlite3.connect(f'file:{DB}?mode=ro', uri=True, timeout=3)
    try:
        con.execute('pragma query_only=1')
        threads = messages = tool_calls = api_calls = 0
        root_threads = child_threads = 0
        seen = 0.0
        daily_rows = []
        usage_rows = 0
        tok_in = tok_out = cache_read = cache_write = reasoning = 0
        usage_cost = 0.0
        model_rows = []
        usage_day_rows = []
        model_day_rows = []
        if table_exists(con, 'threads'):
            root_threads, child_threads = con.execute('''
                select
                  coalesce(sum(parent_thread_id is null),0),
                  coalesce(sum(parent_thread_id is not null),0)
                from threads''').fetchone()
            threads = root_threads + child_threads
        if table_exists(con, 'messages'):
            messages = con.execute('select count(*) from messages').fetchone()[0]
            # Completed model calls = stored model responses (assistant +
            # tool_call kinds). Interim proxy until per-call usage rows land
            # (ember-usage-persistence), after which api_calls comes from there.
            try:
                api_calls = con.execute('''
                    select coalesce(sum(kind in ('assistant','tool_call')),0)
                    from (select json_extract(message_json,'$.kind') as kind from messages)
                ''').fetchone()[0]
            except sqlite3.Error:
                api_calls = 0
        if table_exists(con, 'jobs'):
            # jobs contribute tool_calls + activity timestamp here; api_calls
            # starts as the message-kind proxy above and is overridden by
            # the exact message_usage row count below once usage rows exist.
            tool_calls, _job_api_calls, seen = con.execute('''
                select count(*),
                       coalesce(sum(provider_call_id is not null),0),
                       coalesce(max(updated_at), max(created_at), 0)
                from jobs''').fetchone()
            daily_rows = con.execute('''
                select cast(created_at / 86400 as integer) as d, count(distinct thread_id)
                from jobs where created_at > ? group by d order by d''',
                (now - DAYS * 86400,)).fetchall()
        if table_exists(con, 'message_usage'):
            # Per-call provider-reported usage. Guarded like the api_calls
            # proxy above: any schema surprise zeroes tokens instead of
            # breaking the push (old DBs simply have no table).
            try:
                (usage_rows, tok_in, tok_out, cache_read, cache_write,
                 reasoning, cost_sum) = con.execute('''
                    select count(*),
                           coalesce(sum(input_tokens),0),
                           coalesce(sum(output_tokens),0),
                           coalesce(sum(cache_read_tokens),0),
                           coalesce(sum(cache_write_tokens),0),
                           coalesce(sum(reasoning_tokens),0),
                           coalesce(sum(cost_usd),0)
                    from message_usage''').fetchone()
                usage_cost = float(cost_sum or 0)
                model_rows = con.execute('''
                    select coalesce(model,''), count(distinct thread_id), count(*),
                           coalesce(sum(input_tokens),0),
                           coalesce(sum(output_tokens),0),
                           coalesce(sum(cache_read_tokens),0),
                           coalesce(sum(cost_usd),0)
                    from message_usage
                    group by model order by sum(coalesce(input_tokens,0)+coalesce(output_tokens,0)) desc limit 12''').fetchall()
                usage_day_rows = con.execute('''
                    select cast(created_at / 86400 as integer) as d,
                           coalesce(sum(input_tokens),0),
                           coalesce(sum(output_tokens),0)
                    from message_usage where created_at > ? group by d order by d''',
                    (now - DAYS * 86400,)).fetchall()
                model_day_rows = con.execute('''
                    select cast(created_at / 86400 as integer) as d, coalesce(model,''),
                           coalesce(sum(input_tokens),0),
                           coalesce(sum(output_tokens),0)
                    from message_usage
                    where created_at > ? group by 1, 2''',
                    (now - DAYS * 86400,)).fetchall()
            except sqlite3.Error:
                usage_rows = 0
                tok_in = tok_out = cache_read = cache_write = reasoning = 0
                usage_cost = 0.0
                model_rows = usage_day_rows = model_day_rows = []
    finally:
        con.close()
    seen = float(seen or 0)
    # Ember messages carry no timestamps and jobs may be empty while the user
    # is chatting: message-count growth since the last push is the activity
    # signal. First run (no state) counts current messages as observed growth.
    try:
        state = json.loads(STATE.read_text())
        prev_messages = state.get('messages')
        prev_seen = float(state.get('seen') or 0)
    except (OSError, ValueError):
        prev_messages, prev_seen = None, 0.0
    if prev_messages is None or messages > prev_messages:
        seen = max(seen, now)
    else:
        seen = max(seen, prev_seen)
    try:
        STATE.parent.mkdir(parents=True, exist_ok=True)
        STATE.write_text(json.dumps({'messages': messages, 'seen': seen}))
    except OSError:
        pass
    # Exact per-call counts once usage rows exist; before that (empty or
    # absent table) keep the assistant+tool_call message-kind proxy.
    if usage_rows:
        api_calls = usage_rows
    buckets = {day: sessions for day, sessions in daily_rows}
    usage_buckets = {day: (day_in, day_out) for day, day_in, day_out in usage_day_rows}
    models_by_day = {}
    for day, model, day_in, day_out in model_day_rows:
        models_by_day.setdefault(day, {})[model] = {'input': day_in, 'output': day_out}
    today = datetime.fromtimestamp(now, timezone.utc).date()
    series = []
    for offset in range(DAYS - 1, -1, -1):
        stamp = int(datetime(today.year, today.month, today.day, tzinfo=timezone.utc).timestamp()) - offset * 86400
        day = stamp // 86400
        day_in, day_out = usage_buckets.get(day, (0, 0))
        series.append({'date': datetime.fromtimestamp(stamp, timezone.utc).strftime('%Y-%m-%d'),
                       'sessions': buckets.get(day, 0), 'input': day_in, 'output': day_out,
                       'models': models_by_day.get(day, {})})
    sources = []
    if root_threads:
        sources.append({'source': 'ember-cli', 'sessions': root_threads})
    if child_threads:
        sources.append({'source': 'subagent', 'sessions': child_threads})
    return {
        'id': AGENT['id'], 'name': AGENT['name'], 'role': AGENT['role'],
        'status': 'active' if seen and now - seen < ACTIVE_WINDOW else 'idle',
        'last_activity': int(seen * 1000) if seen else 0,
        'sessions': threads, 'messages': messages, 'tool_calls': tool_calls,
        'api_calls': api_calls,
        'tokens': {'input': tok_in, 'output': tok_out, 'cache_read': cache_read,
                   'cache_write': cache_write, 'reasoning': reasoning},
        'cost': round(float(usage_cost or 0), 4),
        'models': [{'model': model, 'sessions': sessions, 'api_calls': calls, 'input': tokens_in_m,
                    'output': tokens_out_m, 'cache_read': cache_m, 'cost': round(float(cost_m or 0), 4)}
                   for model, sessions, calls, tokens_in_m, tokens_out_m, cache_m, cost_m in model_rows],
        'sources': sources,
        'profiles': [{'profile': 'default', 'sessions': threads, 'tokens': tok_in + tok_out}],
        'daily': series,
    }


def post(payload):
    url = (setting('HOSTWATCH_URL') or '').rstrip('/') + '/api/agents/report'
    user, password = setting('HOSTWATCH_USER'), setting('HOSTWATCH_PASS')
    token = setting('HOSTWATCH_INGEST_TOKEN')
    if not url.startswith('https://') or not (user and password and token):
        raise SystemExit('Hostwatch push is not configured.')
    request = urllib.request.Request(url, data=json.dumps(payload).encode(), method='POST', headers={
        'content-type': 'application/json',
        'authorization': 'Basic ' + base64.b64encode(f'{user}:{password}'.encode()).decode(),
        'x-hostwatch-token': token,
        'user-agent': 'ember-hostwatch-push/1',
    })
    try:
        import certifi
        context = ssl.create_default_context(cafile=certifi.where())
    except ImportError:
        context = None
    with urllib.request.urlopen(request, timeout=15, context=context) as response:
        if response.status != 200:
            raise SystemExit(f'Hostwatch rejected the report: HTTP {response.status}')


def main():
    now = time.time()
    try:
        agent = collect(now)
        post({'at': int(now * 1000), 'agent': agent})
    except (urllib.error.URLError, OSError, sqlite3.Error, ValueError) as error:
        LOG.parent.mkdir(parents=True, exist_ok=True)
        with LOG.open('a') as log:
            log.write(f'{time.strftime("%Y-%m-%d %H:%M:%S")} push failed: {error}\n')
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
