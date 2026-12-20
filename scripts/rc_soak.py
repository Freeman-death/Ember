"""macOS: python3 rc_soak.py /path/to/ember NEW_SHORT_DIRECTORY

One durable notification/s via SQLite (not HTTP); only the RC claims and
handles events. Byte units. Envelope: RSS <=128 MiB and <= initial+32 MiB,
fds <=128 and <= initial+8, constant threads, DB <= initial+4 MiB checkpoint
slack+2048 bytes/event, WAL <=16 MiB. Block sustained late RSS/fd growth.
"""
import ctypes
from datetime import datetime, timezone
import json
from pathlib import Path
import socket
import sqlite3
import struct
import subprocess
import sys
import time

MIB = 1024**2
DRAIN = 30


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def validate(rows):
    require(len(rows) == 720, 'sample count')
    first = rows[0]
    done = cpu = 0
    for i, r in enumerate(rows, 1):
        require(0 <= r['elapsed'] - i*10 < 1, f'cadence {i}')
        require(r['threads'] == first['threads'] > 0, f'threads {i}')
        require(0 < r['rss'] <= min(128*MIB, first['rss']+32*MIB), f'RSS {i}')
        require(0 < r['fds'] <= min(128, first['fds']+8), f'fds {i}')
        require(cpu <= r['cpu_ns'], f'CPU {i}')
        cpu = r['cpu_ns']
        require(r['sent'] == i*10 + (128 if i >= 6 else 0), f'traffic {i}')
        require(r['sent'] == r['pending']+r['claimed']+r['done'], f'accounting {i}')
        require(r['done'] > done or i == 6, f'dispatch {i}')
        done = r['done']
        require(r['db'] <= first['db']+4*MIB+2048*r['sent'], f'DB {i}')
        require(r['wal'] <= 16*MIB, f'WAL {i}')
    require(rows[5]['pending'] >= 128, 'no backlog')
    require(any(r['done'] == r['sent'] for r in rows[6:12]), 'no recovery')
    require(done == rows[-1]['sent'], 'not drained')
    for field in ('rss', 'fds'):
        floors = [min(r[field] for r in rows[j:j+120]) for j in range(240,720,120)]
        require(not all(a < b for a, b in zip(floors, floors[1:])),
                f'possible unbounded {field}: {floors}')


def check_exit(code, elapsed, clean):
    require(code == 0 and elapsed <= DRAIN and clean, 'shutdown/drain failed')


def stamp():
    return datetime.now(timezone.utc).isoformat()


def emit(**data):
    print(json.dumps(dict(utc=stamp(), **data)), flush=True)


def metrics(pid):
    # Darwin PROC_PIDTASKINFO, PROC_PIDLISTFDS (sys/proc_info.h).
    info = ctypes.CDLL('/usr/lib/libproc.dylib').proc_pidinfo
    task = ctypes.create_string_buffer(96)
    require(info(pid, 4, 0, task, 96) == 96, 'task info')
    fields = struct.unpack('6Q12i', task.raw)
    fds = ctypes.create_string_buffer(8192)
    n = info(pid, 1, 0, fds, len(fds))
    require(0 < n < len(fds) and n % 8 == 0, 'fd list')
    # ps TIME is cumulative user+system, to centiseconds.
    raw = subprocess.check_output(['ps','-p',str(pid),'-o','time='], text=True).strip()
    minutes, seconds = raw.split(':')
    return dict(rss=fields[1], threads=fields[15], fds=n//8, cpu=raw,
                cpu_ns=round((60*int(minutes)+float(seconds))*1e9))


def control(root, cmd, expected):
    req = dict(v=3, id=cmd, cmd=cmd)
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(5)
        s.connect(str(root/'ember.sock'))
        s.sendall((json.dumps(req)+'\n').encode())
        with s.makefile() as f:
            reply = json.loads(f.readline())
    emit(request=req, reply=reply)
    require(reply == dict(v=3, id=cmd, kind='reply', result=expected), 'bad acknowledgement')


