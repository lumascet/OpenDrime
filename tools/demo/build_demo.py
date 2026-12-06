"""Build a browser-viewable copy of the UI with a fake backend, for README screenshots.

Copies crates/app/ui/* to target/demo-ui/, adds mock-tauri.js and loads it as the first script of every
page, so the pages run in any browser with invented demo data. crates/app/ui itself is not changed.

    python tools/demo/build_demo.py
    python -m http.server 8765 --bind 127.0.0.1 --directory target/demo-ui
"""
import pathlib
import re
import shutil

here = pathlib.Path(__file__).resolve().parent
repo = here.parents[1]
ui = repo / "crates" / "app" / "ui"
out = repo / "target" / "demo-ui"

if out.exists():
    shutil.rmtree(out)
shutil.copytree(ui, out)
shutil.copy2(here / "mock-tauri.js", out / "mock-tauri.js")

tag = '<script src="mock-tauri.js"></script>\n'
for page in sorted(out.glob("*.html")):
    html = page.read_text(encoding="utf-8")
    m = re.search(r"<script\b", html)
    if m:
        html = html[: m.start()] + tag + html[m.start():]
    else:
        html = html.replace("</head>", tag + "</head>", 1)
    page.write_text(html, encoding="utf-8")
    print(f"demo page: {page.relative_to(repo)}")
# frame.html?src=popup.html&w=400&h=660 shows a page at an exact viewport size; headless browsers
# have a minimum window width (~500 px), smaller windows like the popup need this
(out / "frame.html").write_text(
    """<!doctype html><meta charset="utf-8"><title>frame</title><meta name="color-scheme" content="light dark">
<style>:root{color-scheme:light dark}html,body{margin:0;background:transparent;overflow:hidden}iframe{border:0;display:block;background:transparent}</style>
<iframe id="f" allowtransparency="true"></iframe>
<script>const q=new URLSearchParams(location.search),f=document.getElementById('f');
f.style.width=(q.get('w')||400)+'px';f.style.height=(q.get('h')||660)+'px';f.src=q.get('src')||'popup.html';</script>
""",
    encoding="utf-8",
)
print(f"done: {out}")
