import json,pathlib,collections,unicodedata,urllib.parse,re,html
E=pathlib.Path(__file__).parent
# Independent evidence comparison only; not a reimplementation used to mask text.
def canonical(s):
 for _ in range(8):
  before=s;s=urllib.parse.unquote(s)
  s=re.sub(r'\\u([0-9a-fA-F]{4})',lambda m:chr(int(m[1],16)),s)
  s=re.sub(r'(?:\\x[0-9a-fA-F]{2})+',lambda m:bytes(int(x,16) for x in re.findall(r'\\x([0-9a-fA-F]{2})',m[0])).decode('utf-8','replace'),s)
  s=html.unescape(s);s=unicodedata.normalize('NFKC',s)
  s=''.join(c for c in s if c not in '\u034f\u200d\u202e\ufe0f\U000e0061')
  if s==before:break
 return s
rows=[json.loads(x) for x in (E/'comparison.jsonl').read_text().split('\n') if x];rows=[r for r in rows if r['classifier']=='openai']
for r in rows:
 r['canonical_full_value_visible']=bool(r.get('secret') and canonical(r['secret']) in canonical(r['actual']))
 r['base_canonical_full_value_visible']=bool(r.get('secret') and r['before'] is not None and canonical(r['secret']) in canonical(r['before']))
 r['introduced_canonical_full_value_visible']=r['canonical_full_value_visible'] and r['before'] is not None and not r['base_canonical_full_value_visible']
(E/'adjudication-inputs.jsonl').write_text(''.join(json.dumps(r,ensure_ascii=False)+'\n' for r in rows))
fields=['canonical_full_value_visible','base_canonical_full_value_visible','introduced_canonical_full_value_visible','over_mask','introduced_over_mask','address_mismatch']
summary={g:{k:sum(r[k] for r in rows if r['group']==g) for k in fields} for g in sorted({r['group'] for r in rows})}
spacing=[]
for scheme in ['Bearer','bearer','BEARER','Token','token','TOKEN','Basic']:
 for sep in ['space','two-space','three-space','tab','space-tab','tab-space','LF','CR','CRLF','LF-space','VT','FF','NBSP','two-NBSP','EM-space','two-EM-space','line-separator','two-line-separator']:
  selected=[r for r in rows if r['group']=='spacing-class' and r['note'].split('/')[:2]==[scheme,sep]]
  spacing.append(dict(scheme=scheme,separator=sep,rows=len(selected),**{k:sum(r[k] for r in selected) for k in fields[:3]}))
(E/'matrix-summary.json').write_text(json.dumps(dict(groups=summary,spacing=spacing),indent=2))
for group in ['sixteen-observations','wave-route','request-id-boundary']:
 (E/(group+'-review.json')).write_text(json.dumps([r for r in rows if r['group']==group],ensure_ascii=False,indent=2))
print(json.dumps(summary,indent=2))
