"""Exercise Linux WFC and resume the same native Codex session against a loopback model."""
import argparse
import hashlib
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import shutil
import subprocess as sp
import sys
import tempfile
import threading
import uuid

from windows_codex_managed import Model as Responses


CHECKER = Path(__file__).resolve().parents[1] / 'tools' / 'check_codex.py'
MODEL = 'gpt-5.4'
QUESTION = 'WFC-NATIVE-RESUME'
ANSWER = 'WFC-NATIVE-HISTORY-OK'

# Only the validated nonce varies. Never run a command supplied by a file or request.
REPORT = r'''set -e
timeout 15s /bin/sh -c 'until test -f .dispatch-accepted; do sleep 0.05; done'
printf "%s\n" "@nonce@" "$PWD" "$WFC_PARENT_SAMPLE" "$WFC_SHARED_SAMPLE" "$WFC_SAMPLE" \
    "$WFC_RUNTIME_SAMPLE" "$CODEX_HOME" "$WFC_BIN" "$WFC_DISPATCH" "$WFC_ATTEMPT" > "$WFC_REPORT"
sha256sum -- "$WFC_BIN" | cut -d " " -f 1 >> "$WFC_REPORT"
receipt="${WFC_REPORT%.txt}.done.json"
"$WFC_BIN" done --report "$WFC_REPORT" --attempt "$WFC_ATTEMPT" > "$receipt.tmp"
mv -- "$receipt.tmp" "$receipt"'''


class Loopback(ThreadingHTTPServer):
    error = None
    expected = None
    recalled = False

    def handle_error(self, request, client_address):
        # Keep tracebacks containing private paths out of logs.
        if not isinstance(sys.exc_info()[1], ConnectionError):
            self.error = 'invalid loopback request'


class Model(Responses):
    def log_message(self, *args):
        pass

    def respond(self, request):
        if self.path != '/v1/responses':
            return self.send_error(404)
        if not request.get('tools'):
            return super().respond(request, 'Synthetic task title')
        inputs = request['input']
        users = [part['text'] for item in inputs if item.get('role') == 'user'
                 for part in item['content'] if part.get('type') == 'input_text']
        prompt = users[-1] if users else ''
        if prompt != QUESTION and '(dispatch d-' not in prompt:
            return super().respond(request, 'Unrelated request')
        if (request.get('model'), request.get('reasoning', {}).get('effort')) != (MODEL, 'low'):
            self.server.error = 'unexpected model or reasoning effort'
            return super().respond(request, self.server.error)

        outputs = {item['call_id']: item['output'] for item in inputs
                   if item.get('type') == 'function_call_output'}
        marker = re.search(r'"([a-f0-9]{32})" "\$PWD"', outputs.get('call_task', ''))
        if prompt == QUESTION:
            # Only an original tool result can prove recall. The new prompt carries no nonce.
            self.server.recalled = bool(marker and marker[1] == self.server.expected)
            return super().respond(request, ANSWER if self.server.recalled else 'Missing task history')
        if self.server.expected or 'call_report' in outputs:
            return super().respond(request, 'Finished')
        if not any(t.get('name') == 'exec_command' for t in request['tools']):
            return super().respond(request, 'Missing exec_command')
        if 'call_task' not in outputs:
            return self.tool_call('task', 'cat -- "$WFC_TASK"')
        if not marker:
            return super().respond(request, 'Missing task marker')
        self.tool_call('report', REPORT.replace('@nonce@', marker[1]))

    def tool_call(self, tag, command):
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        item = dict(type='function_call', id='fc_' + tag, call_id='call_' + tag, name='exec_command',
                    arguments=json.dumps(dict(cmd=command, login=False, yield_time_ms=25000)))
        for event in [
            dict(type='response.created', response=dict(id='resp_' + tag)),
            dict(type='response.output_item.done', item=item),
            dict(type='response.completed', response=dict(id='resp_' + tag, status='completed', output=[item])),
        ]:
            self.wfile.write(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode())


def check(condition, reason):
    if not condition:
        raise SystemExit('FAIL ' + reason)


