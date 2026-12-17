"""Verify the current public plugin download against both sources and the guide."""
import hashlib
import json
from pathlib import Path
from zipfile import ZipFile

docs = Path(__file__).resolve().parents[1] / 'docs'
bundle = docs / 'skill-bundles' / 'struct-observability'
version = json.loads((bundle / 'plugin.json').read_text())['version']
archive = docs / 'downloads' / f'struct-observability-{version}.zip'
# The docs host may not serve ZIP and text files. Link the exact historical bytes.
mirror = 'https://raw.githubusercontent.com/struct-dot-ai/struct/e2f09246f6bc0d8f11487846b10986fe01362e4d/docs/downloads/'
quickstart = (docs / 'quickstart.mdx').read_text()
if '](/mcp/plugin)' not in quickstart or f']({mirror}{archive.name})' not in quickstart:
    raise SystemExit('Quickstart must link to the plugin guide and the pinned legacy download')
notice = docs / 'downloads' / 'struct-observability-LICENSE.txt'
if notice.read_bytes() != (docs.parent / 'LICENSE').read_bytes():
    raise SystemExit('The standalone skill notice must match the project license')
for guide in (quickstart, (docs / 'mcp/capy.mdx').read_text()):
    if f']({mirror}{notice.name})' not in guide or '](/downloads/struct-observability' in guide:
        raise SystemExit('Link the pinned skill notice and avoid local download links')
historical = {
    '0.3.0': 'ad4f1f2ffadb63c69230b0ea536a9a4e42e4dc7f178e9dd2c258fab4cc49da0c',
    '0.3.1': 'b0260ed6a503f6de4dafd73450dba7d992257714917e865b608334c271b902f1',
    '0.3.2': 'a165c4d5420dafba6f93e66a0a2a39b6051177c2f53051295f7aa5cfd8fe2594',
}
redirects = json.loads((docs / 'docs.json').read_text())['redirects']
for name in [notice.name, *(f'struct-observability-{v}.zip' for v in historical)]:
    targets = [r['destination'] for r in redirects if r['source'] == f'/downloads/{name}']
    if targets != [mirror + name]:
        raise SystemExit(f'Expected one version-preserving redirect for {name}')
legacy = set()
for release, expected in historical.items():
    path = notice.parent / f'struct-observability-{release}.zip'
    if hashlib.sha256(path.read_bytes()).hexdigest() != expected:
        raise SystemExit(f'Historical archive changed: {path.name}')
    legacy.add(path)
for path in sorted(notice.parent.glob('*.zip')):
    if path in legacy:
        continue
    with ZipFile(path) as download:
        grants = [entry for entry in download.namelist()
                  if entry == 'LICENSE' or entry.endswith('/LICENSE')]
        if not grants or any(download.read(name) != notice.read_bytes() for name in grants):
            raise SystemExit(f'Check the included license in {path.name}')
files = {p.relative_to(bundle).as_posix(): p for p in bundle.rglob('*') if p.is_file()}
with ZipFile(archive) as download:
    entries = sorted(item.filename for item in download.infolist() if not item.is_dir())
    if entries != sorted(files):
        raise SystemExit(f'Unexpected archive contents in {archive.name}')
    for name, source in files.items():
        if download.read(name) != source.read_bytes():
            raise SystemExit(f'Rebuild {archive.name} after changing {name}')
print(f'Checked {archive.name} against {len(files)} source files and the quickstart')
