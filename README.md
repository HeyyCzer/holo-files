<p align="center">
  <img src="crates/holo-ui/assets/icons/holo.svg" width="128" alt="holo icon">
</p>

<h1 align="center">holo-files</h1>

<p align="center">
  A fast <b>OneDrive</b> and <b>Google Drive</b> client.<br>
  On Windows with native <b>Files On-Demand</b>, without ever freezing Explorer;<br>
  on macOS and Linux as a plain folder sync.
</p>

<p align="center">
  <a href="https://github.com/HeyyCzer/holo-files/actions/workflows/ci.yml"><img src="https://github.com/HeyyCzer/holo-files/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/HeyyCzer/holo-files/releases/latest"><img src="https://img.shields.io/github/v/release/HeyyCzer/holo-files" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/platform-Windows%2010%2F11%20%7C%20macOS%20%7C%20Linux-0078d4" alt="Windows 10/11, macOS, Linux">
  <img src="https://img.shields.io/badge/license-MIT-green" alt="MIT">
</p>

---

## Why

- **OneDrive and Google Drive** behind the same engine, with several accounts and folders at once.
- **Native placeholders on Windows** (Cloud Filter API): files show up in Explorer, download only
  when opened, and Explorer gets *Always keep on this device* / *Free up space*.
- **Explorer never waits on the network.** Rename/delete callbacks are approved immediately and
  queued; folder listings come from placeholders created ahead of time from the delta feed.
- **Partial hydration** by byte range, with configurable read-ahead.
- **macOS and Linux** keep a complete copy of the folder in ordinary files: no kernel extension,
  no FUSE, nothing added to Finder or to your file manager.
- **Dev-friendly defaults:** `node_modules/`, `.git/`, `target/`, `dist/`... are ignored in both
  directions, plus per-folder `.holoignore` files.
- **Files held open for writing** by another program (logs, databases) wait locally without
  touching the network.
- **Never overwrites silently:** conflicts become `name (conflict PC YYYY-MM-DD HHMMSS).ext`.
- **Adaptive parallel uploads** that back off on HTTP 429/503 and when you're using the PC.

| | Windows | macOS / Linux |
|---|---|---|
| Files | on demand, or always kept | always all downloaded |
| Shell integration | Explorer status and menus | none |
| App | `holo` + tray and window (`holo-ui`) | `holo` (command line) |
| Background | scheduled task | launchd agent / systemd user unit |

## Download