def enqueue(db, sent, count):
    now = int(time.time())
    with db:
        db.executemany("""INSERT INTO events(kind,payload_json,dedup_key,status,available_at,created_at)
            VALUES ('node.notify_audit','{}',?,'pending',?,?)""",
                       [(f'soak:{sent+j}', now, now) for j in range(count)])
    emit(enqueued=count, total=sent+count)
    return sent+count


def queue(db):
    counts = dict(db.execute('SELECT status,count(*) FROM events GROUP BY status'))
    return {k: counts.get(k, 0) for k in ('pending','claimed','done')}


def traffic(root, pid, db):
    rows = []
    start = time.monotonic()
    emit(start=True, pid=pid)
    sent = 0
    with (root/'samples.jsonl').open('x', buffering=1) as out:
        for second in range(7200):
            if second == 55:
                control(root, 'global.pause', dict(global_paused=True))
            if second == 60:
                control(root, 'global.resume', dict(global_paused=False))
            sent = enqueue(db, sent, 129 if second == 56 else 1)
            time.sleep(max(0, start+second+1-time.monotonic()))
            if (second+1)%10 == 0:
                row = dict(utc=stamp(), elapsed=time.monotonic()-start, pid=pid,
                           sent=sent, **metrics(pid), **queue(db),
                           db=(root/'ember.db').stat().st_size,
                           wal=(root/'ember.db-wal').stat().st_size)
                print(json.dumps(row), file=out)
                rows.append(row)
    return rows


def run(binary, root, method, workload):
    root.mkdir(mode=0o700)
    env = dict(HOME=str(root), EMBER_DATA_DIR=str(root), TMPDIR=str(root),
               EMBER_DAEMON_DRAIN_SECS=str(DRAIN), PATH='/usr/bin:/bin')
    log = root/'logs'/'daemon.log'
    env['EMBER_DAEMON_LOG_MAX_BYTES'] = str(32*MIB)
    with (root/'daemon.stderr').open('xb') as out:
        p = subprocess.Popen([binary, 'daemon'], cwd=root, env=env,
                             stderr=out, stdout=out, stdin=subprocess.DEVNULL)
    try:
        deadline = time.monotonic()+60
        while not log.exists() or 'daemon.start' not in log.read_text():
            require(p.poll() is None and time.monotonic() < deadline, 'startup')
            time.sleep(.05)
        db = sqlite3.connect(f'file:{root}/ember.db?mode=rw', uri=True)
        try:
            result = workload(root, p.pid, db)
            emit(method=method, before=queue(db), deadline_s=DRAIN)
        finally:
            db.close()
        start = time.monotonic()
        if method == 'control.shutdown':
            control(root, 'shutdown', dict(stopping=True))
        else:
            p.terminate()
        code = p.wait(timeout=DRAIN)
        elapsed = time.monotonic()-start
        logs = log.read_text()
        clean = any('daemon.signal' in line and method in line for line in logs.splitlines())
        clean = clean and 'daemon.drain.timeout' not in logs
        emit(method=method, exit=code, seconds=elapsed, clean=clean)
        check_exit(code, elapsed, clean)
        return result
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()


def burst(root, pid, db):
    enqueue(db, 0, 128)
    deadline = time.monotonic()+10
    while queue(db)['done'] != 128:
        require(time.monotonic() < deadline, 'burst not dispatched')
        time.sleep(.02)
    emit(**metrics(pid), **queue(db))


if __name__ == '__main__':
    binary, dest = (Path(a).resolve() for a in sys.argv[1:])
    dest.mkdir(mode=0o700)
    run(binary, dest/'s', 'SIGTERM', burst)
    rows = run(binary, dest/'q', 'control.shutdown', traffic)
    validate(rows)
    emit(passed=True)
