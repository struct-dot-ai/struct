"""Verify the current public plugin download against both sources and the guide."""
import hashlib
import json
from pathlib import Path
from zipfile import ZipFile

docs = Path(__file__).resolve().parents[1] / 'docs'
bundle = docs / 'skill-bundles' / 'struct-observability'
version = json.loads((bundle / 'plugin.json').read_text())['version']
archive = docs / 'downloads' / f'struct-observability-{version}.zip'
guide = (docs / 'quickstart.mdx').read_text()
# The guide works even when the docs host cannot serve ZIPs. Preserve old URLs too.
snapshot = 'e2f09246f6bc0d8f11487846b10986fe01362e4d'
origin = f'https://raw.githubusercontent.com/struct-dot-ai/struct/{snapshot}/docs'
redirects = json.loads((docs / 'docs.json').read_text())['redirects']


def check_link(path, *, in_guide):
    source = f'/downloads/{path.name}'
    url = origin + source
    targets = [rule['destination'] for rule in redirects if rule['source'] == source]
    if targets != [url]:
        raise SystemExit(f'Expected exactly one redirect from {source} to {url}')
    if in_guide and f']({url})' not in guide:
        raise SystemExit(f'Quickstart must link to {url}')


check_link(archive, in_guide=True)
# Previously distributed ZIPs are immutable. Their license ships alongside them.
notice = docs / 'downloads' / 'struct-observability-LICENSE.txt'
if notice.read_bytes() != (docs.parent / 'LICENSE').read_bytes():
    raise SystemExit('The standalone skill notice must match the project license')
check_link(notice, in_guide=True)
historical = {
    '0.3.0': 'ad4f1f2ffadb63c69230b0ea536a9a4e42e4dc7f178e9dd2c258fab4cc49da0c',
    '0.3.1': 'b0260ed6a503f6de4dafd73450dba7d992257714917e865b608334c271b902f1',
    '0.3.2': 'a165c4d5420dafba6f93e66a0a2a39b6051177c2f53051295f7aa5cfd8fe2594',
}
legacy = set()
for release, expected in historical.items():
    path = notice.parent / f'struct-observability-{release}.zip'
    if hashlib.sha256(path.read_bytes()).hexdigest() != expected:
        raise SystemExit(f'Historical archive changed: {path.name}')
    if path != archive:
        check_link(path, in_guide=False)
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
