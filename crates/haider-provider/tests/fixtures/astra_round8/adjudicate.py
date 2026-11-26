import json,pathlib,collections,math,hashlib
E=pathlib.Path(__file__).parent
rows=[json.loads(x) for x in (E/'adjudication-inputs.jsonl').read_text().split('\n') if x]
weak_ids={'request-id-length-129','request-id-length-132','request-id-length-180'}
widened_routes={'wave-route-6-plain','wave-route-6-reqwest','wave-route-6-quoted'}
for r in rows:
 r['asserted']=bool(r['expected'] is not None or r['secret']) and r['id'] not in weak_ids
 r['leak_in_scope']=r['canonical_full_value_visible'] and r['id'] not in weak_ids
 r['base_leak_in_scope']=r['base_canonical_full_value_visible'] and r['id'] not in weak_ids
 r['new_leak']=r['introduced_canonical_full_value_visible'] and r['id'] not in weak_ids
 r['over_mask_in_scope']=r['over_mask']
 r['new_or_widened_over_mask']=r['introduced_over_mask'] or r['id'] in widened_routes
 r['decision']='observation' if not r['asserted'] else 'pass'
 r['finding']=None
 if r['leak_in_scope']:
  r['decision']='new leak' if r['new_leak'] else 'pre-existing exposure'
  r['finding']='F6' if r['group']=='address' else 'F2' if r['group']=='request-id-boundary' else 'F1'
 if r['over_mask_in_scope']:
  r['decision']='new or widened over-mask' if r['new_or_widened_over_mask'] else 'pre-existing over-mask'
  r['finding']={'auth-prose':'F3','natural-auth-prose':'F3','operational-numbers':'F4','wave-route':'F5'}[r['group']]
(E/'adjudicated-results.jsonl').write_text(''.join(json.dumps(r,ensure_ascii=False)+'\n' for r in rows))
keys=['asserted','leak_in_scope','base_leak_in_scope','new_leak','over_mask_in_scope','new_or_widened_over_mask']
summary={'rows':len(rows),'distinct_inputs':len({r['input'] for r in rows}),'totals':{k:sum(r[k] for r in rows) for k in keys},'distinct_new_leak_inputs':len({r['input'] for r in rows if r['new_leak']}),'distinct_new_or_widened_over_mask_inputs':len({r['input'] for r in rows if r['new_or_widened_over_mask']}),'by_group':{g:{'rows':sum(r['group']==g for r in rows),**{k:sum(r[k] for r in rows if r['group']==g) for k in keys}} for g in sorted({r['group'] for r in rows})},'by_finding':{f:{k:sum(r[k] for r in rows if r['finding']==f) for k in keys} for f in ['F1','F2','F3','F4','F5','F6']},'adjudication_notes':[
'Fixtures and raw outputs remain unchanged. The earlier automated raw-presence files are screening data, not final verdicts.',
'Three repeated Ab7c IDs longer than 128 bytes are observations: outside the public-ID exception does not itself establish credential entropy. They remain visible on both sides and are excluded from leak counts.',
'Twenty-four CamelCase status values and two bare Token values had no assertion oracle before execution; they remain observations.',
'Three Grok route rows were already over-masked on the wave, but retained format=credits. The candidate newly hides that fixed metadata, so these are widened over-masks in addition to the seven escaped-route rows with a previously exact output.',
'All 1092 address failures expose the complete canonical address; no partial-only address mismatch remains. Exposure was already present on the wave.',
'Counts are generated input rows, each evaluated through three classifiers. Duplicate inputs are retained and disclosed separately.'
]}
(E/'adjudicated-summary.json').write_text(json.dumps(summary,indent=2)+'\n')
# Compact review tables, with concrete input/output spelling retained in the JSONL above.
lines=['| Group | Rows | Wave leaks | Candidate leaks | New leaks | Candidate over-masks | New/widened over-masks |','| --- | ---: | ---: | ---: | ---: | ---: | ---: |']
for g,r in summary['by_group'].items():lines.append(f"| {g} | {r['rows']} | {r['base_leak_in_scope']} | {r['leak_in_scope']} | {r['new_leak']} | {r['over_mask_in_scope']} | {r['new_or_widened_over_mask']} |")
(E/'adjudicated-table.md').write_text('\n'.join(lines)+'\n')
print(json.dumps({k:v for k,v in summary.items() if k not in ['by_group','adjudication_notes']},indent=2))
