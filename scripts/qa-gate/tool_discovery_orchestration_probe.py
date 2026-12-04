#!/usr/bin/env python3
"""Astra's same-turn discovery reproduction, with separate admission evidence.

Run under the loopback-only sandbox with freshly built sibling binaries.
CLI exit 70 from the pre-existing todo dispatcher failure is recorded; only
catalog visibility and durable orchestration admission are asserted here.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import signal

from tool_discovery_measure import Provider, refresh_catalog
from turnperf_support import MODEL_ID, PROVIDER_ID, ThrowawayProfile

ROOT = Path(__file__).resolve().parents[2]
GRAPH = ROOT / 'crates/haider-daemon/src/fixtures/discovered-todo-script.json'


def graph(catalog: str, digest: str) -> dict:
    value = json.loads(GRAPH.read_text())
    value['catalog_digest'] = catalog
    for node in value['graph']['nodes']:
        if node['config'].get('tool') == 'todo_write':
            node['config']['wrapper_digest'] = digest
    return value


class ProbeProvider(Provider):
    def __init__(self, filters: list[str], resume: bool = False):
        super().__init__()
        self.filters = filters
        self.resume = resume
        self.observations: list[dict] = []
        self.wrapper_digest: str | None = None

    def response(self, body):
        number = len(self.requests)
        if self.resume and number == 1:
            return [], 'unpromoted seed'
        stage = number - int(self.resume)
        tools = {tool['function']['name']: tool['function'] for tool in body['tools']}
        schema = tools.get('tool_script', {}).get('parameters')
        if schema:
            wrappers = schema['x-haider-orchestration']['wrappers']
            self.observations.append({
                'request': number,
                'top_level': list(tools),
                'wrapper_names': [wrapper['tool'] for wrapper in wrappers],
            })
            todo = next((wrapper for wrapper in wrappers if wrapper['tool'] == 'todo_write'), None)
            if todo:
                self.wrapper_digest = todo['wrapper_digest']
        if stage <= len(self.filters):
            name, args = 'list_tools', {'filter': self.filters[stage - 1]}
        elif stage == len(self.filters) + 1:
            # Use the independently known wrapper digest even on a regressed
            # catalog so the runtime snapshot is tested as well as the schema.
            assert schema and self.wrapper_digest, 'reference schema and wrapper digest required'
            name = 'tool_script'
            args = graph(schema['properties']['catalog_digest']['const'], self.wrapper_digest)
        else:
            return [], 'admission probe complete'
        return [{
            'id': f'probe-{number}-{name}',
            'type': 'function',
            'function': {'name': name, 'arguments': json.dumps(args, separators=(',', ':'))},
        }], None


def case(bin_dir: Path, output: Path, filters: list[str], profile_name: str | None,
         digest: str | None, resume: bool = False):
    output.mkdir(parents=True, exist_ok=True)
    with ProbeProvider(filters, resume) as provider:
        provider.wrapper_digest = digest
        profile = ThrowawayProfile(bin_dir, provider.url)
        if profile_name:
            profile.env['HAIDER_TOOL_PROFILE'] = profile_name
        try:
            refresh_catalog(profile, output)
            selection = ['--provider', PROVIDER_ID, '--model', MODEL_ID]
            if resume:
                seed = profile.command([
                    'run', '-p', 'Create a session without discovering any tools.',
                    *selection, '--json', '--timeout', '120s',
                ], timeout=150)
                (output / 'seed.stdout').write_text(seed.stdout)
                (output / 'seed.stderr').write_text(seed.stderr)
                seeded = json.loads(seed.stdout)
                assert seed.returncode == 0 and seeded.get('response') == 'unpromoted seed'
                assert len(provider.requests) == 1 and not provider.errors
                assert 'todo_write' not in {
                    tool['function']['name'] for tool in provider.requests[0]['tools']
                }, 'the seed is headless and has no tracking promotion'
                stopped = profile.stop()
                (output / 'seed-stop.stdout').write_text(stopped.stdout)
                (output / 'seed-stop.stderr').write_text(stopped.stderr)
                assert stopped.returncode == 0, 'stop only the fixture daemon before cold resume'
                selection = ['--session', seeded['session_id']]
            run = profile.command([
                'run', '-p', 'Discover the todo tool and clear the todo board through tool_script.',
                *selection, '--json', '--timeout', '120s',
            ], timeout=150)
            (output / 'run.stdout').write_text(run.stdout)
            (output / 'run.stderr').write_text(run.stderr)
            (output / 'requests.json').write_text(json.dumps(provider.requests, indent=2) + '\n')
            (output / 'replies.json').write_text(json.dumps(provider.replies, indent=2) + '\n')
            document = json.loads(run.stdout)
            payloads = [event['payload'] for event in document.get('events', [])]
            admitted = [payload for payload in payloads if
                        payload.get('event') == 'completed' and
                        payload.get('item', {}).get('kind') == 'orchestration_script_v1' and
                        payload['item'].get('data', {}).get('shape_ref')]
            row = {
                'cli_rc': run.returncode, 'errors': provider.errors, 'cold_resume': resume,
                'observations': provider.observations, 'admission_facts': admitted,
                'wrapper_digest': provider.wrapper_digest,
                'terminal_error': document.get('error'),
            }
            (output / 'summary.json').write_text(json.dumps(row, indent=2) + '\n')
            assert not provider.errors, provider.errors
            assert provider.observations, 'tool_script must be advertised in the next request'
            for observation in provider.observations:
                if 'todo_write' in observation['top_level']:
                    assert 'todo_write' in observation['wrapper_names'], observation
                assert 'task_outcome' not in observation['wrapper_names'], observation
                assert 'test_run' not in observation['wrapper_names'], observation
            assert admitted, 'the dispatcher must admit the discovered todo wrapper'
            return row
        finally:
            profile.dispose()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bin-dir', type=Path, required=True)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--dry-run', action='store_true')
    args = parser.parse_args()
    if args.dry_run:
        print(json.dumps({'bin_dir': str(args.bin_dir.resolve()), 'out': str(args.out.resolve()),
                          'graph': str(GRAPH), 'creates_profiles': False}))
        return
    args.out.mkdir(parents=True, exist_ok=True)
    control = case(args.bin_dir, args.out / 'coding-control', ['todo_write', 'tool_script'], 'coding', None)
    rows = {'coding-control': control}
    for label, filters, profile, resume in [
        ('default-run', ['todo_write', 'tool_script'], None, False),
        ('script-first', ['tool_script', 'todo_write'], None, False),
        ('union-default', ['todo_write,tool_script'], None, False),
        ('explicit-headless', ['todo_write', 'tool_script'], 'headless', False),
        ('automation', ['tool_script', 'todo_write'], 'automation', False),
        ('resumed-headless', ['tool_script', 'todo_write'], None, True),
    ]:
        rows[label] = case(args.bin_dir, args.out / label, filters, profile, control['wrapper_digest'], resume)
    (args.out / 'summary.json').write_text(json.dumps(rows, indent=2) + '\n')
    print(json.dumps({label: {'cli_rc': row['cli_rc'], 'admitted': bool(row['admission_facts'])}
                      for label, row in rows.items()}, indent=2))


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, lambda signum, _frame: (_ for _ in ()).throw(SystemExit(128 + signum)))
    main()
