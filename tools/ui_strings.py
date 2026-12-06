"""List the English UI strings (static text in the pages + quoted UI text in scripts), to keep
the German dictionary (crates/app/ui/i18n-de.js) complete. Prints strings that have no translation."""
import html
import pathlib
import re
import sys

ui = pathlib.Path(__file__).resolve().parents[1] / "crates" / "app" / "ui"
found = set()
for f in list(ui.glob("*.html")) + [ui / "app.js"]:
    s = f.read_text(encoding="utf-8")
    body = re.sub(r"<style.*?</style>", "", s, flags=re.S)
    # text between tags
    for m in re.finditer(r">([^<>{}$`]+)<", body):
        t = html.unescape(m.group(1)).strip()
        if re.search(r"[A-Za-z]{2}", t) and not t.startswith(("import", "const", "//")):
            found.add(t)
    # attributes
    for m in re.finditer(r'(?:placeholder|title|aria-label)="([^"$]+)"', body):
        found.add(html.unescape(m.group(1)).strip())
    # quoted strings in scripts that look like UI text
    for m in re.finditer(r"""(['"])([A-Z][^'"\\$`<>]{2,}?)\1""", s):
        t = m.group(2).strip()
        if " " in t or t[:1].isupper() and len(t) > 3 and not re.match(r"^[A-Z_]+$", t):
            if not re.search(r"[{}();=]|\.js|\.html|^[A-Z][a-z]+[A-Z]", t):
                found.add(t)
dict_file = ui / "i18n-de.js"
have = set()
if dict_file.exists():
    have = set(re.findall(r"^\s*'((?:[^'\\]|\\.)*)':", dict_file.read_text(encoding="utf-8"), re.M))
    have = {h.replace("\\'", "'") for h in have}
missing = sorted(t for t in found if t not in have)
print(f"{len(found)} strings, {len(missing)} without German")
if "-v" in sys.argv:
    for t in missing:
        print(repr(t))
