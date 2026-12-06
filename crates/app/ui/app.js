// Shared helpers for all OpenDrime windows.
import { DE, PHRASES, NOUNS } from './i18n-de.js';
const T = window.__TAURI__;

// ---- language: 'auto' follows Windows; the choice is kept per PC (all windows share it)
function pickLang() {
  let pref = 'auto';
  try { pref = localStorage.getItem('od-lang') || 'auto'; } catch { /* storage unavailable */ }
  if (pref === 'de' || pref === 'en') return pref;
  return (navigator.language || 'en').toLowerCase().startsWith('de') ? 'de' : 'en';
}
export const LANG = pickLang();
export function setLanguage(pref) {
  try { localStorage.setItem('od-lang', pref); } catch { /* ignore */ }
}

/** Translate a UI string (exact text first, then phrases inside dynamic text). */
export function t(s) {
  if (LANG !== 'de' || s == null) return s;
  const str = String(s);
  const key = str.trim();
  if (!key) return str;
  const hit = DE[key];
  if (hit !== undefined) return str.replace(key, hit);
  let out = str;
  // "Uploaded · 17 B · Drive › x": translate each part on its own
  if (out.includes(' · ')) out = out.split(' · ').map((part) => { const k = part.trim(); return DE[k] !== undefined ? part.replace(k, DE[k]) : part; }).join(' · ');
  for (const [re, rep] of PHRASES) out = out.replace(re, rep);
  return out;
}

const ATTRS = ['placeholder', 'title', 'aria-label'];
function translateNode(n) {
  if (n.nodeType === 3) {
    const p = n.parentNode;
    if (!p || p.nodeName === 'SCRIPT' || p.nodeName === 'STYLE' || p.closest?.('code, textarea, [data-no-i18n]')) return;
    const v = t(n.data);
    if (v !== n.data) n.data = v;
  } else if (n.nodeType === 1) {
    if (n.closest('[data-no-i18n]')) return;
    for (const a of ATTRS) {
      const v = n.getAttribute(a);
      if (v) { const tv = t(v); if (tv !== v) n.setAttribute(a, tv); }
    }
    if (n.nodeName === 'TITLE') { const tv = t(n.textContent); if (tv !== n.textContent) n.textContent = tv; }
    for (const c of n.childNodes) translateNode(c);
  }
}
if (LANG === 'de') {
  document.documentElement.lang = 'de';
  const start = () => {
    translateNode(document.documentElement);
    new MutationObserver((muts) => {
      for (const m of muts) {
        if (m.type === 'characterData') translateNode(m.target);
        else if (m.type === 'attributes') translateNode(m.target);
        else m.addedNodes.forEach(translateNode);
      }
    }).observe(document.documentElement, { subtree: true, childList: true, characterData: true, attributes: true, attributeFilter: ATTRS });
  };
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', start); else start();
}
// native confirm() boxes get the translation too
const nativeConfirm = window.confirm.bind(window);
window.confirm = (m) => nativeConfirm(t(m));
export const invoke = (cmd, args) => T.core.invoke(cmd, args);
export const listen = (ev, cb) => T.event.listen(ev, (e) => cb(e.payload));
export const win = () => T.window.getCurrentWindow();

