#!/usr/bin/env python3
"""Exercise real libtest with every 2–5 failure ordering, then compare reducers.

Run inside a build-slot ticket. Arguments: capture-binary wave-observer
candidate-observer evidence-dir [minimum-count maximum-count]. The observer
source is observe.rs, linked against each revision of haider-tools. No providers.
"""
import hashlib
import itertools
import json
import os
from pathlib import Path
import re
import subprocess
import sys


def owner(name):
    return name.removesuffix(' - should panic')


def view_reports(text):
    result = {}
    names = []
    current = None
    numbered = 'repair candidates for failure owner ' in text
    for line in text.split('\nfull output (')[0].splitlines():
        m = re.match(r'(?:definite|possible) failure: (.*) \(', line)
        identity = owner(m[1]) if m else None
        if identity:
            names.append(identity)
        m = re.match(r'repair candidates for failure owner (\d+):', line)
        if m:
            current = names[int(m[1]) - 1]
        elif not numbered:
            m = re.match(r'(?:---- (.*?) (?:stdout|stderr) ----|--- (.*?) ---|test (.*?) \.\.\. FAILED)$', line)
            if m:
                current = owner(next(x for x in m.groups() if x is not None))
            elif identity:
                current = identity
        if line.startswith(('printed test output (', 'possible compiler ')):
            current = None
        if current:
            result[current] = result.get(current, '') + line + '\n'
    return result


def observations(value):
    summary = value['summary']
    reports = {owner(f['name']): f['detail'] for f in summary['failures']}
    ambiguity = summary.get('cargo_ambiguity') or {}
    for f in ambiguity.get('definite_failures', []) + ambiguity.get('possible_failures', []):
        name = owner(f['failure']['name'])
        reports[name] = reports.get(name, '') + f['failure']['detail'] + f['repair_candidates']
    return {'summary': reports, **{v: view_reports(value[v]) for v in ['foreground', 'digest', 'test-run']}}


def observe(process, raw):
    process.stdin.write(json.dumps(raw) + '\n')
    process.stdin.flush()
    return json.loads(process.stdout.readline())


def main():
    capture, wave, candidate, directory = sys.argv[1:5]
    low, high = map(int, sys.argv[5:7]) if len(sys.argv) > 5 else (2, 5)
    evidence = Path(directory)
    evidence.mkdir(parents=True, exist_ok=True)
    children = [subprocess.Popen([p], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) for p in [wave, candidate]]
    cases = comparisons = 0
    failures = []
    groups = {}
    try:
        for count in range(low, high + 1):
            for kinds in itertools.product(range(4), repeat=count):
                selected = [f'{"abcde"[i]}_{kind}' for i, kind in enumerate(kinds)]
                skipped = [f'{name}_{kind}' for name in 'abcde' for kind in range(4) if f'{name}_{kind}' not in selected]
                for quiet, show, nocapture, stream in itertools.product([False, True], [False, True], [False, True], ['stdout', 'stderr']):
                    command = [capture, '--test-threads=1']
                    for name in skipped:
                        command += ['--skip', name]
                    command += (['--quiet'] if quiet else []) + (['--show-output'] if show else []) + (['--nocapture'] if nocapture else [])
                    process = subprocess.run(command, env=dict(os.environ, LIBTEST_REPORT_STREAM=stream, RUST_BACKTRACE='0'), stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
                    assert process.returncode == (101 if count else 0), process.returncode
                    # Alternate LF and CRLF while covering all modes in both streams.
                    raw = process.stdout.decode()
                    if (sum(kinds) + quiet + show + nocapture + (stream == 'stderr')) % 2:
                        raw = raw.replace('\n', '\r\n')
                    values = [observe(child, raw) for child in children]
                    observed = [observations(value) for value in values]
                    errors = []
                    if values[1]['summary']['counts'] != {'passed': 3, 'failed': count, 'ignored': 0}:
                        errors.append('ordinary failure counts changed')
                    for passing in ['z_pass', 'z_result', 'z_expected']:
                        if passing in observed[1]['summary']:
                            errors.append('passing failure: ' + passing)
                    for name in selected:
                        if name not in observed[1]['summary']:
                            errors.append('missing owner: ' + name)
                    for view in observed[0]:
                        for name in selected:
                            text = observed[0][view].get(name, '')
                            markers = re.findall(r'(?:PANIC_REPORT_\d|RESULT_REPORT_\d|MISMATCH_REPORT_\d|test did not panic as expected|(?:[^\s:]+/)?capture\.rs\.txt:\d+:\d+:?)', text)
                            for marker in markers:
                                comparisons += 1
                                if marker not in observed[1][view].get(name, ''):
                                    errors.append(f'{view}: {name} lost {marker}')
                                for other in selected:
                                    if other != name and marker not in observed[0][view].get(other, '') and marker in observed[1][view].get(other, ''):
                                        errors.append(f'{view}: {name} report moved into {other}')
                    key = f'{count}/quiet={quiet}/show={show}/nocapture={nocapture}/{stream}'
                    groups[key] = groups.get(key, 0) + 1
                    if errors:
                        case = f'failure-{cases}'
                        (evidence / (case + '.raw')).write_bytes(raw.encode())
                        (evidence / (case + '.json')).write_text(json.dumps(values, indent=2))
                        failures.append(dict(case=case, kinds=kinds, mode=key, errors=errors, sha256=hashlib.sha256(raw.encode()).hexdigest()))
                        if len(failures) >= 8:
                            cases += 1
                            return 1
                    cases += 1
                    if cases % 512 == 0:
                        print(f'{cases} captures, {comparisons} owner report checks', flush=True)
        return int(bool(failures))
    finally:
        for child in children:
            child.stdin.close()
            child.wait()
        (evidence / 'result.json').write_text(json.dumps(dict(captures=cases, comparisons=comparisons, groups=groups, failures=failures), indent=2) + '\n')


if __name__ == '__main__':
    sys.exit(main())
