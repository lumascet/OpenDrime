"""Read-only: count what Drime's tree listing returns, per ancestor; prints counts and sizes only."""
import os, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from common import *  # noqa: F401,F403  (paths, helpers)
import collections, json, subprocess
EXE = CLI
c, E, pages, empty = 0, {}, 0, 0
while True:
    t = subprocess.run([EXE, 'probe', 'sync/tree', '-q', 'workspaceId=0', '-q', 'limit=5000', '-q', f'cursor={c}', '--raw'], capture_output=True).stdout.decode('utf-8', 'replace')
    v = json.loads(t[t.index('{'):])
    pages += 1; empty += not v.get('entries')
    E.update({x['id']: x for x in v.get('entries', [])})
    if not v.get('has_more') or v['next_cursor'] <= c:
        break
    c = v['next_cursor']
print('pages', pages, 'empty', empty, 'entries', len(E), 'has_more at end', v.get('has_more'))
f = [x for x in E.values() if x.get('type') != 'folder']
print('files', len(f), 'folders', len(E) - len(f), f'sum of file sizes {sum(int(x.get("file_size") or 0) for x in f)/1e9:.1f} GB')
orphans = [x for x in E.values() if x.get('parent_id') and x['parent_id'] not in E]
print('entries whose parent is not listed:', len(orphans))


def root_path(x):
    names = []
    while x:
        names.append(x['name'])
        p = x.get('parent_id')
        if p and p not in E:
            names.append('?')
        x = E.get(p) if p else None
    return '/'.join(reversed(names[-2:] if len(names) > 2 else names))


print(collections.Counter(root_path(x) for x in E.values()).most_common(6))
for i in (1064037457, 1061094079):
    print(i, E.get(i, {}).get('name'), 'children listed:', sum(x.get('parent_id') == i for x in E.values()))
