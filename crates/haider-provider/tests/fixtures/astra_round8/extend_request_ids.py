import json,pathlib,hashlib
E=pathlib.Path(__file__).parent;rows=[json.loads(x) for x in (E/'corpus.jsonl').read_text().split('\n') if x]
for mark in ['\u0301','\u0338','\u20e3','\u3099']:
 for body in ['K8vQ2zP9mX4tR7cN6sD3hL5wF0jB1aY8','A7bC8dE9fG0hI1jK2lM3nO4pQ5rS6tU8']:
  for spelling in [mark,''.join(f'\\u{ord(c):04x}' for c in mark),''.join(f'%{b:02X}' for b in mark.encode())]:
   for place in ['middle','end']:
    val='req_'+body+spelling+('QvBlue7x' if place=='middle' else '')
    rows.append(dict(id=f'request-id-boundary-{len(rows):05d}',group='request-id-boundary',input=f'Request {val} failed.',expected=None,secret=val,note=f'Combining U+{ord(mark):04X} / {place}; malformed ASCII ID must not obtain a partial entropy exception; inspect paired output.'))
raw=''.join(json.dumps(x,ensure_ascii=False)+'\n' for x in rows);(E/'corpus.jsonl').write_text(raw);(E/'corpus-manifest.json').write_text(json.dumps(dict(rows=len(rows),distinct_inputs=len({r['input'] for r in rows}),sha256=hashlib.sha256(raw.encode()).hexdigest(),groups={g:sum(x['group']==g for x in rows) for g in sorted({x['group'] for x in rows})}),indent=2));print(len(rows),hashlib.sha256(raw.encode()).hexdigest())
