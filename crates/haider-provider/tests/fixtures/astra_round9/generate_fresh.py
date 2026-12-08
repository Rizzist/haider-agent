import json,pathlib,random,urllib.parse,unicodedata,itertools
E=pathlib.Path(__file__).parent
rows=[]
def add(group,text,secret=None,expected=None,why=''):
 rows.append(dict(id=f'fresh-{len(rows):05}',group=group,input=text,secret=secret,expected=expected,why=why))
def fullwidth(s):return ''.join(chr(ord(c)+0xfee0) if 33<=ord(c)<=126 else c for c in s)
def pct(s):return ''.join('%%%02X'%b for b in s.encode())
encs={'plain':lambda s:s,'percent':pct,'percent2':lambda s:pct(pct(s)),'hex':lambda s:''.join('\\x%02x'%b for b in s.encode()),'unicode':lambda s:''.join('\\u%04x'%ord(c) for c in s),'html':lambda s:''.join('&#%d;'%ord(c) for c in s),'fullwidth':fullwidth,'nfd':lambda s:unicodedata.normalize('NFD',s),'cgj':lambda s:'\u034f'.join(s),'bidi':lambda s:'\u2066'.join(s),'tag':lambda s:'\U000e0061'.join(s)}
# Entire original spans, including punctuation/local grammar and mixed separators.
for local,at,dot,en in itertools.product(['qa23.café','rue23+test','"qa23 person"'],['@','(at)','[at]',' at ','-at-'],['.',' dot ','(dot)','[dot]','-dot-'],encs):
 raw=encs[en](local+at+'synthetic'+dot+'example')
 add('address',f'Email {raw}; retry.',raw,'Email [email redacted]; retry.',f'{at!r}/{dot!r}/{en}')
# Independently generated credentials, varied Unicode whitespace and punctuation.
rng=random.Random(230208)
values=[''.join(rng.choice('QWERTYabcdmnpq234679') for _ in range(14)) for _ in range(4)]
for scheme,gap,value,en in itertools.product(['Bearer','TOKEN','Basic'],['  ','\t ','\r\n','\u2009\u200a','\u202f','\u205f','\u3000','\u2029'],values,['plain','percent','unicode']):
 raw=encs[en](value); text=f'Denied {scheme}{encs[en](gap)}{raw}; retry.'
 add('scheme',text,raw,why=f'{scheme}/{gap!r}/{en}')
# Label, plural, namespace and separators. These values satisfy the agreed shape rule.
for label,sep,value,en in itertools.product(['key','API keys','Credentials','refresh_token','authorization','client-secret'],['=',': ',' is '],values,['plain','unicode']):
 raw=encs[en](value); add('label',f'Denied {label}{sep}{raw}; retry.',raw,why=en)
# Preserve ordinary useful diagnostics, compound status words and no-separator controls.
for label,sep,phrase in itertools.product(['API key','token','secret','password','credentials','auth'],[' is ',': ','='],['not-found','not-supported','read-only','rate-limited','not available','permission denied','temporarily unavailable','no-longer-valid','case-sensitive','not-yet-active']):
 s=f'{label}{sep}{phrase}';add('prose-compound',s,expected=s)
for scheme,gap,phrase in itertools.product(['Token','Bearer','Basic'],[' ','  ','\t','\n','\u3000'],['expired','invalid','realm','not available','permission denied','temporarily unavailable']):
 s=scheme+gap+phrase;add('scheme-prose',s,expected=s)
# Repeated public code lists and arithmetic-like operational sequences.
for lead,sep,codes in itertools.product(['HTTP statuses: ','Retry steps: ','Batch sizes: ','Counts: '],[', ',' / ',' ','; ','\t'],['100 200 300','200 201 202 429','16 32 64 128','1000 2000 3000','128 256 512 1024']):
 s=lead+sep.join(codes.split())+'; retry.';add('short-numbers',s,expected=s)
for value,en in itertools.product(['372849615','372 84 9615','+37 (284) 961 5023','4123 6789 4521 6738','372849615,987654321'],encs):
 raw=encs[en](value);add('long-number',f'Identifier {raw}; retry.',raw,why=en)
# Complete public IDs and adjoining non-separators (combining mark/punctuation siblings).
for length in [7,24,64,124]:
 val='req_'+''.join(rng.choice('ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789') for _ in range(length))
 for punct in ['', '.', ':', ',', ';', ')', '"']:
  s='Request '+val+punct;add('request-id-keep',s,expected=s)
 for suffix in ['\u0300','\u20dd','\u093e','\u05b0','+Qr6Nonce9','=Qr6Nonce9',':Qr6Nonce9','/Qr6Nonce9','é']:
  for en in ['plain','percent','unicode']:
   raw=encs[en](val+suffix);add('request-id-boundary','Request '+raw+'; retry.',raw,why=en)
# Fixed public routes and model/status/stack diagnostics retain original spelling.
routes=['https://chatgpt.com/backend-api/wham/usage','https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume','https://api.anthropic.com/api/oauth/profile','https://api.kimi.com/coding/v1/usages','https://cli-chat-proxy.grok.com/v1/billing?format=credits','https://api.openai.com/v1/responses','https://api.anthropic.com/v1/messages']
for route,en,wrapper in itertools.product(routes,['plain','percent','unicode','html'],['Error at {}; retry.','error sending request for url ({}): unavailable','"{}"']):
 s=wrapper.format(encs[en](route));add('public-route',s,expected=s)
for model,host,en in itertools.product(['Payload Too Large','DeepSeek Reasoner','Claude Sonnet','HTTP 503','RESOURCE_EXHAUSTED','worker7','client.rs','model gpt-4.1-mini'],['api.synthetic.example','status.synthetic.example','api.deepseek.com'],['plain','fullwidth','unicode']):
 s=encs[en](f'{model} at {host}; retry.');add('ordinary-prose',s,expected=s)
for text in ['at app.Client.run (client.js:42:19)','at Ns.Type.Method()','at core::provider::dispatch (src/provider.rs:42:19)','Timestamp 2026-12-08T02:25:19Z; retry.','Elapsed 123.456789012s; retry.','API key expired. Please renew.','security token included in the request is invalid','Usage limit reached; retry in 300 seconds.']:
 for en in encs:
  s=encs[en](text);add('frame-time-prose',s,expected=s)
# Address-bearing account/OAuth errors, query secrets, credentials and request echoes.
for i in range(30):
 secret=f'qa23.person{i}@synthetic.example'
 for text in [f'Account {secret} has reached its usage limit.',f'invalid_grant for {secret}; sign in again.',f'Account binding rejected for {secret}.']:
  add('wave-account',text,secret)
 value='Qr23'+''.join(rng.choice('abcdef0123456789ABCDEF') for _ in range(24))
 for text in [f'URL https://api.synthetic.example/v1/messages?token={value}',f'URL https://qa23:{value}@api.synthetic.example/v1/messages',f'Credential sk-proj-{value}',f'Credential xai-{value}',f'Credential eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJxYTIzIn0.{value}']:
  add('credential',text,value)
 for key in ['messages','inputs','contents','prompt']:
  add('echo',f'Invalid request: {{"{key}":"private-text-qa23-{i}"}}',f'private-text-qa23-{i}')
# Documented limits, observed only.
for s in ['qorobin at synthetic','Token weakvalue','Bearer abcdefg','Token abcdefghijkl']:
 add('accepted-limit',s,expected=s)
(E/'fresh-corpus.jsonl').write_text(''.join(json.dumps(r,ensure_ascii=False)+'\n' for r in rows))
print('fresh records',len(rows),'distinct',len({r['input'] for r in rows}))
