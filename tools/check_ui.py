"""Syntax-check the UI's JavaScript (inline module scripts of every page + app.js) with node.
Run by build.ps1 before compiling: a syntax error would otherwise only show as an empty window."""
import pathlib
import re
import subprocess
import sys
import tempfile

ui = pathlib.Path(__file__).resolve().parents[1] / "crates" / "app" / "ui"
bad = 0
with tempfile.TemporaryDirectory() as tmp:
    for page in sorted(ui.glob("*.html")):
        for i, m in enumerate(re.finditer(r"<script[^>]*>(.*?)</script>", page.read_text(encoding="utf-8"), re.S)):
            f = pathlib.Path(tmp) / f"{page.stem}-{i}.mjs"
            f.write_text(m.group(1), encoding="utf-8")
            r = subprocess.run(["node", "--check", str(f)], capture_output=True, text=True)
            if r.returncode != 0:
                bad += 1
                print(f"UI syntax error in {page.name} (script {i}):\n{r.stderr.strip()}\n")
    r = subprocess.run(["node", "--check", str(ui / "app.js")], capture_output=True, text=True)
    if r.returncode != 0:
        bad += 1
        print(f"UI syntax error in app.js:\n{r.stderr.strip()}\n")
print("UI scripts OK" if not bad else f"{bad} UI script(s) broken")
sys.exit(1 if bad else 0)
