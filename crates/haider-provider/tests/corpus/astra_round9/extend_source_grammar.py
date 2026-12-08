import json,pathlib,itertools,urllib.parse
E=pathlib.Path(__file__).parent;p=E/'fresh-corpus.jsonl';rows=[json.loads(s) for s in p.read_text().split('\n') if s]
forms={
'java-inner':'at com.synthetic.ProviderDiagnostic$ResponseHandler.handle(ProviderDiagnostic.java:42)',
'java-lambda':'at com.synthetic.ProviderDiagnostic.lambda$sendRequest$0(ProviderDiagnostic.java:42)',
'kotlin-default':'at com.synthetic.ProviderDiagnostic.sendRequest$default(ProviderDiagnostic.kt:42)',
'dotnet-nested':'at Synthetic.ProviderDiagnostic+ResponseHandler.Handle()',
'rust-macro':'error in convert_provider_response_to_dictionary! at src/provider.rs:42:19',
'rust-result':'failed expression convert_provider_response_to_dictionary? at src/provider.rs:42:19',
'ruby-bang':"provider.rb:42:in `convert_provider_response_to_dictionary!'",
'ruby-predicate':"provider.rb:42:in `valid_provider_response_dictionary?'",
'js-arrow':'at Object.convertProviderResponseToDictionary [as convert] (provider.js:42:19)',
'plain-camel':'at ProviderDiagnosticResponseHandler.handle (provider.js:42:19)',
'plain-snake':'at convert_provider_response_to_dictionary (src/provider.rs:42:19)',
'csharp-generic':'at Synthetic.ProviderDiagnostic.ConvertResponse<T>()',
'cpp-template':'at Synthetic::ProviderDiagnostic::ConvertResponse<T>()',
}
encs={'plain':lambda s:s,'percent':lambda s:urllib.parse.quote(s,safe=''),'unicode':lambda s:''.join('\\u%04x'%ord(c) for c in s)}
for name,base in forms.items():
 for en,enc in encs.items():
  for prefix in ['','Provider error: ','Unavailable; ']:
   s=prefix+enc(base);rows.append(dict(id=f'fresh-{len(rows):05}',group='language-frames',input=s,expected=s,secret=None,why=name+'/'+en))
p.write_text(''.join(json.dumps(r,ensure_ascii=False)+'\n' for r in rows));print('fresh records',len(rows))
