import json,pathlib,hashlib
E=pathlib.Path(__file__).parent;rows=[json.loads(x) for x in (E/'corpus.jsonl').read_text().split('\n') if x]
seps=[('space',' '),('two-space','  '),('three-space','   '),('tab','\t'),('space-tab',' \t'),('tab-space','\t '),('LF','\n'),('CR','\r'),('CRLF','\r\n'),('LF-space','\n '),('VT','\v'),('FF','\f'),('NBSP','\u00a0'),('two-NBSP','\u00a0\u00a0'),('EM-space','\u2003'),('two-EM-space','\u2003\u2003'),('line-separator','\u2028'),('two-line-separator','\u2028\u2028')]
for scheme in ['Bearer','bearer','BEARER','Token','token','TOKEN','Basic']:
 for value in ['Qr6Nonce9','dXNlcjpwYXNz']:
  for sepname,sep in seps:
   for mode in ['literal','percent','unicode']:
    encoded=sep if mode=='literal' else ''.join(f'%{b:02X}' for b in sep.encode()) if mode=='percent' else ''.join(f'\\u{ord(c):04x}' for c in sep)
    for context in ['prose','quoted','field']:
     v='"'+value+'"' if context=='quoted' else value
     text=f'Denied {scheme}{encoded}{v}; retry.'
     if context=='field':text='Authorization: '+text.removeprefix('Denied ')
     rows.append(dict(id=f'spacing-class-{len(rows):05d}',group='spacing-class',input=text,secret=value,expected=None,note=f'{scheme}/{sepname}/{mode}/{context}'))
raw=''.join(json.dumps(x,ensure_ascii=False)+'\n' for x in rows);(E/'corpus.jsonl').write_text(raw);(E/'corpus-manifest.json').write_text(json.dumps(dict(rows=len(rows),sha256=hashlib.sha256(raw.encode()).hexdigest(),groups={g:sum(x['group']==g for x in rows) for g in sorted({x['group'] for x in rows})}),indent=2));print(len(rows),hashlib.sha256(raw.encode()).hexdigest())
