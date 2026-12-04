#!/usr/bin/env python3
"""Real daemon discovery with warm tool packs and automatic compaction.

Run through build-slot.sh under the loopback-only sandbox. Phase trace rows
prove cache reuse (no tool_cache_build phase), independently of catalog
and orchestration admission assertions. No timing threshold is used.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import signal

from tool_discovery_measure import Provider, refresh_catalog
from tool_discovery_orchestration_probe import graph
from turnperf_support import MODEL_ID, PROVIDER_ID, ThrowawayProfile, wait_pid_gone

SUMMARY = 'Summarize the preceding conversation for lossless continuation.'
SEED = '\n'.join(f'Completed seed section {i}: preserve the workspace and continue catalog verification.'
                 for i in range(768))
ROOT = Path(__file__).resolve().parents[2]


def observe(body):
    tools = {tool['function']['name']: tool['function'] for tool in body['tools']}
    schema = tools.get('tool_script', {}).get('parameters')
    wrappers = schema['x-haider-orchestration']['wrappers'] if schema else []
    return {
        'top_level': list(tools),
        'wrappers': [row['tool'] for row in wrappers],
        'schema': schema,
        'summarizer': SUMMARY in json.dumps(body.get('messages', [])),
    }


class CacheProvider(Provider):
    def __init__(self):
        super().__init__()
        self.steps = []
        self.observations = []
        self.context_error_next = False
        owner = self
        handler = self.server.RequestHandlerClass
        ordinary = handler.do_POST

        def post(request):
            if not owner.context_error_next:
                return ordinary(request)
            owner.context_error_next = False
            body = json.loads(request.rfile.read(int(request.headers['Content-Length'])))
            owner.requests.append(body)
            owner.observations.append(observe(body))
            error = json.loads((ROOT / 'crates/haider-provider/tests/fixtures/openai/context_exceeded.http.json').read_text())
            owner.replies.append({'fixture_http_status': 400, 'body': error})
            data = json.dumps(error).encode()
            request.send_response(400)
            request.send_header('Content-Type', 'application/json')
            request.send_header('Content-Length', str(len(data)))
            request.end_headers()
            request.wfile.write(data)
        handler.do_POST = post

    def response(self, body):
        seen = observe(body)
        self.observations.append(seen)
        assert self.steps, 'unexpected provider request'
        action = self.steps.pop(0)
        if action == 'finish':
            return [], 'catalog probe complete'
        if action == 'seed':
            return [], SEED
        if action == 'summary':
            assert seen['summarizer'], 'actual automatic summarizer request required'
            return [], 'The seed is complete. Continue discovery using the current tool catalog.'
        if action == 'script':
            schema = seen['schema']
            assert schema and 'todo_write' in seen['wrappers'], seen
            todo = next(row for row in schema['x-haider-orchestration']['wrappers']
                        if row['tool'] == 'todo_write')
            name, args = 'tool_script', graph(schema['properties']['catalog_digest']['const'], todo['wrapper_digest'])
        else:
            name, args = 'list_tools', {'filter': action}
        assert name in seen['top_level'], seen
        return [{'id': f'cache-{len(self.requests)}-{name}', 'type': 'function',
                 'function': {'name': name, 'arguments': json.dumps(args)}}], None


def case(bin_dir: Path, out: Path, filters: list[str], automatic: bool = False):
    out.mkdir(parents=True, exist_ok=True)
    trace = out / 'trace'
    trace.mkdir()
    commands = []
    with CacheProvider() as provider:
        profile = ThrowawayProfile(bin_dir, provider.url)
        profile.env['HAIDER_PHASE_TRACE_DIR'] = str(trace.resolve())
        profile.env['HAIDER_TOOL_PROFILE'] = 'headless'

        def turn(label, steps, session=None, admitted=False):
            provider.steps = steps.copy()
            start = len(provider.requests)
            selection = ['--session', session] if session else ['--provider', PROVIDER_ID, '--model', MODEL_ID]
            result = profile.command(['run', '-p', label, *selection, '--json', '--timeout', '120s'], timeout=150)
            (out / f'{label}.stdout').write_text(result.stdout)
            (out / f'{label}.stderr').write_text(result.stderr)
            doc = json.loads(result.stdout)
            payloads = [row['payload'] for row in doc.get('events', [])]
            admissions = [row for row in payloads if row.get('event') == 'completed'
                          and row.get('item', {}).get('kind') == 'orchestration_script_v1'
                          and row['item'].get('data', {}).get('shape_ref')]
            compactions = [row for row in payloads if row.get('type') == 'context_compaction'
                           and row.get('resume_cause') == 'auto_mid_turn']
            row = dict(label=label, rc=result.returncode, start_ns=result.started_clock_ns,
                       end_ns=result.ended_clock_ns, request_start=start,
                       request_end=len(provider.requests), admission_facts=admissions,
                       compaction_facts=compactions)
            commands.append(row)
            assert not provider.errors, provider.errors
            if admitted:
                assert admissions, 'real dispatcher admission required'
                assert result.returncode == 0 or (result.returncode == 70 and
                    'not dispatched by the general-tool match' in json.dumps(doc.get('error'))), doc.get('error')
            else:
                assert result.returncode == 0, doc.get('error')
            return doc['session_id']

        try:
            refresh_catalog(profile, out)
            warm = turn('cold', ['finish'])
            turn('same-tools', ['finish'], warm)
            # Prewarm the promoted key in the same daemon, then use a separate
            # unpromoted session to exercise discovery with both keys warm.
            warm = turn('warm-discovery', ['todo_write,tool_script', 'finish'], warm)
            turn('warm-promoted', ['finish'], warm)
            target = turn('discover', [*filters, 'script', 'finish'], admitted=True)
            turn('next-turn', ['finish'], target)
            turn('repeat-turn', ['finish'], target)
            seen = provider.observations
            discovered = next(row for row in commands if row['label'] == 'discover')
            todo = script = False
            for index, name in enumerate(filters):
                todo |= 'todo_write' in name
                script |= 'tool_script' in name
                current = seen[discovered['request_start'] + index + 1]
                if script:
                    assert ('todo_write' in current['wrappers']) == todo, current
            for row in seen:
                if 'tool_script' in row['top_level']:
                    assert ('todo_write' in row['wrappers']) == ('todo_write' in row['top_level']), row
                    assert 'task_outcome' not in row['wrappers'], row
                    assert 'test_run' not in row['wrappers'], row
            last = seen[-1]['schema']
            assert last == seen[-2]['schema'], 'reused packs retain the same projection'
            if automatic:
                seed = None
                for index in range(3):
                    seed = turn(f'seed-{index}', ['seed'], seed)
                provider.context_error_next = True
                # The real context-limit response forces automatic compaction
                # before this session has discovered either tool.
                turn('after-compaction', ['summary', *filters, 'script', 'finish'], seed, admitted=True)
                assert commands[-1]['compaction_facts'], 'automatic compaction required'
                segment = seen[commands[-1]['request_start']:]
                assert any(row['summarizer'] for row in segment), segment
                assert 'todo_write' in segment[-1]['wrappers'], segment
            pid, _, _ = profile.status()
            stopped = profile.stop()
            assert stopped.returncode == 0
            assert wait_pid_gone(pid, 10), 'fixture daemon must finish flushing its trace'
            path = trace / f'phase-{pid}.jsonl'
            rows = [json.loads(line) for line in path.read_text().splitlines()]
            assert rows[0]['dropped'] == 0, rows[0]
            for command in commands:
                command['catalog_rebuilds'] = sum(row.get('phase') == 'tool_cache_build'
                    and command['start_ns'] <= row['start_ns'] <= command['end_ns'] for row in rows[1:])
            assert commands[0]['catalog_rebuilds'] > 0, commands
            for command in commands:
                if command['label'] in ['same-tools', 'discover', 'next-turn', 'repeat-turn']:
                    assert command['catalog_rebuilds'] == 0, command
            (out / 'summary.json').write_text(json.dumps(commands, indent=2) + '\n')
            return commands
        finally:
            for name, value in [('requests', provider.requests), ('replies', provider.replies),
                                ('observations', provider.observations), ('errors', provider.errors),
                                ('commands', commands)]:
                (out / f'{name}.json').write_text(json.dumps(value, indent=2) + '\n')
            profile.dispose()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', type=Path, required=True)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--dry-run', action='store_true')
    args = parser.parse_args()
    if args.dry_run:
        print(json.dumps(dict(out=str(args.out.resolve()), bin_dir=str(args.bin_dir.resolve()), creates_profiles=False)))
        return
    results = {}
    for label, filters, automatic in [('todo-first', ['todo_write', 'tool_script'], False),
                                     ('script-first', ['tool_script', 'todo_write'], False),
                                     ('combined', ['todo_write,tool_script'], False),
                                     ('automatic-compaction', ['todo_write,tool_script'], True)]:
        results[label] = case(args.bin_dir, args.out / label, filters, automatic)
    (args.out / 'summary.json').write_text(json.dumps(results, indent=2) + '\n')
    print(json.dumps({label: 'passed' for label in results}))


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, lambda signum, _frame: (_ for _ in ()).throw(SystemExit(128 + signum)))
    main()