const P = {
  folder: '<path d="M3 7.5A2.5 2.5 0 0 1 5.5 5h3.6l2 2h7.4A2.5 2.5 0 0 1 21 9.5v8a2.5 2.5 0 0 1-2.5 2.5h-13A2.5 2.5 0 0 1 3 17.5z"/>',
  globe: '<circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3c2.5 2.7 3.7 5.7 3.7 9s-1.2 6.3-3.7 9c-2.5-2.7-3.7-5.7-3.7-9S9.5 5.7 12 3z"/>',
  more: '<circle cx="5" cy="12" r="1.3"/><circle cx="12" cy="12" r="1.3"/><circle cx="19" cy="12" r="1.3"/>',
  settings: '<path d="M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6z"/><path d="M19.4 15a1.7 1.7 0 0 0 .3 1.8l.1.1a2 2 0 1 1-2.8 2.8l-.1-.1a1.7 1.7 0 0 0-1.8-.3 1.7 1.7 0 0 0-1 1.5V21a2 2 0 1 1-4 0v-.1a1.7 1.7 0 0 0-1.1-1.5 1.7 1.7 0 0 0-1.8.3l-.1.1a2 2 0 1 1-2.8-2.8l.1-.1a1.7 1.7 0 0 0 .3-1.8 1.7 1.7 0 0 0-1.5-1H3a2 2 0 1 1 0-4h.1a1.7 1.7 0 0 0 1.5-1.1 1.7 1.7 0 0 0-.3-1.8l-.1-.1a2 2 0 1 1 2.8-2.8l.1.1a1.7 1.7 0 0 0 1.8.3H9a1.7 1.7 0 0 0 1-1.5V3a2 2 0 1 1 4 0v.1a1.7 1.7 0 0 0 1 1.5 1.7 1.7 0 0 0 1.8-.3l.1-.1a2 2 0 1 1 2.8 2.8l-.1.1a1.7 1.7 0 0 0-.3 1.8V9a1.7 1.7 0 0 0 1.5 1H21a2 2 0 1 1 0 4h-.1a1.7 1.7 0 0 0-1.5 1z"/>',
  pause: '<rect x="6.5" y="5" width="3.5" height="14" rx="1"/><rect x="14" y="5" width="3.5" height="14" rx="1"/>',
  play: '<path d="M7 5.5v13a1 1 0 0 0 1.5.9l10.5-6.5a1 1 0 0 0 0-1.7L8.5 4.6A1 1 0 0 0 7 5.5z"/>',
  check: '<path d="M20 6 9 17l-5-5"/>',
  checkCircle: '<circle cx="12" cy="12" r="9"/><path d="m8.5 12.2 2.4 2.4 4.8-5"/>',
  alert: '<circle cx="12" cy="12" r="9"/><path d="M12 7.5v5.5M12 16.4v.1"/>',
  cloudOff: '<path d="m3 3 18 18M8.5 8.6A5 5 0 0 0 6.3 18H17M20.6 16.3A4 4 0 0 0 17.5 10h-.6A7 7 0 0 0 10 6.1"/>',
  sync: '<path d="M20 11a8 8 0 0 0-14.3-4.7L4 8M4 4v4h4M4 13a8 8 0 0 0 14.3 4.7L20 16M20 20v-4h-4"/>',
  down: '<path d="M12 4v12m-5-5 5 5 5-5M5 20h14"/>',
  up: '<path d="M12 20V8m-5 5 5-5 5 5M5 4h14"/>',
  trash: '<path d="M4 7h16M10 11v6M14 11v6M6 7l1 12a2 2 0 0 0 2 2h6a2 2 0 0 0 2-2l1-12M9 7V4h6v3"/>',
  rename: '<path d="M4 20h4L19 9l-4-4L4 16z"/><path d="m13.5 6.5 4 4"/>',
  move: '<path d="M5 12h14m-4-4 4 4-4 4M9 5H5v14h4"/>',
  plus: '<path d="M12 5v14M5 12h14"/>',
  lock: '<rect x="5" y="10.5" width="14" height="10" rx="2.2"/><path d="M8 10.5V8a4 4 0 0 1 8 0v2.5"/>',
  unlock: '<rect x="5" y="10.5" width="14" height="10" rx="2.2"/><path d="M8 10.5V8a4 4 0 0 1 7.8-1.2"/>',
  user: '<circle cx="12" cy="8" r="4"/><path d="M4 21a8 8 0 0 1 16 0"/>',
  sliders: '<path d="M4 6h10M18 6h2M4 12h4M12 12h8M4 18h12M20 18h0"/><circle cx="16" cy="6" r="2"/><circle cx="10" cy="12" r="2"/><circle cx="18" cy="18" r="2"/>',
  gauge: '<path d="M12 14l4-4"/><path d="M3.5 17a9 9 0 1 1 17 0"/>',
  info: '<circle cx="12" cy="12" r="9"/><path d="M12 11v5M12 7.6v.1"/>',
  x: '<path d="M6 6l12 12M18 6 6 18"/>',
  min: '<path d="M6 12h12"/>',
  logout: '<path d="M15 4h3a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2h-3M10 16l-4-4 4-4M6 12h10"/>',
  external: '<path d="M14 4h6v6M20 4l-9 9M18 14v4a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h4"/>',
  chevron: '<path d="m9 6 6 6-6 6"/>',
  chevronDown: '<path d="m6 9 6 6 6-6"/>',
  chevronUp: '<path d="m6 15 6-6 6 6"/>',
  pin: '<path d="M12 17v4M8 3h8l-1 6 3 3v2H6v-2l3-3z"/>',
  link: '<path d="M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1"/><path d="M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1"/>',
  backup: '<path d="M3.5 12a8.5 8.5 0 1 0 2.6-6.1L3.5 8.5M3.5 4v4.5H8M12 7.5v4.8l3 1.8"/>',
  feather: '<path d="M20 4c-6 0-11 3-13 9l-2 7 7-2c6-2 9-7 9-13z"/><path d="M5 19 14 10"/>',
  shield: '<path d="M12 3 5 6v6c0 4.5 3 7.7 7 9 4-1.3 7-4.5 7-9V6z"/>',
  key: '<circle cx="8" cy="15" r="4"/><path d="m11 12 9-9M17 6l3 3M15 8l2 2"/>',
  file: '<path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z"/><path d="M14 3v5h5"/>',
};
export const icon = (name, cls = '') => `<svg class="icon ${cls}" viewBox="0 0 24 24">${P[name] || ''}</svg>`;
// Drime's mark with the fourth piece left open: on Drime, comes down when you open it
const MARK_PATHS = '<path d="M45 0H118.5A118.5 118.5 0 0 1 118.5 237H45A45 45 0 0 1 0 192V45A45 45 0 0 1 45 0Z"/><path d="M512 45V192A45 45 0 0 1 467 237H322A45 45 0 0 1 290 160L434 15A45 45 0 0 1 512 45Z"/><path d="M0 320A45 45 0 0 1 45 275H190A45 45 0 0 1 222 352L78 497A45 45 0 0 1 0 467Z"/>';
export const markSvg = `<svg viewBox="0 0 512 512" aria-hidden="true"><g fill="currentColor">${MARK_PATHS}</g><path fill="none" stroke="currentColor" stroke-width="44" d="M297 455V393.5A96.5 96.5 0 0 1 490 393.5V455A35 35 0 0 1 455 490H332A35 35 0 0 1 297 455Z"/></svg>`;
export const markArrowSvg = `<svg viewBox="0 0 512 512" aria-hidden="true"><g fill="currentColor">${MARK_PATHS}</g><path fill="none" stroke="currentColor" stroke-width="26" d="M288 464V393.5A105.5 105.5 0 0 1 499 393.5V464A35 35 0 0 1 464 499H323A35 35 0 0 1 288 464Z"/><path fill="none" stroke="currentColor" stroke-width="28" stroke-linecap="round" stroke-linejoin="round" d="M393.5 352V440M358 408L393.5 443L429 408"/></svg>`;

