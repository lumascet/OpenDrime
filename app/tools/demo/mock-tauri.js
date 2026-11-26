// Demo backend for README screenshots: a fake window.__TAURI__ with invented data only.
// Loaded as a classic script before the page's module scripts (see build_demo.py).
// Query parameters:
//   scene=syncing     popup shows uploads in flight with speeds (default: everything up to date)
//   tab=transfers|issues   popup opens that tab
//   at=<element id>&off=<px>   settings: scroll that element to the top of the page (minus off)
//   (settings.html already honours ?s=<section> itself)
(function () {
  try { localStorage.setItem('od-lang', 'en'); localStorage.setItem('od.speedOpen2', '0'); } catch (e) { /* ignore */ }
  const Q = new URLSearchParams(location.search);
  const scene = Q.get('scene') || 'idle';
  const now = Date.now();
  const MIN = 60e3, H = 3600e3, D = 86400e3;
  const GB = 1024 ** 3, MB = 1024 ** 2, KB = 1024;
  const ROOT = 'C:\\Users\\alex\\OpenDrime';
  const iso = (ms) => new Date(ms).toISOString().replace('T', ' ').slice(0, 19);

  const account = { id: 48213, email: 'alex@example.com', name: 'Alex Morgan' };
  const config = {
    root: ROOT, sync_drive: true, sync_vault: true, start_with_windows: true, notifications: true,
    storage_check: true, confirm_delete_files: 200, confirm_delete_mb: 2048, language: 'en',
    up_limit_mbit: 0, down_limit_mbit: 0, limit_daytime_only: false, pause_on_metered: true, pause_on_battery: false,
    rate: 3000, interval: 60, excluded: ['Archive/Old phone backup'], protected: ['Apps/Obsidian Sync'], workspaces: [{ id: 7, name: 'Studio North', enabled: true }],
  };
  const stats = {
    files: 18342, folders: 1236, vault_files: 214,
    local_bytes: 18.6 * GB, total_bytes: 236.4 * GB, last_sync: now - 2 * MIN,
    account_used: 412.7 * GB, account_total: 1024 * GB,
  };

  let id = 1;
  const act = (kind, path, total, agoMs, extra) => ({ id: id++, kind, path, bytes: total, total, done: true, error: null, ts: now - agoMs, vault: path.startsWith('Vault\\'), ...extra });
  const recent = [
    act('upload', 'Drive\\Projects\\Website redesign\\homepage-v3.fig', 48.2 * MB, 3 * MIN),
    act('download', 'Drive\\Photos\\2025\\Lisbon\\IMG_2087.HEIC', 3.4 * MB, 8 * MIN),
    act('upload', 'Drive\\Invoices\\2025-11 Hosting.pdf', 182 * KB, 62 * MIN),
    act('remote_new', 'Drive\\Projects\\Website redesign\\Client feedback.docx', 64 * KB, 95 * MIN),
    act('upload', 'Vault\\Tax 2025\\Receipts Q3.zip', 22.7 * MB, 2 * H),
    act('rename', 'Drive\\Photos\\2025\\Lisbon\\Tram 28.jpg', 4.1 * MB, 2 * H),
    act('download', 'Drive\\Music\\Demos\\sketch-04.wav', 41.5 * MB, 3 * H),
    act('new_folder', 'Drive\\Projects\\Q1 planning', 0, 5 * H),
  ];
  const running = [
    { id: id++, kind: 'upload', path: 'Drive\\Videos\\Lisbon trip 4K.mp4', bytes: 1.31 * GB, total: 2.84 * GB, done: false, error: null, ts: now - 40e3, vault: false },
    { id: id++, kind: 'upload', path: 'Drive\\Photos\\2025\\Lisbon\\IMG_2141.HEIC', bytes: 1.9 * MB, total: 3.1 * MB, done: false, error: null, ts: now - 4e3, vault: false },
    { id: id++, kind: 'download', path: 'Drive\\Projects\\Website redesign\\assets.zip', bytes: 96 * MB, total: 212 * MB, done: false, error: null, ts: now - 12e3, vault: false },
    { id: id++, kind: 'upload', path: 'Vault\\Tax 2025\\Bank statements.pdf', bytes: 0, total: 840 * KB, done: false, error: null, ts: now - 2e3, vault: true },
  ];
  const issues = [
    { path: 'Drive\\Projects\\Budget 2026.xlsx', message: 'Could not upload: the file is open in Excel. Trying again when it is closed.', ts: now - 14 * MIN },
  ];
  const syncing = scene === 'syncing';
  const status = syncing ? { state: 'syncing' } : { state: 'up_to_date' };
  const pending = syncing ? 37 : 0;

  const backupJob = {
    name: 'Documents', path: 'C:\\Users\\alex\\Documents', state: 'idle', files: 1284, bytes: 3.42 * GB,
    last_run: now - 25 * MIN, todo_files: 0, done_files: 0, todo_bytes: 0, done_bytes: 0, failed: 0,
    encrypted: false, remote_id: 9001, exclusions: ['*.tmp', 'Zoom'], last_error: null,
    last_verify: { ts: now - 2 * D, checked: 1279, mismatched: [], errors: [] },
  };
  const restoreIdle = { running: false, done_files: 0, total_files: 0, done_bytes: 0, total_bytes: 0, skipped: 0, kept_both: 0, failed: 0, current: '', error: null, target: '' };

  const breakdown = (() => {
    const types = [
      { name: 'Videos', bytes: 118.3 * GB, files: 412 },
      { name: 'Images', bytes: 71.9 * GB, files: 14210 },
      { name: 'Archives & images', bytes: 19.6 * GB, files: 88 },
      { name: 'Documents', bytes: 11.2 * GB, files: 2964 },
      { name: 'Audio', bytes: 8.7 * GB, files: 391 },
      { name: '3D & CAD', bytes: 3.9 * GB, files: 57 },
      { name: 'Code', bytes: 1.6 * GB, files: 166 },
      { name: 'Other', bytes: 1.2 * GB, files: 54 },
    ];
    const folders = [
      { name: 'Drive › Videos', bytes: 104.8 * GB, files: 296 },
      { name: 'Drive › Photos', bytes: 69.4 * GB, files: 13870 },
      { name: 'Drive › Projects', bytes: 31.2 * GB, files: 2412 },
      { name: 'Drive › Archive', bytes: 14.1 * GB, files: 640 },
      { name: 'Drive › Music', bytes: 9.3 * GB, files: 402 },
      { name: 'Vault › Tax 2025', bytes: 4.6 * GB, files: 126 },
      { name: 'Drive › Invoices', bytes: 1.8 * GB, files: 318 },
      { name: 'Vault › Contracts', bytes: 1.2 * GB, files: 88 },
    ];
    const synced = folders.reduce((a, f) => a + f.bytes, 0);
    const largest = [
      { path: 'Drive\\Videos\\Wedding 2024 - full edit.mov', bytes: 21.4 * GB },
      { path: 'Drive\\Videos\\Iceland 2023 - 8K master.mov', bytes: 11.2 * GB },
      { path: 'Drive\\Archive\\Laptop image 2023.7z', bytes: 7.6 * GB },
      { path: 'Drive\\Videos\\Drone\\Coastline raw.mp4', bytes: 5.2 * GB },
      { path: 'Drive\\Projects\\Website redesign\\Raw footage.zip', bytes: 3.9 * GB },
    ];
    return { types, folders, largest, synced_bytes: synced, account_used: stats.account_used, account_total: stats.account_total, not_synced_bytes: Math.max(0, stats.account_used - synced) };
  })();

  const folderTree = {
    root: [
      { id: 101, name: 'Archive' }, { id: 102, name: 'Apps' }, { id: 103, name: 'Invoices' }, { id: 104, name: 'Music' },
      { id: 105, name: 'Photos' }, { id: 106, name: 'Projects' }, { id: 107, name: 'Videos' },
    ],
    102: [{ id: 201, name: 'Obsidian Sync', protected: true }],
    105: [{ id: 301, name: '2023' }, { id: 302, name: '2024' }, { id: 303, name: '2025' }],
    106: [{ id: 401, name: 'Q1 planning' }, { id: 402, name: 'Website redesign' }],
  };

  const hist = [
    ['upload', 'Drive\\Projects\\Website redesign\\homepage-v3.fig', 48.2 * MB, 3 * MIN],
    ['download', 'Drive\\Photos\\2025\\Lisbon\\IMG_2087.HEIC', 3.4 * MB, 9 * MIN],
    ['backup', 'Backups\\Documents\\Letters\\Landlord 2025-11.docx', 38 * KB, 25 * MIN],
    ['backup', 'Backups\\Documents\\Notes\\Reading list.md', 6 * KB, 25 * MIN],
    ['upload', 'Drive\\Invoices\\2025-11 Hosting.pdf', 182 * KB, 26 * MIN],
    ['remote_new', 'Drive\\Projects\\Website redesign\\Client feedback.docx', 64 * KB, 41 * MIN],
    ['upload', 'Vault\\Tax 2025\\Receipts Q3.zip', 22.7 * MB, 58 * MIN],
    ['rename', 'Drive\\Photos\\2025\\Lisbon\\Tram 28.jpg', 4.1 * MB, 2 * H],
    ['download', 'Drive\\Music\\Demos\\sketch-04.wav', 41.5 * MB, 3 * H],
    ['new_folder', 'Drive\\Projects\\Q1 planning', 0, 5 * H],
    ['remote_change', 'Drive\\Projects\\Q1 planning\\Roadmap.xlsx', 212 * KB, 6 * H],
    ['delete', 'Drive\\Photos\\2025\\Lisbon\\IMG_2090 (1).HEIC', 3.3 * MB, 7 * H],
    ['upload', 'Drive\\Projects\\Budget 2026.xlsx', 96 * KB, 8 * H, 'The file is open in another program'],
    ['verify', 'Backups\\Documents', 0, 2 * D],
  ].map(([kind, path, bytes, ago, error]) => ({ kind, path, bytes, ts: now - ago, error: error || null }));

  const R = {
    get_state: () => ({
      signed_in: true, account, status, recent: syncing ? [...running, ...recent] : recent, issues, stats, pending,
      config, vault: { exists: true, id: 3107, unlocked: true, stored: true }, last_sync: stats.last_sync, version: '0.1.0',
    }),
    backup_status: () => ({ interval: 60, paused: false, jobs: [backupJob] }),
    backup_presets: () => [
      { name: 'Documents', path: 'C:\\Users\\alex\\Documents', added: true },
      { name: 'Desktop', path: 'C:\\Users\\alex\\Desktop', added: false },
      { name: 'Pictures', path: 'C:\\Users\\alex\\Pictures', added: false },
    ],
    backup_remote_list: () => [
      { id: 9001, name: 'Documents', device: 'ALEX-LAPTOP', this_pc: true, files: 1284, bytes: backupJob.bytes, local_path: backupJob.path },
      { id: 9002, name: 'Desktop', device: 'STUDIO-PC', this_pc: false, files: 312, bytes: 1.1 * GB, local_path: null },
    ],
    backup_restore_status: () => restoreIdle,
    backup_inventory: () => [
      { rel: 'Letters/Landlord 2025-11.docx', size: 38 * KB, modified: now - 25 * MIN },
      { rel: 'Notes/Reading list.md', size: 6 * KB, modified: now - D },
      { rel: 'Taxes/2024/Return.pdf', size: 1.2 * MB, modified: now - 200 * D },
    ],
    backup_verify: () => ({ checked: 1284, mismatched: [], errors: [] }),
    status_info: () => ({
      status, up_bps: syncing ? 4.8e6 : 0, down_bps: syncing ? 1.2e6 : 0, up_limit: 0, down_limit: 0, auto_paused: null, pending,
      transfers: syncing ? running : [], issues,
      stats: { local_bytes: stats.local_bytes, synced_bytes: stats.total_bytes, account_used: stats.account_used, account_total: stats.account_total, files: stats.files },
      backups: [backupJob], restore: restoreIdle, last_sync: stats.last_sync, version: '0.1.0',
    }),
    storage_breakdown: () => breakdown,
    cleanup_report: () => ({
      duplicate_bytes: 1.46 * GB,
      duplicates: [
        { size: 1.2 * GB, wasted: 1.2 * GB, items: [
          { id: 5001, vault: false, rel: 'Drive\\Videos\\Drone\\Coastline edit.mp4', updated: iso(now - 90 * D) },
          { id: 5002, vault: false, rel: 'Drive\\Archive\\Exports\\Coastline edit.mp4', updated: iso(now - 88 * D) }] },
        { size: 260 * MB, wasted: 260 * MB, items: [
          { id: 5003, vault: false, rel: 'Drive\\Projects\\Website redesign\\Raw\\brand-kit.zip', updated: iso(now - 40 * D) },
          { id: 5004, vault: false, rel: 'Drive\\Archive\\brand-kit.zip', updated: iso(now - 300 * D) }] },
      ],
      old: [
        { id: 5101, vault: false, rel: 'Drive\\Archive\\Laptop image 2023.7z', size: 7.6 * GB, updated: iso(now - 700 * D) },
        { id: 5102, vault: false, rel: 'Drive\\Videos\\Wedding 2024 - full edit.mov', size: 21.4 * GB, updated: iso(now - 420 * D) },
      ],
    }),
    storage_check_state: () => ({ ok: 198, bad: 0, open: 16, names: [] }),
    list_keep_folders: () => [
      { rel: 'Drive', name: 'Drive', area: 'Drive', depth: 0, pinned: false, local_bytes: 17.9 * GB },
      { rel: 'Drive\\Invoices', name: 'Invoices', area: 'Drive', depth: 1, pinned: true, local_bytes: 1.8 * GB },
      { rel: 'Drive\\Photos', name: 'Photos', area: 'Drive', depth: 1, pinned: false, local_bytes: 6.2 * GB },
      { rel: 'Drive\\Projects', name: 'Projects', area: 'Drive', depth: 1, pinned: true, local_bytes: 9.4 * GB },
      { rel: 'Drive\\Videos', name: 'Videos', area: 'Drive', depth: 1, pinned: false, local_bytes: 0.5 * GB },
      { rel: 'Vault', name: 'Vault', area: 'Vault', depth: 0, pinned: false, local_bytes: 0.7 * GB },
      { rel: 'Vault\\Tax 2025', name: 'Tax 2025', area: 'Vault', depth: 1, pinned: true, local_bytes: 0.7 * GB },
    ],
    list_workspaces: () => [{ id: 7, name: 'Studio North', enabled: true, path: 'C:\\Users\\alex\\OpenDrime - Studio North' }],
    list_drive_folders: (a) => (folderTree[a?.parentId ?? 'root'] || []).map((f) => ({ protected: false, ...f })),
    protected_list: () => config.protected,
    history: () => ({ items: hist, total: 2417 }),
    trash_list: () => ({ page: 1, last_page: 1, total: 4, items: [
      { id: 7001, name: 'Old logo drafts', type: 'folder', size: 0, deleted_at: iso(now - 3 * D) },
      { id: 7002, name: 'IMG_2090 (1).HEIC', type: 'file', size: 3.3 * MB, deleted_at: iso(now - 7 * H) },
      { id: 7003, name: 'Meeting notes (copy).docx', type: 'file', size: 41 * KB, deleted_at: iso(now - 6 * D) },
      { id: 7004, name: 'export-final-FINAL.mp4', type: 'file', size: 612 * MB, deleted_at: iso(now - 12 * D) },
    ] }),
    vault_trash_list: () => ({ page: 1, last_page: 1, total: 0, items: [] }),
    list_conflicts: () => [{
      name: 'Roadmap.md', folder: 'Drive\\Projects\\Q1 planning', text: true,
      copy: 'Drive\\Projects\\Q1 planning\\Roadmap (local conflict).md', original: 'Drive\\Projects\\Q1 planning\\Roadmap.md',
      original_size: 4.2 * KB, original_updated: iso(now - 50 * MIN), copy_size: 4.6 * KB, copy_updated: iso(now - 48 * MIN),
    }],
    conflict_texts: () => ({ original: '# Q1 roadmap\n\n- New homepage\n- Newsletter\n', copy: '# Q1 roadmap\n\n- New homepage\n- Client portal\n- Newsletter\n' }),
    update_info: () => ({ repo: 'example/opendrime', current: '0.1.0', latest: null, url: null, install_dir: 'C:\\Users\\alex\\AppData\\Local\\Programs\\OpenDrime', installed: true, exe: 'OpenDrime.exe' }),
    check_updates: () => ({ repo: 'example/opendrime', latest: null }),
    versions: () => ({ versions: [
      { id: 3, created_at: iso(now - 3 * MIN), size: 48.2 * MB, user: 'alex@example.com', current: true },
      { id: 2, created_at: iso(now - 2 * D), size: 47.9 * MB, user: 'alex@example.com' },
      { id: 1, created_at: iso(now - 9 * D), size: 45.1 * MB, user: 'alex@example.com' },
    ] }),
    search_drime: () => [
      { id: 1, name: 'Lisbon', folder: true, rel: 'Drive\\Photos\\2025\\Lisbon', vault: false },
      { id: 2, name: 'Lisbon trip 4K.mp4', folder: false, size: 2.84 * GB, rel: 'Drive\\Videos\\Lisbon trip 4K.mp4', vault: false },
    ],
    free_up: () => ({ files: 0, bytes: 0 }),
    undo_delete: () => 0,
    copy_link: () => 'https://example.com/s/demo',
    resolve_conflict: () => 'Done',
    version_save: () => 'copy',
  };

  const listeners = {};
  const fire = (name, payload) => (listeners[name] || []).forEach((cb) => { try { cb({ event: name, payload }); } catch (e) { console.error(e); } });

  const noop = () => Promise.resolve();
  const winObj = { close: noop, minimize: noop, hide: noop, show: noop, setFocus: noop, startDragging: noop, label: 'main' };
  window.__TAURI__ = {
    core: {
      invoke: (cmd, args) => new Promise((res) => setTimeout(() => res(R[cmd] ? R[cmd](args || {}) : null), 15)),
    },
    event: {
      listen: (name, cb) => { (listeners[name] = listeners[name] || []).push(cb); return Promise.resolve(() => {}); },
      emit: noop,
    },
    window: { getCurrentWindow: () => winObj },
    webviewWindow: { getCurrentWebviewWindow: () => winObj },
  };

  // popup: a stream of queue reports gives the speed line and sparkline something to show
  if (syncing) {
    const ups = [3.9e6, 4.4e6, 5.1e6, 4.6e6, 4.9e6, 5.3e6, 4.8e6], downs = [0.9e6, 1.4e6, 1.1e6, 1.3e6, 1.0e6, 1.2e6, 1.25e6];
    let i = 0;
    const tick = () => { fire('queue', { pending, up_bps: ups[i % ups.length], down_bps: downs[i % downs.length] }); i++; };
    setTimeout(() => { for (let k = 0; k < 7; k++) setTimeout(tick, 120 + k * 60); setInterval(tick, 2000); }, 300);
    // a few photos of this batch are already uploaded: the overall progress bar moves
    setTimeout(() => {
      for (let k = 0; k < 19; k++) {
        const n = 2122 + k, size = (2.6 + (k % 5) * 0.3) * MB;
        fire('engine', { type: 'activity', activity: { id: 900 + k, kind: 'upload', path: `Drive\\Photos\\2025\\Lisbon\\IMG_${n}.HEIC`, bytes: size, total: size, done: true, error: null, ts: now - (19 - k) * 3e3, vault: false } });
      }
    }, 500);
  }

  window.addEventListener('load', () => {
    const tab = Q.get('tab');
    if (tab) setTimeout(() => document.querySelector(`[data-tab=${tab}]`)?.click(), 400);
    const at = Q.get('at');
    if (at) setTimeout(() => {
      const el = document.getElementById(at), main = document.querySelector('main');
      if (el && main) main.scrollTop = el.offsetTop - main.offsetTop - (+Q.get('off') || 0);
    }, 900);
  });
})();
