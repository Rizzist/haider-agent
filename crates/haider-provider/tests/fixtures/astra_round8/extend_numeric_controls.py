import json,pathlib,hashlib
E=pathlib.Path(__file__).parent;rows=[json.loads(x) for x in (E/'corpus.jsonl').read_text().split('\n') if x]
for label in ['HTTP statuses: ','Expected HTTP status codes: ','Successful responses: ','Upstream status codes: ']:
 for codes in [[200,201],[200,201,202],[400,401,403],[429,500,503,504]]:
  for sep in [', ',' / ',' ']:
   text=label+sep.join(map(str,codes))+'; retry later.'
   rows.append(dict(id=f'operational-numbers-{len(rows):05d}',group='operational-numbers',input=text,expected=text,secret=None,note='Each item is a separate short HTTP status code; the design ruling says HTTP status codes keep current behavior.'))
raw=''.join(json.dumps(x,ensure_ascii=False)+'\n' for x in rows);(E/'corpus.jsonl').write_text(raw);(E/'corpus-manifest.json').write_text(json.dumps(dict(rows=len(rows),distinct_inputs=len({r['input'] for r in rows}),sha256=hashlib.sha256(raw.encode()).hexdigest(),groups={g:sum(x['group']==g for x in rows) for g in sorted({x['group'] for x in rows})}),indent=2));print(len(rows),hashlib.sha256(raw.encode()).hexdigest())
