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


def expected_reports(raw, selected, kinds):
    """Use the real fixture's test names and native reports as owner evidence."""
    expected = {}
    for index, (name, kind) in enumerate(zip(selected, kinds)):
        expected[name] = [
            f'PANIC_REPORT_{index}' if kind == 0 else
            f'RESULT_REPORT_{index}' if kind == 1 else
            'test did not panic as expected' if kind == 2 else
            f'MISMATCH_REPORT_{index}'
        ]
    for match in re.finditer(r"thread '([^']+)'[^\n]* panicked at ([^\r\n]+capture\.rs\.txt:\d+:\d+:?)", raw):
        if match[1] in expected:
            expected[match[1]].append(match[2])
    notes = re.findall(r'note: test did not panic as expected at ([^\r\n]+capture\.rs\.txt:\d+:\d+)', raw)
    no_panic = [name for name, kind in zip(selected, kinds) if kind == 2]
    assert len(notes) == len(no_panic), (no_panic, notes)
    for name, location in zip(no_panic, notes):
        expected[name].append(location)
    return expected


def compare_reports(wave, candidate, expected):
    errors = []
    comparisons = 0
    for view in wave:
        for name, markers in expected.items():
            for marker in markers:
                # The wave can elide a native header while retaining its report.
                # That does not transfer the report to the preceding test.
                if not any(marker in text for text in wave[view].values()):
                    continue
                comparisons += 1
                if marker not in candidate[view].get(name, ''):
                    errors.append(f'{view}: {name} lost {marker}')
                for other, other_markers in expected.items():
                    if (other != name and marker not in other_markers
                            and marker not in wave[view].get(other, '')
                            and marker in candidate[view].get(other, '')):
                        errors.append(f'{view}: {name} report moved into {other}')
    return comparisons, errors


def check_comparison_controls():
    expected = {'b_2': ['NOTE_B'], 'c_3': ['MISMATCH_REPORT_2', 'capture.rs.txt:71:5:']}
    correct = {'b_2': 'NOTE_B', 'c_3': 'MISMATCH_REPORT_2 capture.rs.txt:71:5:'}
    elided = {'b_2': 'NOTE_B MISMATCH_REPORT_2 capture.rs.txt:71:5:'}
    views = ['summary', 'foreground', 'digest', 'test-run']
    wave = {view: elided for view in views}
    candidate = {view: correct for view in views}
    assert not compare_reports(wave, candidate, expected)[1]
    for view in views:
        for broken in [{'b_2': 'NOTE_B', 'c_3': ''}, elided,
                       {'b_2': '', 'c_3': ''}]:
            changed = dict(candidate, **{view: broken})
            assert compare_reports(wave, changed, expected)[1], (view, broken)
        moved = {view: correct}
        broken = {view: {'b_2': correct['b_2'] + correct['c_3'], 'c_3': ''}}
        assert compare_reports(moved, broken, expected)[1], view


def observe(process, raw):
    process.stdin.write(json.dumps(raw) + '\n')
    process.stdin.flush()
    return json.loads(process.stdout.readline())


def main():
    check_comparison_controls()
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
                    compared, report_errors = compare_reports(
                        observed[0], observed[1], expected_reports(raw, selected, kinds))
                    comparisons += compared
                    errors.extend(report_errors)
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
