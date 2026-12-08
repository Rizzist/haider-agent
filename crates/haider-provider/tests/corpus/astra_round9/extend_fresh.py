import json,pathlib,itertools
E=pathlib.Path(__file__).parent
p=E/'fresh-corpus.jsonl';rows=[json.loads(s) for s in p.read_text().split('\n') if s]
# Valid source grammar adjacent to long names. Compare bare and punctuated forms.
names=['convert_response_to_dictionary','parse_provider_error_response','MyAppConvertToDictionaryValue','ProviderDiagnosticResponseHandler']
for name,form in itertools.product(names,['{}','{}!','{}?','&{}','*{}','self.{}','crate::{}','com.synthetic.Provider${}','Synthetic.Provider+{}','${}']):
 value=form.format(name)
 for template in ['at {} (src/provider.rs:42:19)','Function {} failed.','Frame: {}']:
  s=template.format(value);rows.append(dict(id=f'fresh-{len(rows):05}',group='source-expression',input=s,expected=s,secret=None,why='Whole source atom / punctuation mirror controls; language suitability reviewed separately'))
p.write_text(''.join(json.dumps(r,ensure_ascii=False)+'\n' for r in rows))
print('fresh records',len(rows))
