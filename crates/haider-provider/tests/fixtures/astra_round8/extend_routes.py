import json,pathlib,hashlib
E=pathlib.Path(__file__).parent;rows=[json.loads(x) for x in (E/'corpus.jsonl').read_text().split('\n') if x]
routes=['https://chatgpt.com/backend-api/wham/usage','https://chatgpt.com/backend-api/wham/rate-limit-reset-credits','https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume','https://api.anthropic.com/api/oauth/usage','https://api.anthropic.com/api/oauth/profile','https://api.kimi.com/coding/v1/usages','https://cli-chat-proxy.grok.com/v1/billing?format=credits']
for n,url in enumerate(routes):
 for form in ['plain','reqwest','quoted','escaped']:
  route=url.replace('/','\\/') if form=='escaped' else url
  text=f'Provider request failed for {route}; retry.' if form=='plain' else f'error sending request for url ({route}): timeout' if form=='reqwest' else f'Provider endpoint "{route}" unavailable.'
  rows.append(dict(id=f'wave-route-{n}-{form}',group='wave-route',input=text,expected=text,secret=None,note='Fixed candidate repository endpoint in usage.rs or oauth_identity.rs; no request sent'))
raw=''.join(json.dumps(x,ensure_ascii=False)+'\n' for x in rows);(E/'corpus.jsonl').write_text(raw);(E/'corpus-manifest.json').write_text(json.dumps(dict(rows=len(rows),sha256=hashlib.sha256(raw.encode()).hexdigest(),groups={g:sum(x['group']==g for x in rows) for g in sorted({x['group'] for x in rows})}),indent=2));print(len(rows),hashlib.sha256(raw.encode()).hexdigest())
