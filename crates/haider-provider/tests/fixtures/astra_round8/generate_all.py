import pathlib,subprocess,sys
E=pathlib.Path(__file__).parent
for name in ['make_corpus.py','append_corpus.py','finalize_draft.py','extend_spacing.py','extend_routes.py','extend_request_ids.py','extend_numeric_controls.py']:
 subprocess.run([sys.executable,str(E/name)],check=True)
