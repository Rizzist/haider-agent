import pathlib,json,collections
E=pathlib.Path(__file__).parent
rows={r['id']:r for r in map(json.loads,filter(None,(E/'corpus.jsonl').read_text().split('\n')))}
def load(name):
 p=E/'checks'/f'{name}-corpus.log'
 if not p.exists(): return {}
 return {(r['id'],r['classifier']):r for line in p.read_text().split('\n') if line.startswith('{') for r in [json.loads(line)]}
a=load('candidate');b=load('wave');combined=[]
for (ident,cl),actual in a.items():
 row=rows[ident];local=actual['local'];before=b.get((ident,cl),{}).get('local');exp=row.get('expected');secret=row.get('secret')
 leak=bool(secret and secret in local)
 # Full mask required for address cases; distinguish full vs partial in raw review.
 address_mismatch=row['group']=='address' and local!=exp
 over=bool(exp is not None and row['group']!='address' and local!=exp)
 base_leak=bool(secret and before is not None and secret in before)
 base_over=bool(exp is not None and row['group']!='address' and before is not None and before!=exp)
 shared=json.dumps(actual['shareable'],ensure_ascii=False)
 shared_leak=bool(secret and secret in shared)
 combined.append(dict(**row,classifier=cl,actual=local,before=before,leak=leak,address_mismatch=address_mismatch,over_mask=over,base_leak=base_leak,base_over_mask=base_over,shared_leak=shared_leak,introduced_leak=leak and before is not None and not base_leak,introduced_over_mask=over and before is not None and not base_over))
(E/'comparison.jsonl').write_text(''.join(json.dumps(r,ensure_ascii=False)+'\n' for r in combined))
keys=['leak','address_mismatch','over_mask','base_leak','base_over_mask','shared_leak','introduced_leak','introduced_over_mask']
summary={g:dict(rows=len([x for x in combined if x['group']==g and x['classifier']=='openai']),**{k:sum(x[k] for x in combined if x['group']==g and x['classifier']=='openai') for k in keys}) for g in sorted({x['group'] for x in combined})}
(E/'corpus-summary.json').write_text(json.dumps(dict(input_rows=len(rows),candidate_calls=len(a),wave_calls=len(b),unique_groups=summary),indent=2));print((E/'corpus-summary.json').read_text())
for key in ['introduced_leak','introduced_over_mask','address_mismatch']:
 print('\nEXAMPLES',key)
 groups=collections.defaultdict(list)
 for x in combined:
  if x['classifier']=='openai' and x[key]: groups[x['group']].append(x)
 for group,rr in groups.items():
  for x in rr[:4]: print(group,x['id'],repr(x['input']),'=>',repr(x['actual']),'BASE',repr(x['before']))