Grab the latest build from [**Releases**](https://github.com/HeyyCzer/holo-files/releases/latest):

| File | Use it when |
|---|---|
| `holo-setup-<version>.exe` | **Recommended.** Per-user installer, no admin. Adds `holo` to your PATH, a Start menu entry, optional tray icon at logon, and handles upgrades. |
| `holo-<version>-windows-x64.zip` | **Portable.** Unzip anywhere; keep `holo.exe` and `holo-ui.exe` in the same folder. |
| `holo.exe` / `holo-ui.exe` | Bare executables (CLI / tray + status window). |
| `holo-<version>-macos-arm64.tar.gz` | macOS on Apple silicon: the `holo` command. |
| `holo-<version>-linux-x64.tar.gz` | Linux x86-64 (glibc 2.35 or later, OpenSSL 3): the `holo` command. |

Versions like `v0.2.0-beta.1`, marked *Pre-release* in
[all releases](https://github.com/HeyyCzer/holo-files/releases), are betas: newer, less tested.
To keep getting them, see [the beta channel](#updates).

On macOS and Linux, unpack it and put `holo` somewhere in your PATH, e.g. `~/.local/bin`. The
macOS binary isn't notarized; if macOS refuses to run it, `xattr -d com.apple.quarantine holo`.

<details>
<summary>What the installer does</summary>

- Installs `holo.exe` and `holo-ui.exe` into `%LOCALAPPDATA%\Programs\holo`.
- Adds `holo` to the user PATH (open a new terminal).
- Adds **holo** to the Start menu (opens the status window and tray icon).
- Optional: shows the tray icon at Windows logon.

To upgrade, run the new installer over the old one. It closes the tray and stops the daemon
before replacing the executables, re-points the `holo service` logon task to the new location,
and restarts the daemon only if it was running. Uninstalling stops everything and asks whether
to also remove the Explorer folders and holo's data (default: no, so reinstalling picks up
where it left off).
</details>

## Quick start

### 1. Register an app with your cloud service

holo has no servers of its own: it signs in with an app registration that belongs to you. That
is free and done once. Run `holo config` to see where `config.toml` lives.

**OneDrive**, in the Azure Portal (*Entra ID → App registrations → New registration*):

- Supported accounts: *any organizational directory + personal Microsoft accounts*
- Platform: *Mobile and desktop applications*, redirect URI `http://localhost`
- *Allow public client flows*: **Yes**
- Delegated permissions: `Files.ReadWrite`, `User.Read`, `offline_access`

```toml
[onedrive]
client_id = "1a2b3c4d-..."        # Application (client) ID
```

**Google Drive**, in the [Google Cloud console](https://console.cloud.google.com):

- [Create a project](https://console.cloud.google.com/projectcreate) and enable the
  [Google Drive API](https://console.cloud.google.com/apis/library/drive.googleapis.com) in it.
- *Google Auth Platform*: fill in the app name and your e-mail, audience *External*. Then, under
  [*Audience*](https://console.cloud.google.com/auth/audience), **publish the app**: while it is
  in testing, Google ends every sign-in after 7 days.
- [*Clients*](https://console.cloud.google.com/auth/clients) → *Create client*, type
  **Desktop app**. Copy the client ID and the client secret (shown only once).

```toml
[gdrive]
client_id = "000000000000-....apps.googleusercontent.com"
client_secret = "GOCSPX-..."
```

When signing in, Google warns that it hasn't verified the app. It is your own: *Advanced →
Continue*, and tick the box that gives access to Google Drive.

### 2. Sign in and add a folder

On Windows:

```powershell
holo login                                                     # OneDrive; opens the browser
holo login --provider gdrive                                   # Google Drive
holo add-root D:\OneDrive\Test --remote /holo-test --create    # --create: create the remote folder (and parents)
holo run                                                       # foreground; Ctrl+C to stop
holo service install                                           # or: run in the background at logon
holo service install --always                                  # servers: also with nobody logged on (asks the account password)
```

The same choice is in the app under *Configurações > Daemon em segundo plano*.

On macOS and Linux:

```sh
holo login --provider gdrive                                   # or: holo login, for OneDrive
holo add-root ~/Drive/Test --remote /holo-test --create
holo run                                                       # foreground; Ctrl+C to stop
holo service install                                           # or: run in the background at login
holo service install --always                                  # Linux: from boot on, without a login
```

With more than one account, choose one with `--account <id>` (see `holo accounts`).

> Start with a **test folder** (`--remote /holo-test`), not your whole drive.

## Usage

```powershell
holo status                       # per-root status; --stream follows it live
holo ops                          # operation journal; `release` / `discard` after the mass-delete guard
holo ops --stream                 # live journal: + new, ~ changed, - done/discarded
holo pause | resume               # pause uploads and cloud reads (open-on-demand keeps working)
holo pin  D:\OneDrive\Test\video.mp4    # always keep on this device
holo free D:\OneDrive\Test\video.mp4    # free up space
holo service stop|start|status|uninstall   # stop = clean shutdown
holo remove-root D:\OneDrive\Test --yes
holo --help                       # everything else
```

### macOS and Linux

A synced folder there is an ordinary folder that holds everything. Renames and moves are
recognized, also those made while holo wasn't running. Everything works as on Windows, except
what depends on files on demand (`pin`, `free`).

- **`.holo/`** at the top of each synced folder tells that the drive it is on is mounted. Without
  it nothing is synced, so an unplugged drive never looks like deleted files. Don't delete it.
- **Permissions (macOS).** The first access to Documents, Desktop, Downloads or an external drive
  makes macOS ask for permission. The background service asks separately from your terminal; if
  nothing syncs, check *System Settings → Privacy & Security → Files and Folders*.
- **Many folders (Linux).** Each folder needs an inotify watch. When the system runs out of them
  the log says so and holo looks for changes every 5 minutes instead. To raise the limit:
  `sudo sysctl fs.inotify.max_user_watches=1048576`.
- **Without a desktop.** `holo login` prints the address to open and waits on a local port. From
  another computer, forward the port at the end of `redirect_uri` in that address (after
  `localhost%3A` or `127.0.0.1%3A`), e.g. `ssh -L 54321:localhost:54321 server`, and open the
  address there.
- **Data location (Linux).** `XDG_CONFIG_HOME` and `XDG_DATA_HOME` are respected. The service keeps
  the values they had at `holo service install`; run that again after changing them.
- **Case.** Clouds don't tell `a.txt` from `A.txt` (or don't want both). On Linux, if a folder has
  both, only the first is synced and the other shows up as a failed operation in `holo ops`.
- **Tokens** are in a file only your user can read. On Windows they are encrypted with DPAPI.

### Tray and status window (`holo-ui`)

Windows only. `holo-ui.exe` puts an icon in the system tray that reflects the overall state:

| | State |
|---|---|
| <img src="crates/holo-ui/assets/icons/holo-synced.svg" width="24"> | Up to date |
| <img src="crates/holo-ui/assets/icons/holo-syncing.svg" width="24"> | Syncing |
| <img src="crates/holo-ui/assets/icons/holo-paused.svg" width="24"> | Paused |
| <img src="crates/holo-ui/assets/icons/holo-attention.svg" width="24"> | Needs attention (failures or held operations) |
| <img src="crates/holo-ui/assets/icons/holo-stopped.svg" width="24"> | Daemon stopped |

The tooltip shows running uploads and queue size.

- **Click** opens the window: each root with items / queue / held / failed, cloud listing in
  progress (% / ETA), on-demand downloads with progress, running operations with elapsed time and
  workers, and the operation queue with a filter plus *Release held*, *Discard held* and
  *Retry failed*.
- **Right-click menu:** open folder, pause/resume, start/stop the daemon, logs, updates.
- *Start with Windows* (in the window) adds the tray icon to `HKCU\…\Run`.

The UI only reads the same database as `holo status` and never syncs anything itself. Closing
the window or quitting the tray does not stop the daemon. The window is a separate process that
exists only while open; the tray icon alone uses ~17 MB.

#### Updates

The tray checks GitHub for a newer release a minute after it starts, then every
`check_interval_hours`. For the installed version, it downloads `holo-setup-<version>.exe`,
checks its SHA-256 against the release's `SHA256SUMS.txt`, and installs it as soon as nothing is
syncing (or, in `notify` mode, offers *Install update vX.Y.Z* in the menu). Installing runs the
installer silently: it stops the daemon and the tray, replaces the binaries and starts both again.
If that fails, the tray comes back on the old version, says so in its menu and doesn't retry that
version by itself; the installer's log is `logs\update-v<version>.log`, next to the daemon's
`holo.<date>.log` and the tray and window's `holo-ui.<date>.log` (errors and panics included).
Portable copies only get a link to the release page.

```toml
[update]
mode = "auto"              # "auto" (default, install when nothing is syncing), "notify" or "off"
channel = "beta"           # "stable" or "beta"
check_interval_hours = 24
```

With `"off"`, the menu item still checks on demand. The mode and the channel are also in the
window's settings. Changes apply as soon as they are saved.

There are two channels:

- **stable** follows GitHub's latest release, which never is a pre-release.
- **beta** follows the newest version of all. It gets the betas and, when it is out, the final
  release.

Until you pick one, a beta follows *beta* and any other version *stable*, so installing a beta by
hand gets you the next ones up to the final release. Going back to *stable* doesn't downgrade: a
beta stays until a newer stable version is out.

The macOS and Linux command line doesn't update itself; download the new version from the releases.

### Dry run (`holo plan`)

Compares cloud × local folder × last sync and lists what would happen, with direction,
**without changing anything** (disk, database or cloud). It uses the same decision functions as
the real sync.

```powershell
holo plan D:\Holo --remote /      # before add-root: preview the first sync (cold start)
holo plan D:\Holo                 # existing root: changes since the last sync
holo plan D:\Holo --full          # existing root: full comparison
holo plan D:\Holo --no-hash       # don't read local files (faster; marked "unverified")
holo plan D:\Holo --json plan.json --show 0
```

Legend: `↓` cloud → PC, `↑` PC → cloud, `⇄` conflict (both sides), `·` no transfer now
(placeholder, link, move). The summary shows how much transfers now and how much stays available
on demand.

> In Git Bash use `MSYS_NO_PATHCONV=1` or PowerShell: Bash rewrites `--remote /` into `C:/Program Files/Git/`.

### Ignoring files (`.holoignore`)

`.gitignore` syntax, valid in any folder of a root: patterns are relative to the file's folder
and the deepest `.holoignore` wins. `./x` is accepted as `/x` (this folder only).

```gitignore
# Documents\Rockstar Games\Launcher\.holoignore
*.log
```

Creating, editing or deleting a `.holoignore` takes effect immediately (the daemon reloads it)
and drops pending uploads that became ignored. Items already uploaded stay in the cloud.
On macOS and Linux, a new folder that contains nothing but ignored files isn't created in the cloud.

### Parallel uploads (`[sync].concurrency`)

```toml
[sync]
concurrency = "auto"   # or a fixed number
concurrency_min = 1
concurrency_max = 16
```

In `auto` mode the number of simultaneous uploads is re-evaluated every 2 s:

- **queue:** never more workers than pending operations;
- **PC usage (Windows only):** no keyboard/mouse for 5 min → max; in use → half; in use with CPU ≥ 75% → min; on battery → half;
- **server:** HTTP 429/503 → halve and hold for 30 s.

It doubles until the first throttle, then +1 per cycle. `holo status --stream` shows the
current value and why.

## Data safety

- Remote deletions go to the cloud's recycle bin; local content of items deleted remotely goes to
  the `trash` folder in holo's data directory (`holo config` shows it).
- A file edited locally and deleted remotely is **re-uploaded as new**, never discarded.
- Deletions are re-checked before running (undoing a delete or a move doesn't delete remotely).
- More than `mass_delete_threshold` deletions per minute are **held** until `holo ops release`.
- If the remote changed, the local version becomes a conflict copy. OneDrive checks that
  atomically (`If-Match`). Google Drive has no such check, so holo compares versions right before
  uploading; an edit made in the cloud in that instant remains in the file's version history.
- A file edited during its own upload isn't marked as synced (its `USN` on Windows; size,
  modification time and inode elsewhere).
- On macOS and Linux, downloads are written aside, verified against the cloud's hash and then
  swapped in, unless the file was edited meanwhile.

## Architecture

```
crates/
  holo-core      model, CloudProvider trait, RelPath, ignore rules, name rules, hashes
  holo-auth      generic OAuth 2.0 PKCE (loopback) + stored tokens
  holo-state     SQLite: accounts, roots, items (3-way base), local files, ops (journal), kv
  holo-http      authenticated HTTP client for providers: retries, throttling, errors
  holo-onedrive  Microsoft Graph: delta, ranged download, simple/session upload
  holo-gdrive    Google Drive API v3: change feed, listing, resumable upload; fake server for tests
  holo-local     LocalTree + LocalBackend: what the engine needs from the local side
  holo-cfapi     ... on Windows: Files On-Demand (sync root, placeholders, callbacks)
  holo-mirror    ... on macOS/Linux: ordinary files, folder watcher, unmounted-drive guard
  holo-engine    sync engine (provider- and filesystem-agnostic)
  holo-cli       `holo` binary (+ library used by the UI); platform.rs picks the backend
  holo-ui        `holo-ui` binary: tray icon + status window (Windows)
```

```
cloud ── changes() ──► plan (pure fn) ──► apply to LocalTree ──► SQLite
Explorer ── CF callback ──► LocalEvent ──► debounce/classify ──► journal (ops) ──► executor ──► cloud
placeholder read ── fetch_data ──► ranged download ──► 4 KiB-aligned write
```

A mirror (macOS/Linux) has no callbacks:

```
folder watcher ── "something changed at" ──► compare with SQLite (inode) ──► upload / move / delete ──► journal
cloud change ── download op (journal) ──► file next to the tree ──► verify ──► atomic swap
```

The engine touches the disk only through the `LocalTree` trait, so all of its logic (plan,
conflicts, uploads, deletions) is tested against an in-memory filesystem and a fake provider.
`crates/holo-engine/tests/drive_mirror.rs` tests all of it together: a real folder, the real
engine and a fake Google Drive over HTTP, including random changes on both sides at once.

**Adding a provider** = implement `holo_core::CloudProvider` (`holo-http` does most of the HTTP
side) and register it in `holo-cli/src/providers.rs`. Provider differences live in `Capabilities`
(per-folder vs. per-drive delta, hash algorithm, duplicate names).

**Adding a platform** = implement `holo_local::LocalBackend` and choose it in
`holo-cli/src/platform.rs`.

## Building from source

Requires Rust (stable, ≥ 1.93).

On macOS and Linux only the command line is of use (`libssl-dev` and `pkg-config` are needed on
Debian/Ubuntu):

```sh
cargo build --release -p holo-cli  # target/release/holo
```

On Windows:

```powershell
cargo build --release              # target\release\holo.exe + holo-ui.exe (keep them together)
.\installer\build.ps1              # + target\installer\holo-setup-<version>.exe
```

The installer needs [Inno Setup 6](https://jrsoftware.org/isinfo.php)
(`winget install JRSoftware.InnoSetup`).

Icons live in [`crates/holo-ui/assets/icons`](crates/holo-ui/assets/icons): `holo.svg` is the
app icon and each `holo-<status>.svg` is a complete tray variant. `build.rs` rasterizes them
(the `.ico` embedded in the executable and the tray/window pixels), so editing an SVG is enough.

### Releases

[`release.yml`](.github/workflows/release.yml) builds the installer, the portable zip and the
bare executables, plus the macOS and Linux archives, on every `v*` tag and attaches them to a
GitHub release. The tag must match
the workspace version in `Cargo.toml`. The `bump` task bumps that version, commits
(`🔖 vX.Y.Z`) and creates the annotated tag; `--push` also pushes the branch and the tag,
which triggers the release:

```powershell
cargo run -q -p xtask -- bump patch            # 0.1.0 -> 0.1.1 (commit + tag, local)
cargo run -q -p xtask -- bump minor --push     # 0.1.0 -> 0.2.0 and publish
cargo run -q -p xtask -- bump major            # 0.1.0 -> 1.0.0
cargo run -q -p xtask -- bump beta --push      # 0.1.0 -> 0.1.1-beta.0 -> 0.1.1-beta.1 ...
cargo run -q -p xtask -- bump beta-minor       # 0.1.0 -> 0.2.0-beta.0 (or beta-major)
cargo run -q -p xtask -- bump patch --push     # 0.1.1-beta.1 -> 0.1.1, the final release
```

A beta is published as a GitHub **pre-release**, for the *beta* [update channel](#updates) only.
The notes of a stable release cover everything since the previous stable one.

`bump` refuses to run with a dirty working tree or if the tag already exists.

Running the workflow manually only builds the artifacts (downloadable from the run).

### Tests

```powershell
cargo test --workspace                                                     # unit + engine scenarios
cargo test -p holo-cfapi --test real_sync_root -- --ignored --nocapture    # real Cloud Filter driver
```

On Linux add `--exclude holo-ui`. To look for sync bugs with more random scenarios:

```sh
HOLO_SEEDS=100..150 cargo test -p holo-engine --test drive_mirror random
```

The real-driver test registers a temporary sync root under `target/`, creates placeholders,
hydrates them from another process (PowerShell), checks the bytes, frees space, pins, renames,
deletes and verifies the notifications.

<details>
<summary>Coverage</summary>

Uses [`cargo-llvm-cov`](https://github.com/taiki-e/cargo-llvm-cov):

```powershell
rustup component add llvm-tools-preview    # once
cargo install cargo-llvm-cov --locked      # once

cargo llvm-cov --workspace --html --open   # HTML report (target/llvm-cov/html)
cargo llvm-cov --workspace --summary-only  # table in the terminal
cargo llvm-cov --workspace --lcov --output-path lcov.info   # for VS Code (Coverage Gutters)
```

The real-driver test (`--ignored`) is excluded; add `-- --include-ignored` to include it.
</details>

## Known limitations

- **Not yet validated against a real account at scale.** OneDrive is covered mainly by
  parsing/unit tests, Google Drive by tests against a fake server.
- Large upload sessions resume within the process, but not after a crash (they restart).
- Business accounts use whole-drive delta (Graph doesn't support per-folder delta there).
- No IPC: the UI and CLI talk to the daemon through the database (kv) and a stop event.
- `holo add-root` / `plan` refuse folders that another sync app already manages (e.g. the official
  OneDrive client) where the system tells: any sync root on Windows, `~/Library/CloudStorage` and
  iCloud Drive on macOS. Elsewhere, and on Linux, don't point two sync apps at the same folder.
- On macOS and Linux, what someone adds or moves in the cloud into a folder at the very moment you
  delete that folder goes to the cloud's trash with it. It can be restored from there.
- Shared items ("Add to my OneDrive") and OneNote packages are ignored.
- Hashes are not validated after hydration (only size/TLS); on macOS and Linux they are.
- Google Drive: only *My Drive* (no shared drives, *Shared with me* or shortcuts). Google Docs,
  Sheets and the like are skipped, since they have no file content. Files that share a name in the
  same folder get a suffix locally; the cloud keeps its names.
- macOS and Linux: symlinks and special files are skipped, and hard links become separate files;
  extended attributes (such as Finder tags) are lost when a new version arrives from the cloud.
  Case-only renames and moves are recognized less reliably on exFAT and network drives. A drive
  mounted *inside* a synced folder isn't guarded by `.holo/`.

See [ROADMAP.md](ROADMAP.md) for what's planned.

## License

MIT
