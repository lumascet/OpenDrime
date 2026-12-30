# OpenDrime

An unofficial Windows sync client for [Drime](https://drime.cloud), including the end-to-end
encrypted **Vault**. Files appear in Explorer with their real size and take no disk space until
they are opened, like OneDrive's "Files On-Demand". It is built on the Windows Cloud Files API.

> **Disclaimer.** OpenDrime is not affiliated with Drime, and it was created with Claude
> (Anthropic's AI coding assistant). It talks to Drime's web API, much of which is undocumented
> and can change without notice, and it signs in with the client id of Drime's own desktop app
> (OAuth with PKCE, no client secret). Use it at your own risk and keep other copies of data you
> can't lose.

It was written because the official desktop app couldn't sync large vaults: it requested the
whole Vault listing at once, and that timed out on Drime's side. OpenDrime reads it page by page,
the way the web app does. The protocol notes are in [docs/PROTOCOL.md](docs/PROTOCOL.md).

<p align="center">
  <img src="docs/screenshots/popup.png" width="300" alt="Tray popup: everything up to date">
  <img src="docs/screenshots/popup-syncing.png" width="300" alt="Tray popup while syncing">
</p>
<p align="center">
  <img src="docs/screenshots/settings-storage.png" width="610" alt="Settings: what uses your Drime storage">
  <img src="docs/screenshots/settings-backups.png" width="610" alt="Settings: folder backups and restore">
</p>

<sub>Screenshots use invented demo data (`tools/demo`).</sub>

## Features

**Sync**
- The sync folder is `%USERPROFILE%\Drime` (`OpenDrime` if Drime's own app already uses that
  one); it can be changed in Settings. In it, `Drive` and `Vault` hold online-only placeholders
  until a file is opened. Use *Always keep on this device* or *Free up space* from Explorer's context menu, or
  `attrib +P` / `attrib +U`.
- Vault files are decrypted on the fly while they download and encrypted before they upload. The
  format is compatible with Drime's own apps.
- Changes go both ways: new and edited files, renames, moves and deletes. Deletes made on this PC
  go to Drime's trash.
- Renames, moves and deletes made while OpenDrime was closed are picked up at the next start.
- When both sides changed a file, the local edit wins and Drime keeps the other one in the file's
  version history.
- Edits on Drime that keep the file's size are recognised by Drime's content key, not by size or
  time.
- Large listings: about 200,000 entries are listed in about 30 s. The Drive and Vault listings
  run at the same time, and several Vault pages are read at once.

**Safety**
- **Protected folders** (Settings): never synced to this PC. Nothing changes them through
  OpenDrime, in either direction. Meant for things like a backup datastore on Drime.
- **Missing-items brake:** if many items vanish from Drime's listing at once, nothing is removed
  on this PC until you confirm they are really gone, from the popup or with
  `opendrime-cli accept-missing`.
- **Big-delete hold:** a burst of local deletes (100 files or 1 GB within 60 s) is held for you to
  allow or undo before it reaches Drime.
- **Damaged settings:** if the settings file is damaged or missing, syncing stops instead of
  starting from defaults. A backup copy (`config.bak.json`) is kept.
- **Storage check** (optional, Settings): Vault files are checked in the background to confirm
  their stored content can still be read from Drime. A file Drime has lost is uploaded again from
  this PC if a complete copy of the same version is here. Otherwise it is reported.

**Backups**
- One-way folder backups to Drime's *Backups* area, or encrypted into the Vault. They can be
  scheduled, and built-in exclusions skip temp files, `node_modules` and the like.
- Restore all of a backup or chosen folders, with file times kept. A restored file never replaces
  a different local file: it is kept next to it as `name (restored).ext`.
- Verify a backup by comparing the content on Drime with the source folder.

**App**
- Tray icon with a status popup: activity, issues, pause and resume.
- Settings for folders, protection, exclusions, the request rate, backups, version history and
  trash.
- English and German UI.
- Installs per user, with no admin rights. Optional start with Windows and update check against
  GitHub releases.

## Install

Build it (see below), then run `target\release\drime-od-app.exe --install`. This installs it to
`%LOCALAPPDATA%\Programs\OpenDrime`, adds Start menu entries and turns on start with Windows. Sign
in from the window that opens.

The CLI (`opendrime-cli.exe`, built as `drime-od.exe`) works on the same settings and sign-in:

```powershell
opendrime-cli login              # browser sign-in (OAuth + PKCE); tokens stored with DPAPI
opendrime-cli vault-unlock       # Vault Pass -> keys, stored with DPAPI
opendrime-cli run                # sync without the app
opendrime-cli pin  <path>        # keep on this device
opendrime-cli free <path>        # free up space
opendrime-cli backup ...         # add / run / restore / verify folder backups
opendrime-cli storage-check      # check that every Vault file can be read from Drime (read-only)
opendrime-cli accept-missing     # confirm items reported missing are really gone
```

Settings, sign-in and logs live in `%APPDATA%\drime-od` (`config.json`, `drime-od.log`). For more
detail in the log, set `$env:DRIME_OD_LOG="drime_od=debug"`.

## Layout

| Folder | What |
|---|---|
| `crates/core` | the library: Drime API, Vault crypto, Cloud Files sync engine, backups |
| `crates/cli` | the command line tool (`opendrime-cli.exe`) |
| `crates/app` | the desktop app (Tauri): tray, popup, settings |
| `crates/shell` | the Windows 11 context-menu extension |
| `crates/setup` | the installer |
| `scripts/` | build, release and packaging |
| `tools/` | icon generators, UI check, screenshot demo, crypto test vectors |
| `tests/` | live tests, benchmarks, checks |
| `docs/` | protocol notes, screenshots |

## Build

Rust stable with the `x86_64-pc-windows-gnu` target, so no Visual Studio is needed. WinLibs MinGW
must be on `PATH` (for `dlltool`), and Python 3 is needed for the UI check.

```powershell
.\scripts\build.ps1            # quick optimised build -> target\fast\
.\scripts\build.ps1 release    # full optimisation     -> target\release\
cargo test --lib       # unit tests, no network
cargo run -- selftest  # the Cloud Files layer against a temporary sync root
```

The Explorer context-menu extension (`crates/shell`) is packaged as a sparse MSIX by
`scripts\build-shellext.ps1`.

## Releases

You choose the version, and a push to `main` releases it:

```powershell
.\scripts\release.ps1 -SetVersion 0.2.0    # sets the version in Cargo.toml, commits "Version 0.2.0"
git push
```

On every push to `main`, the Release workflow reads the version from `Cargo.toml`. If there is no
tag `v<version>` yet, it runs `scripts/release.ps1` on a Windows runner:

1. It runs the unit tests.
2. It builds everything and `OpenDrime-Setup-<version>.exe`.
3. It tags that commit `v<version>`.
4. It publishes the GitHub release with the installer and notes listing the changes since the last
   release.

Pushes that don't change the version release nothing. **Actions > Release > Run workflow** makes a
dry run, which builds the installer and notes and attaches them to the workflow run.

The installer unpacks the app and runs its own installation, per user and without admin rights.
Installed copies find new releases through the update check in Settings > About.

The context-menu extension is signed with the project's certificate. Add it as the repository
secrets `OPENDRIME_SIGNING_PFX` (the base64 of the `.pfx`) and `OPENDRIME_SIGNING_PASSWORD`.
Without them, releases are built without the extension. `.\scripts\release.ps1 -DryRun` builds the same
installer locally.

The crypto tests use vectors generated with Drime's own code: the EME and filename code from the
web bundle (`tools/eme_vectors.js`), and the `libsodium` shipped with the desktop app
(`tools/sodium_vectors.py`).

## Live tests

`tests/live/` holds end-to-end tests that drive the real app against a real Drime account:

- `live_test.py`, `edge_test.py`, `conflict_test.py` and `offline_test.py` cover the sync itself.
- `same_size_test.py`, `repair_test.py`, `backup_test.py`, `brake_test.py`,
  `brake_message_test.py` and `protection_test.py` cover features.
- `overnight.py` is a long soak run.

They only create and delete items in `_drime-od-*` test folders, and they check that the protected
folders in the settings are the same afterwards. Shared paths and helpers are in
`tests/common.py`. `tests/bench/` measures speeds, and `tests/check_sync.py` and
`tests/check_tree.py` are read-only checks of the sync state and of Drime's listing. Build first
with `scripts/build.ps1`.

- **Before running them:** don't run them on an account with data you care about unless you have
  read them. On a large account, set `DRIME_OD_TEST_WAIT=600`, because changes take minutes to
  arrive.
- **The missing-items brake:** no test may remove more than 50 items on Drime at once, or the
  brake trips and holds all later updates.
- **Protected folders:** `DRIME_OD_TEST_PROTECTED` names a protected Drive folder, which checks
  that it never appears locally. `DRIME_OD_TEST_PROTECT` adds a stand-in protected path for the
  app under test.

## Known limits

- Windows 10/11 only (Cloud Files API).
- Only the personal workspace is synced.
- Uploads are read into memory. Very large files use a bounded number of upload slots.
- The `hash` Drime reports is derived from the entry id, not the content, so a local file is only
  taken as unchanged if its size and file time match the last sync. Otherwise it is uploaded again
  as the next version.

## License

MIT, see [LICENSE](LICENSE).
