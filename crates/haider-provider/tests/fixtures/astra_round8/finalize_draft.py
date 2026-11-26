# Semantic oracle corrections made before either runtime ticket was admitted.
import pathlib,json
E=pathlib.Path(__file__).parent;rows=[json.loads(x) for x in (E/'corpus.jsonl').read_text().split('\n') if x]
for r in rows:
 if r['group']=='request-id':
  r['secret']=None;r['expected']=r['input'];r['note']='Source confirms 7..128-byte bound, retained as public ID control.'
 if r['group']=='sixteen-observations':r['input']='Denied '+r['input'].removesuffix(' rejected')+'; retry.'
 if r['group']=='auth-prose' and any(x in r['input'] for x in ['TokenExpired','PermissionDenied']):
  r['expected']=None;r['note']='Exploratory only: a mixed-case atom after an explicit label meets the stated shape rule; no preservation assertion.'
for n in [128,129,132,180]:
 v='req_'+('Ab7c'*50)[:n-4];rows.append(dict(id=f'request-id-length-{n}',group='request-id',input=f'Request {v} failed.',expected=f'Request {v} failed.' if n<=128 else None,secret=None if n<=128 else v,note='Total byte count includes req_ prefix'))
(E/'corpus.jsonl').write_text(''.join(json.dumps(x,ensure_ascii=False)+'\n' for x in rows))
