# Disk Cleaner

[![CI](https://github.com/domsleee/disk-cleaner/actions/workflows/ci.yml/badge.svg)](https://github.com/domsleee/disk-cleaner/actions/workflows/ci.yml)
[![GitHub Release](https://img.shields.io/github/v/release/domsleee/disk-cleaner)](https://github.com/domsleee/disk-cleaner/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A fast, native cross-platform desktop app to visualize disk usage and clean up large files. Built with Rust and [egui](https://github.com/emilk/egui).

**[Website](https://domsleee.github.io/disk-cleaner/)** | **[Download](https://github.com/domsleee/disk-cleaner/releases/latest)**

![Scan results](docs/screenshots/app_tree_full.png)

## Features

- Cross-platform desktop releases for macOS, Linux, and Windows
- Scan any directory or volume with parallel traversal
- Tree view sorted by size with proportional size bars
- File type breakdown sidebar (archives, images, documents, etc.)
- Filter files by name
- Treemap visualization
- Trash or delete files directly from the UI
- Resume previous scans
- macOS native file icons

## Terminal scans

`disk-cleaner scan` runs locally, without opening a window. It reports disk
usage without deleting files. With no path, it scans the current directory.
Use the regular `disk-cleaner [PATH]` command for the desktop app.

From this checkout, install the command with
`cargo install --path . --locked --bin disk-cleaner --features windows-console`.
This puts the binary in Cargo's bin directory, usually `~/.cargo/bin`.
The console feature only affects Windows builds. For packaged builds that
include the CLI, add the Windows zip's `cli` directory to PATH or use the
Linux executable directly. On macOS the executable inside the installed app
is `/Applications/Disk Cleaner.app/Contents/MacOS/disk-cleaner`.

```sh
disk-cleaner scan "$HOME"                       # Largest immediate children
disk-cleaner scan "$HOME" --candidates --json   # Recognized tool and build folders
disk-cleaner scan "$HOME" --files --limit 10    # Largest files at any depth
```

For the startup drive on macOS or Linux, pass `/`. A Linux root scan skips
nested mounts, including virtual filesystems. Scan a separate mount explicitly
to include it. On macOS, privacy controls may prompt for access or omit
protected folders and increase the read error count.

To get top-level items and cleanup candidates from a single scan, run

```sh
printf '%s\n' '--candidates' | disk-cleaner scan / --session --private
```

In PowerShell, use the console executable and specify the drive root.

```powershell
'--candidates' | disk-cleaner scan "$env:SystemDrive\" --session --private
```

`--session` prints the first JSON report and keeps the tree in memory.
Send one line of flags at a time on standard input, such as `--inside ID`.
Each nonempty line returns one report or a JSON error. After an invalid
query the same snapshot remains available. Close the input to end the
session. Start a new scan to see changes on disk.

Each row has a local ID. Use the same scan root for follow-ups. Replace
`ID` below with an ID from the first command.

```sh
disk-cleaner scan "$HOME" --inside ID --private # Explore without showing names
disk-cleaner scan "$HOME" --reveal ID           # Include one item name
disk-cleaner scan "$HOME" --reveal-parent ID    # Include its immediate parent name
```

Keep the same mode, folder and limit when revealing names. Both reveal flags
accept comma-separated IDs. A missing ID stops the query before it prints
any names. Reveals apply only to that query. An immediate parent
name may identify a user or project.

Use `--rust-names` to include the Rust project folder's basename as
`rust_project` on project rows and their immediate `target` or `target-*`
directories. The scanner checks for a regular `Cargo.toml` in the project
folder. It never opens the manifest or uses its contents. This option does
not reveal source filenames, custom target names or ancestor paths.

To enable this preference for your account, put `{"rust_names":true}` in
`scan.json` beside the scan ID key described below. Other accounts start with
names hidden. Use `--private` to suppress all names and reject explicit
reveal options. At session startup it applies to every subsequent query.

The local directory for `scan.json` and `scan-id.key` depends on the OS.

- macOS uses `~/Library/Application Support/disk-cleaner/`.
- Linux uses `$XDG_DATA_HOME/disk-cleaner/` or `~/.local/share/disk-cleaner/`.
- Windows uses `%LOCALAPPDATA%\disk-cleaner\`.

Run as your normal user. On Unix, the ID key must belong to your account
and have private permissions (mode `0600`).

`--json` returns `version`, `total_bytes` for the scanned folder, `matched`,
`truncated`, `read_errors` and `items`. A nonzero `read_errors` means the
scan encountered read failures anywhere under the root and totals may be
incomplete. `truncated` indicates that the report exceeded the item limit
(20 by default). Each item has an ID, parent ID, type, category and byte
count. Directories include a child count.
Candidate folders are identified by naming conventions and project markers.
They can contain valuable data, including tracked files. Verify each folder
before deciding what to remove. Invalid startup arguments exit with code 2
and write an error to stderr.

The CLI stores one random key in the user's local application data directory
under `disk-cleaner/scan-id.key`. It stores no scan history or list of paths.
An ID refers to a path within the scan root. It survives size changes, so
repeated reports can be correlated. Renaming a path changes its ID.
Anyone with access to the same shell can request names directly. For an
untrusted assistant, pass along only the reviewed report.

## Install

Download the latest release for your platform:

| Platform | Download |
|----------|----------|
| macOS (universal) | [Disk-Cleaner-mac.dmg](https://github.com/domsleee/disk-cleaner/releases/latest/download/Disk-Cleaner-mac.dmg) |
| Linux x86_64 | [Disk-Cleaner-linux-x86_64.tar.gz](https://github.com/domsleee/disk-cleaner/releases/latest/download/Disk-Cleaner-linux-x86_64.tar.gz) |
| Windows x86_64 | [Disk-Cleaner-windows-x86_64.zip](https://github.com/domsleee/disk-cleaner/releases/latest/download/Disk-Cleaner-windows-x86_64.zip) |

> **macOS note:** The app is not notarized. On first launch, right-click the app and select "Open" to bypass Gatekeeper.

Or build from source with Rust 1.92 or newer.

```sh
git clone https://github.com/domsleee/disk-cleaner.git
cd disk-cleaner
cargo build --release
```

The binary will be at `target/release/disk-cleaner`.

## Screenshots

**Home screen:** pick a volume or open a directory to scan.

![Home screen](docs/screenshots/app_home.png)

**Tree view:** browse the file tree sorted by size, filter by type.

![Scan results](docs/screenshots/app_tree.png)

**Treemap:** visual overview of disk usage.

![Treemap](docs/screenshots/app_treemap.png)

## License

MIT