def exercise(root, server, wfc, codex):
    home, scratch = root / 'profile', root / 'tmp'
    home.mkdir(mode=0o700)
    scratch.mkdir(mode=0o700)
    env = dict(PATH='/usr/bin:/bin', LC_ALL='C.UTF-8', HOME=str(root), CODEX_HOME=str(home),
               TMPDIR=str(scratch), XDG_RUNTIME_DIR=str(scratch), XDG_CONFIG_HOME=str(root / 'config'),
               XDG_CACHE_HOME=str(root / 'cache'), XDG_DATA_HOME=str(root / 'data'),
               XDG_STATE_HOME=str(root / 'state'), GIT_CONFIG_NOSYSTEM='1',
               GIT_CONFIG_GLOBAL=os.devnull, GIT_ALLOW_PROTOCOL='file')
    if 'WFC_BUNDLED_CGROUP_ROOT' in os.environ:
        env['WFC_BUNDLED_CGROUP_ROOT'] = os.environ['WFC_BUNDLED_CGROUP_ROOT']
    (home / 'config.toml').write_text(f'''model_provider="localtest"
model="{MODEL}"
check_for_update_on_startup=false
[model_providers.localtest]
name="localtest"
base_url="http://127.0.0.1:{server.server_port}/v1"
wire_api="responses"
[features]
daemon_auto_start=false
plugins=false
remote_plugin=false
[shell_environment_policy]
inherit="all"
''', encoding='utf-8')

    def run(args, timeout):
        return sp.run(args, cwd=root, env=env, stdin=sp.DEVNULL, capture_output=True,
                      text=True, timeout=timeout)

    digest = hashlib.sha256(wfc.read_bytes()).hexdigest()
    checked = run([sys.executable, '-B', CHECKER, wfc, '--elf-sha256', digest, '--codex', codex,
                   '--codex-home', home, '--model', MODEL, '--timeout', '30'], 120)
    check(not server.error, server.error)
    rows = [json.loads(line) for line in checked.stdout.splitlines()]
    check(checked.returncode == 0 and rows and
          rows[-1] == dict(result='BUNDLED_CODEX_SMOKE_PASS', binarySha256=digest),
          'WFC Codex checker did not complete')
    launch, = [row for row in rows if 'workerPid' in row]
    check(any(row.get('closed') == launch['dispatch'] and row.get('cleanup') == 'confirmed'
              and row['executionEmpty'] is True for row in rows), 'missing execution cleanup proof')
    server.expected = launch['scope'].removeprefix('codex-smoke-')

    sessions = home / 'sessions'
    history, = sessions.rglob('*.jsonl')
    before = history.read_bytes()
    meta = json.loads(before.splitlines()[0])
    version, = [row['codex'] for row in rows if 'codex' in row]
    check(meta['type'] == 'session_meta' and meta['payload']['model_provider'] == 'localtest'
          and version == 'codex-cli ' + meta['payload']['cli_version'], 'wrong native session')
    thread = str(uuid.UUID(meta['payload']['id']))
    resumed = run([codex, 'exec', 'resume', '--skip-git-repo-check', thread, QUESTION], 45)
    check(not server.error, server.error)
    check(resumed.returncode == 0 and server.recalled and resumed.stdout.strip() == ANSWER,
          'original task history not recalled')
    after = history.read_bytes()
    appended = after[len(before):]
    check(list(sessions.rglob('*.jsonl')) == [history] and after.startswith(before)
          and QUESTION.encode() in appended and ANSWER.encode() in appended, 'wrong resumed history')
    return version


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('wfc', type=Path, help='Linux WFC ELF')
    parser.add_argument('codex', type=Path, help='native Linux Codex ELF')
    args = parser.parse_args()
    wfc, codex = (path.resolve(strict=True) for path in (args.wfc, args.codex))
    for path in (wfc, codex):
        with path.open('rb') as binary:
            check(binary.read(4) == b'\x7fELF', 'expected native Linux executables')
    root = Path(tempfile.mkdtemp(prefix='wfc-native-', dir='/tmp'))
    try:
        with Loopback(('127.0.0.1', 0), Model) as server:
            server.requests = []
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                version = exercise(root, server, wfc, codex)
            finally:
                server.shutdown()
    finally:
        # Preserve the checker's controls if it could not prove the original worker exited.
        check(not any((root / 'tmp').glob('wfc codex *')), 'cleanup unconfirmed, private fixture retained')
        shutil.rmtree(root)
    print(f'PASS {version}, {MODEL} low, received -> processed, cleanup, native resume by original ID')


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError, LookupError, TypeError, AttributeError, sp.SubprocessError):
        sys.exit('FAIL invalid or unavailable native test evidence')
