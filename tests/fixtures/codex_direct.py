"""Controlled Codex app-server proxy shared by the relay CLI tests."""
from itertools import chain
import json
import os
from pathlib import Path
import sys

assert sys.argv[1:3] == ['app-server', 'proxy'], sys.argv
assert not any(k.upper() in ('WFC_CONTROLLER_TOKEN','WFC_WORKER_CALLBACK','WFC_OWNER_TOKEN') for k in os.environ)
trace = Path(os.environ.get('WFC_FIXTURE_PROXY_TRACE', '.'))
with (trace / 'proxy-args').open('a', encoding='utf-8') as log:
    log.write(json.dumps(sys.argv[3:]) + '\n')
thread = os.environ['CODEX_THREAD_ID']
home = Path(os.environ['CODEX_HOME'])
rollout, = home.glob('sessions/**/rollout-*')
mode = os.environ['DIRECT_MODE']
turns = [{'id': 'active-turn', 'status': 'inProgress', 'items': []}] if mode == 'busy' else []
initial = os.environ.pop('WFC_FIXTURE_PROXY_FIRST', '')

for line in chain([initial] if initial else [], sys.stdin):
    request = json.loads(line)
    method = request['method']
    params = request.get('params', {})
    if method == 'initialized':
        continue
    result = None
    error = None
    if method == 'initialize':
        result = {'codexHome': str(home)}
    else:
        assert params['threadId'] == thread, request
        if method == 'thread/read':
            status = 'active' if mode == 'busy' else 'notLoaded' if mode == 'unloaded' else 'idle'
            path = rollout.with_suffix('.wrong') if mode == 'wrong-rollout' else rollout
            result = {'thread': {'id': thread, 'path': str(path), 'status': {'type': status}, 'turns': turns}}
        elif method == 'thread/turns/list':
            result = {'data': turns}
        else:
            assert method == ('turn/steer' if mode == 'busy' else 'turn/start'), request
            turn_id = 'active-turn' if mode == 'busy' else 'new-turn'
            if mode == 'busy':
                assert params['expectedTurnId'] == turn_id, request
            text = params['input'][0]['text']
            ids = [m['messageId'] for m in json.loads(text.removeprefix('[router] Messages for the controller: '))['messages']]
            with (trace / 'submitted').open('a', encoding='utf-8') as log:
                log.write(json.dumps([method, thread, turn_id, ids]) + '\n')
            if mode == 'reject':
                error = {'code': -32601, 'message': 'method not found'}
            else:
                result = {'turnId': turn_id} if mode == 'busy' else {'turn': {'id': turn_id}}
                if mode != 'unknown':
                    item = {'type': 'userMessage', 'clientId': params['clientUserMessageId'], 'content': params['input']}
                    if mode == 'wrong-content':
                        item['content'][0]['text'] = 'Another message'
                    turns[:] = [{'id': turn_id, 'status': 'inProgress', 'items': [item]}]
                    (trace / 'readback').write_text(json.dumps(ids), encoding='utf-8')
                if mode == 'lost-response':
                    continue
    reply = {'id': request['id']}
    if error:
        reply['error'] = error
    else:
        reply['result'] = result
    print(json.dumps(reply), flush=True)