/** A file or folder name: shown as it is (the German layer translates UI text, not names). */
export const nm = (s) => `<span data-no-i18n>${esc(s)}</span>`;

export function esc(s) {
  return String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
}

export function fmtBytes(n) {
  if (!n) return '0 B';
  const u = ['B', 'KB', 'MB', 'GB', 'TB'];
  const i = Math.min(u.length - 1, Math.floor(Math.log(n) / Math.log(1024)));
  return `${(n / 1024 ** i).toFixed(i ? (n / 1024 ** i < 10 ? 1 : 0) : 0)} ${u[i]}`;
}

export function fmtAgo(ms) {
  const s = Math.max(0, (Date.now() - ms) / 1000);
  const de = LANG === 'de';
  if (s < 45) return de ? 'gerade eben' : 'just now';
  if (s < 3600) return de ? `vor ${Math.round(s / 60)} Min.` : `${Math.round(s / 60)} min ago`;
  if (s < 86400) return de ? `vor ${Math.round(s / 3600)} Std.` : `${Math.round(s / 3600)} h ago`;
  return new Date(ms).toLocaleDateString(de ? 'de-AT' : undefined);
}

export const fmtNum = (n) => (n ?? 0).toLocaleString();
export const plural = (n, w) => {
  const one = (n || 0) === 1;
  if (LANG === 'de' && NOUNS[w]) return `${fmtNum(n || 0)} ${NOUNS[w][one ? 0 : 1]}`;
  const en = one ? w : w === 'copy' ? 'copies' : `${w}s`;
  return `${fmtNum(n || 0)} ${en}`;
};
// network speed in bits, like a line speed (bytes per second in, "212 Mbit/s" out)
export const fmtRate = (bps) => {
  const mbit = (bps * 8) / 1e6;
  if (mbit >= 0.1) return `${mbit.toLocaleString(undefined, { maximumFractionDigits: mbit >= 10 ? 0 : 1 })} Mbit/s`;
  return `${Math.max(1, Math.round((bps * 8) / 1e3))} kbit/s`;
};

