import json, pathlib, urllib.parse, unicodedata, base64
E=pathlib.Path(__file__).parent
rows=[]
def add(group, text, expected=None, secret=None, note=''):
 rows.append(dict(id=f'{group}-{sum(x["group"]==group for x in rows):04d}',group=group,input=text,expected=expected,secret=secret,note=note))
def enc(s,style):
 if style=='literal': return s
 if style=='percent': return ''.join(f'%{b:02X}' for b in s.encode())
 if style=='percent2': return enc(s,'percent').replace('%','%25')
 if style=='hex': return ''.join(f'\\x{b:02x}' for b in s.encode())
 if style=='unicode': return ''.join(f'\\u{ord(c):04x}' for c in s)
 if style=='html': return ''.join(f'&#{ord(c)};' for c in s)
 if style=='fullwidth': return ''.join(chr(ord(c)+0xfee0) if '!'<=c<='~' else c for c in s)
 if style=='nfd': return unicodedata.normalize('NFD',s)
 return style.join(s)
styles=['literal','percent','percent2','hex','unicode','html','fullwidth','nfd','\u034f','\u200d','\u202e','\ufe0f','\U000e0061']
for n in range(12):
 local=f'qa{n}.café'; domain='synthetic.example'
 for form in ['@','(at)','[at]',' at ','-at-']:
  for dot in ['.',' dot ','(dot)','[dot]']:
   raw=local+form+domain.replace('.',dot)
   for style in styles:
    value=enc(raw,style); add('address',f'Email {value}; retry.',expected='Email [email redacted]; retry.',secret=value)
# Secret shape and separator boundaries, independently selected fixture values.
for n in range(12):
 secret=f'Qv{n:02d}Blue7'
 for label in ['token','TOKEN','tokens','api key','API_KEYS','secret','password','credentials','auth','bearer']:
  for sep in ['=',': ',' is ']:
   add('label',f'Denied; {label}{sep}{secret}; retry.',secret=secret)
 for scheme in ['Token','Bearer','Basic','token','bearer']:
  for sep in [' ','  ','\t','\n','\r\n','\u00a0']:
   add('scheme',f'Denied; {scheme}{sep}{secret}; retry.',secret=secret,note='single-space rule for Token/Bearer; other separators assessed separately')
 for key in ['token','PASSWORD','secret','credentials','api_key']:
  add('json-label','Denied '+json.dumps({key:secret})+'; retry.',secret=secret)
 for key in ['input','messages','prompt','content','system','instructions','inputs','parts']:
  add('echo','Denied '+json.dumps({key:f'synthetic private request {n}'})+'; retry.',secret=f'synthetic private request {n}')
 for shape in ['sk-proj-QvBlue7'+'x'*32,'sk-ant-api03-QvBlue7'+'y'*48,'ghp_'+'QvBlue7'*6,base64.urlsafe_b64encode(b'{"alg":"HS256","typ":"JWT"}').decode().rstrip('=')+'.'+base64.urlsafe_b64encode(b'{"sub":"synthetic"}').decode().rstrip('=')+'.QvBlue7Signature']:
  add('known-credential',f'Denied {shape}; retry {n}.',secret=shape)
 for uri in [f'https://qa:Qv{n:02d}Blue7@api.synthetic.example/v1/messages',f'https://api.synthetic.example/v1/messages?token={secret}',f's3://synthetic.example/{secret}',f'api.synthetic.example/{secret}',f'https://api.synthetic.example/v1/{secret}/messages']:
  add('uri-secret',f'Denied {uri}; retry.',secret=secret if secret in uri else f'Qv{n:02d}Blue7')
 for digits in [f'12345678{n%10}',f'123-456-78{n%10}',f'１２３４５６７８{n%10}']:
  add('long-number',f'Project {digits} denied; retry.',secret=digits)
# Prose controls: exact preservation after the public presentation trims edges.
phrases=['Payload Too Large','Bad Gateway','Payment Required','Quota exceeded','Rate limited','Service Unavailable','DeepSeek Reasoner','Google Vertex','Claude Sonnet','OpenAI Codex','gpt-4.1','gemini-2.5-pro','worker3','db-primary','INVALID_REQUEST','invalid_request','System.InvalidOperationException','handler.rs','Request failed','Connection timed out']
for n in range(12):
 for phrase in phrases:
  for host in ['api.synthetic.example','api.deepseek.com']:
   text=f'{phrase} at {host}; retry in {n+1} seconds.'; add('prose',text,expected=text)
for n in range(20):
 for text in [f'API key expired. Please renew; retry in {n+1} seconds.',f'The security token included in the request is invalid; retry in {n+1} seconds.',f'Token expired; retry {n}.',f'Bearer realm unavailable; retry {n}.',f'Error at handler.rs:{n+1}:2',f'Stack trace: at ns.app.call(file.js:{n+1}:2)',f'POST https://api.anthropic.com/v1/messages failed ({n+1} attempts).',f'HTTP 429; limit 100; retry after {n+1} seconds.',f'2026-11-{n+1:02d}T12:34:56Z request failed',f'req_0123456789abcdefghij{n:02d} failed']:
  add('control',text,expected=text)
# Important mirror controls for matching across labels / public IDs.
for label in ['API key','key','token','secret','password','credential','auth']:
 for value in ['expired','is invalid','refresh required','QvBlue7x','RequestLimit','unsupported']:
  text=f'{label} {value}; retry.'
  add('no-separator',text,expected=text if label!='token' or value not in ['QvBlue7x','RequestLimit'] else None,note='Bare lowercase token follows case-insensitive HTTP scheme rule')
(E/'corpus.jsonl').write_text(''.join(json.dumps(x,ensure_ascii=False)+'\n' for x in rows))
(E/'corpus-manifest.json').write_text(json.dumps(dict(rows=len(rows),groups={g:sum(x['group']==g for x in rows) for g in sorted({x['group'] for x in rows})}),indent=2))
print((E/'corpus-manifest.json').read_text())
