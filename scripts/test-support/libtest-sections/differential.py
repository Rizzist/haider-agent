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
import subprocess
import sys


def compare_wave(raw, wave, candidate):
    """Compare the complete wave attribution and bounded presentation."""
    errors = []
    comparisons = 1
    if candidate['summary'] != wave['summary']:
        errors.append('wave attribution differs (counts, ordered owners, per-owner reports)')
    small = len(json.dumps(raw, ensure_ascii=False).encode()) <= 2048
    for view, cap in [('foreground', 65536), ('digest', 4096), ('test-run', 65536)]:
        text = candidate[view]
        comparisons += 1
        if len(json.dumps(text, ensure_ascii=False).encode()) > cap:
            errors.append(f'{view}: output cap exceeded')
        if small:
            for failure in wave['summary']['failures']:
                comparisons += 1
                if failure['name'] not in text:
                    errors.append(f"{view}: wave failure name lost: {failure['name']}")
                for line in failure['detail'].splitlines():
                    if line.strip():
                        comparisons += 1
                        if line not in text:
                            errors.append(f"{view}: wave report line lost for {failure['name']}: {line}")
    return comparisons, errors


def check_comparison_controls():
    wave = {'summary': {'counts': {'passed': 3, 'failed': 2, 'ignored': 0},
                        'failures': [{'name': 'a', 'detail': 'REPORT_A'},
                                     {'name': 'b', 'detail': 'REPORT_B'}]},
            **{view: 'a REPORT_A b REPORT_B' for view in ['foreground', 'digest', 'test-run']}}
    assert not compare_wave('small fixture', wave, wave)[1]
    for kind in ['counts', 'invented owner', 'moved report', 'cap', 'missing report']:
        broken = json.loads(json.dumps(wave))
        if kind == 'counts': broken['summary']['counts']['failed'] += 1
        elif kind == 'invented owner': broken['summary']['failures'].append({'name': 'passing', 'detail': ''})
        elif kind == 'moved report':
            first, second = broken['summary']['failures']
            first['detail'], second['detail'] = second['detail'], first['detail']
        elif kind == 'cap': broken['digest'] = 'x' * 4097
        else: broken['foreground'] = 'a REPORT_A b'
        assert compare_wave('small fixture', wave, broken)[1], kind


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
                    compared, errors = compare_wave(raw, values[0], values[1])
                    comparisons += compared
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
                        print(f'{cases} captures, {comparisons} wave attribution and presentation checks', flush=True)
        return int(bool(failures))
    finally:
        for child in children:
            child.stdin.close()
            child.wait()
        (evidence / 'result.json').write_text(json.dumps(dict(captures=cases, comparisons=comparisons, groups=groups, failures=failures), indent=2) + '\n')


if __name__ == '__main__':
    sys.exit(main())