// file type tile: colour + short label
const TYPES = [
  [/^(jpe?g|png|gif|webp|heic|avif|bmp|svg|tiff?)$/, '#8b5cf6', 'IMG'],
  [/^(mp4|mov|mkv|avi|webm|m4v)$/, '#ef4444', 'VID'],
  [/^(mp3|wav|flac|m4a|ogg|aac)$/, '#f59e0b', 'AUD'],
  [/^(pdf)$/, '#e8405c', 'PDF'],
  [/^(docx?|odt|rtf|pages)$/, '#2f7de1', 'DOC'],
  [/^(xlsx?|ods|csv|numbers)$/, '#16a34a', 'XLS'],
  [/^(pptx?|odp|key)$/, '#ea580c', 'PPT'],
  [/^(zip|rar|7z|tar|gz|xz|zst)$/, '#64748b', 'ZIP'],
  [/^(txt|md|log|json|ya?ml|toml|xml|ini)$/, '#0ea5a4', 'TXT'],
  [/^(js|ts|rs|py|go|c|cpp|h|cs|java|sh|ps1|html|css)$/, '#0f766e', 'CODE'],
];
export function fileTile(name, isFolder) {
  if (isFolder) return `<div class="ftile folder">${icon('folder', 'sm')}</div>`;
  const ext = (name.split('.').pop() || '').toLowerCase();
  const t = TYPES.find(([re]) => re.test(ext));
  const [color, label] = t ? [t[1], t[2]] : ['#94a3b8', (ext || 'FILE').slice(0, 4).toUpperCase()];
  return `<div class="ftile" style="--c:${color}"><span>${esc(label)}</span></div>`;
}

let toastTimer;
export function toast(msg) {
  let el = document.querySelector('.toast');
  if (!el) {
    el = document.createElement('div');
    el.className = 'toast';
    document.body.appendChild(el);
  }
  el.textContent = t(msg);
  el.classList.add('show');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.remove('show'), 2600);
}

export function wireWindowControls() {
  document.querySelectorAll('[data-win]').forEach((b) => {
    b.addEventListener('click', () => {
      const w = win();
      if (b.dataset.win === 'close') w.close();
      if (b.dataset.win === 'min') w.minimize();
      if (b.dataset.win === 'hide') w.hide();
    });
  });
  document.querySelectorAll('[data-drag]').forEach((el) => {
    el.addEventListener('mousedown', (e) => {
      if (e.button === 0 && !e.target.closest('button, input, a, select')) win().startDragging();
    });
  });
}

export const STATUS = {
  starting: { icon: 'sync', cls: 'info', title: 'Starting…', spin: true },
  syncing: { icon: 'sync', cls: 'info', title: 'Syncing…', spin: true },
  up_to_date: { icon: 'checkCircle', cls: 'ok', title: 'Everything is up to date' },
  paused: { icon: 'pause', cls: 'warn', title: 'Sync is paused' },
  offline: { icon: 'cloudOff', cls: 'err', title: 'Offline — retrying' },
  error: { icon: 'alert', cls: 'err', title: 'Sync problem' },
  signed_out: { icon: 'user', cls: '', title: 'Not signed in' },
};

export const KIND = {
  download: ['down', 'Downloaded', 'Downloading'],
  upload: ['up', 'Uploaded', 'Uploading'],
  new_folder: ['plus', 'Folder created', 'Creating folder'],
  delete: ['trash', 'Moved to Drime trash', 'Deleting'],
  rename: ['rename', 'Renamed', 'Renaming'],
  move: ['move', 'Moved', 'Moving'],
  remote_new: ['plus', 'New on Drime', 'New on Drime'],
  remote_change: ['sync', 'Updated from Drime', 'Updating'],
  remote_delete: ['trash', 'Removed on Drime', 'Removing'],
  remote_move: ['move', 'Moved on Drime', 'Moving'],
  free: ['feather', 'Space freed', 'Freeing space'],
  pin: ['pin', 'Kept on device', 'Downloading'],
};
