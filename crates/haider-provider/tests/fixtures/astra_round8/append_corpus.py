import json,pathlib,base64
E=pathlib.Path(__file__).parent;rows=[json.loads(x) for x in (E/'corpus.jsonl').read_text().split('\n') if x]
def add(group,text,expected=None,secret=None,note=''):
 rows.append(dict(id=f'{group}-{sum(x["group"]==group for x in rows):04d}',group=group,input=text,expected=expected,secret=secret,note=note))
for n in range(12):
 for text in [f'OAuth token has expired. Please obtain a new token or refresh your existing token. Attempt {n}.',f'The usage limit has been reached; retry after {n+1} minutes.',f'Account qa{n}@synthetic.example has no remaining usage.',f'Cannot refresh account qa{n}%40synthetic.example: invalid_grant.',f'Usage for qa{n}(at)synthetic.example is unavailable.',f'OAuth refresh failed; refresh_token=Qv{n:02d}Blue7; retry.',f'Binding rejected for qa{n} at synthetic dot example.']:
  secret=next((x for x in [f'qa{n}@synthetic.example',f'qa{n}%40synthetic.example',f'qa{n}(at)synthetic.example',f'Qv{n:02d}Blue7',f'qa{n} at synthetic dot example'] if x in text),None)
  add('wave-interaction',text,expected=text if secret is None else None,secret=secret)
for label in ['API key','token','secret','password','credentials','auth']:
 for value in ['not-found','not-supported','rate-limited','read-only','not available','authentication failed','permission denied','too many requests','invalid argument','TokenExpired','PermissionDenied']:
  for sep in [': ',' is ']:
   text=f'{label}{sep}"{value}"; retry.';add('auth-prose',text,expected=text,note='Operational diagnostic words after a label; inspect false positives individually')
for n in [3,4,8,16,64,70,74,80,81,96]:
 value='req_'+('Ab7c'*(n//4+1))[:n]
 add('request-id',f'Request {value} failed.',expected=f'Request {value} failed.' if len(value)<=80 and len(value)>=8 else None,secret=value if len(value)>80 else None,note='Prose identifier length; bounds independently assessed')
for value in ['Qr6Nonce9','dXNlcjpwYXNz']:
 for scheme in ['Token','Bearer']:
  for label,sep in [('two-spaces','  '),('tab','\t'),('LF','\n'),('CRLF','\r\n')]:
   add('sixteen-observations',f'{scheme}{sep}{value} rejected',secret=value,note=f'{scheme}/{label}/{value}')
for text in ['key is rate-limited','auth is read-only','credentials are invalid','key is not-found','Token requests are limited','secret is temporary','secret is unsupported']:
 add('natural-auth-prose',text,expected=text)
(E/'corpus.jsonl').write_text(''.join(json.dumps(x,ensure_ascii=False)+'\n' for x in rows));(E/'corpus-manifest.json').write_text(json.dumps(dict(rows=len(rows),groups={g:sum(x['group']==g for x in rows) for g in sorted({x['group'] for x in rows})}),indent=2));print(len(rows))
