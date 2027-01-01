#!/usr/bin/env python3
"""Restart the real daemon while its owner keeps talking to it.

    python3 scripts/tests/restart-smoke.py path/to/augmentagent

Runs `serve` in a throwaway home with a slow fake model and no accounts, sends
dashboard messages in bursts through several SIGTERM + start cycles, and
requires every message to be answered exactly once. The client waits out a
missing socket and nothing else, as src/web/daemonClient.ts does.
"""
import json, os, pathlib, random, shutil, signal, socket, subprocess, sys, tempfile, threading, time

BINARY = pathlib.Path(sys.argv[1]).resolve()
RESTARTS = 6
THREADS = 3
OFFLINE_WAIT = 30
PATH = '/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin'
FAKE_MODEL = '''#!/usr/bin/env bash
cat >/dev/null
session=
while [ $# -gt 0 ]; do
  case "$1" in --session-id|--resume) session="$2" ;; esac
  shift
done
echo x >> "$HOME/model-calls"
sleep 2
printf '{"type":"assistant","session_id":"%s","message":{"content":[{"type":"text","text":"answered"}]}}\\n' "$session"
printf '{"type":"result","subtype":"success","is_error":false,"result":"answered","session_id":"%s"}\\n' "$session"
'''

# macOS has no timeout(1) without coreutils; the daemon needs one to run a model.
FAKE_TIMEOUT = '''#!/usr/bin/env bash
while [ "${1#-}" != "$1" ]; do
  case "$1" in -k|-s) shift ;; esac
  shift
done
shift
exec "$@"
'''


class Offline(Exception):
    pass


def once(path, frame):
    client = socket.socket(socket.AF_UNIX)
    client.settimeout(10)
    try:
        client.connect(str(path))
    except OSError as error:
        client.close()
        raise Offline(str(error))
    with client:
        client.sendall(json.dumps({'v': 1, **frame}).encode() + b'\n')
        data = b''
        while not data.endswith(b'\n'):
            part = client.recv(65536)
            if not part:
                raise AssertionError(f'connection closed without an answer: {frame["op"]}')
            data += part
    reply = json.loads(data)
    if reply.get('code') == 'jarvis_offline':
        raise Offline('restarting')
    return reply


def main():
    base = pathlib.Path(tempfile.mkdtemp(prefix='jv-', dir=os.path.realpath('/tmp')))
    base.chmod(0o700)
    web = base / 'web'; web.mkdir(mode=0o700)
    sock = web / 'web.sock'
    (base / 'wiki').mkdir()
    model = base / 'claude'; model.write_text(FAKE_MODEL); model.chmod(0o755)
    if not (shutil.which('timeout', path=PATH) or shutil.which('gtimeout', path=PATH)):
        shim = base / 'gtimeout'; shim.write_text(FAKE_TIMEOUT); shim.chmod(0o755)
    env = {'HOME': str(base), 'PATH': f'{base}:{PATH}', 'CLAUDE_CLI': str(model),
           'AUGMENTAGENT_WEB_SOCKET': str(sock), 'AUGMENTAGENT_FULL_MODE': 'off', 'RUST_LOG': 'info'}
    log = open(base / 'daemon.log', 'ab')

    def start():
        return subprocess.Popen([str(BINARY), '--db', str(base / 'data.db'), '--wiki-dir', str(base / 'wiki'),
                                 'serve', '--no-email', 'true', '--dry-run', 'false'],
                                cwd=base, env=env, stdout=log, stderr=log)

    waits, lock = [], threading.Lock()

    def request(frame):
        began = time.monotonic()
        while True:
            try:
                reply = once(sock, frame)
                with lock:
                    waits.append(time.monotonic() - began)
                return reply
            except Offline:
                assert time.monotonic() - began < OFFLINE_WAIT, f'refused for {OFFLINE_WAIT}s: {frame["op"]}'
                time.sleep(0.05)

    daemon = start()
    sent, errors, done = [], [], threading.Event()

    def talk(number):
        try:
            thread = request({'op': 'thread.create'})['thread']['id']
            count = 0
            while not done.is_set():
                turn = f'smoke-{number}-{count}'
                reply = request({'op': 'turn.submit', 'thread_id': thread, 'turn_id': turn, 'text': f'question {count}'})
                if reply['ok']:
                    with lock:
                        sent.append(turn)
                    count += 1
                else:  # the per-thread limit of unfinished turns
                    assert reply['code'] == 'thread_busy', reply
                # Bursts with pauses: a stop waits for a moment with nothing running.
                time.sleep(random.uniform(2.5, 7))
        except Exception as error:  # noqa: BLE001 - reported below
            errors.append(repr(error))

    ok = False
    try:
        talkers = [threading.Thread(target=talk, args=(n,)) for n in range(THREADS)]
        for talker in talkers:
            talker.start()
        time.sleep(8)
        for _ in range(RESTARTS):
            daemon.send_signal(signal.SIGTERM)
            assert daemon.wait(timeout=600) == 0, 'the daemon must stop cleanly'
            daemon = start()
            time.sleep(6)
        done.set()
        for talker in talkers:
            talker.join(60)
        assert not errors, errors
        import sqlite3
        db = sqlite3.connect(f'file:{base / "data.db"}?mode=ro', uri=True)
        deadline = time.monotonic() + 120
        while db.execute("SELECT count(*) FROM web_turns WHERE status IN ('queued','running')").fetchone()[0]:
            assert time.monotonic() < deadline, 'turns never finished'
            time.sleep(0.5)
        states = dict(db.execute('SELECT turn_id, status FROM web_turns'))
        bad = {turn: states.get(turn) for turn in sent if states.get(turn) != 'done'}
        assert not bad, f'{len(bad)} of {len(sent)} messages not answered: {bad}'
        calls = len((base / 'model-calls').read_text().split())
        assert calls == len(sent), f'{calls} model runs for {len(sent)} messages'
        ok = True
        print(f'{len(sent)} messages over {RESTARTS} restarts: all answered once; '
              f'longest wait to be accepted {max(waits):.2f}s')
    finally:
        done.set()
        daemon.kill()
        log.close()
        if ok:
            shutil.rmtree(base, ignore_errors=True)
        else:
            print(f'evidence kept in {base}', file=sys.stderr)


if __name__ == '__main__':
    main()
