# pgroove

A fast native PostgreSQL admin UI written in Rust with [gpui-kit](https://gpui-kit.com).
Requires PostgreSQL 13 or newer on the server.

## Features

- Connections: saved profiles, passwords in the OS keychain, TLS modes, groups and colors,
  DBeaver import.
- Schema browser with search across all schemas and databases.
- SQL editor: completion, formatter, history, snippets, `EXPLAIN` / `EXPLAIN ANALYZE`,
  streaming CSV export.
- Data viewer: lazy loading, server-side sort and filter, cell selection, copy as
  TSV / CSV / JSON / Markdown.
- Table structure: columns, constraints, indexes, triggers, sizes, DDL.
- Staged row editing, applied atomically. Writes are blocked (read-only session) until you
  switch it off in the title bar.
- Monitoring: sessions, locks, `pg_stat_statements`, sizes, replication, settings.
- Light and dark themes (Catppuccin, custom JSON themes), session restore, in-app updates.

Press `Ctrl+K` for the command palette and settings.

## Install

Download the latest build from the
[releases page](https://github.com/bjornharrtell/pgroove/releases): Linux x86_64 (AppImage,
tarball), macOS arm64 (dmg, tarball), Windows x86_64 (zip).

- Linux needs a Wayland session (no X11 backend) and Vulkan.
- macOS builds are not notarized: run `xattr -cr /Applications/pgroove.app` before the first
  launch.

## Build

Needs current stable Rust (edition 2024). On Linux, see `.github/workflows/ci.yml` for the
required packages.

```bash
cargo run --release -p pgroove-app
```

## Configuration

Files live in `pgroove/` under the config dir (`~/.config`, `~/Library/Application Support`
or `%APPDATA%`). Query history is in the local data dir, the session in the state dir.

| File | Purpose |
|---|---|
| `connections.toml` | connection profiles (no passwords) |
| `settings.toml` | preferences |
| `keybindings.toml` | keybinding overrides |
| `snippets.toml` | snippets |
| `themes/*.json` | custom themes |

Environment: `PGROOVE_NO_UPDATE_CHECK=1` disables the update check,
`PGROOVE_NO_INTEGRATION=1` skips the AppImage launcher install.

## Development

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Database tests are skipped unless `PGROOVE_TEST_PG=host:port:user:password:database` is set
(CI measures coverage with a database). `PGROOVE_TEST_PG_TLS` and `PGROOVE_TEST_KEYRING=1`
enable the TLS and keychain tests. `packaging/patch-coverage.sh [base]` checks coverage of
changed lines.

Crates: `pgroove-core` (no UI), `pgroove-ui` (gpui views), `pgroove-app` (binary). Design notes:
[PLAN.md](PLAN.md).

Release: bump `version` in the root `Cargo.toml` and push a `vX.Y.Z` tag. Release notes come
from Conventional Commit subjects.

## License

MIT, see [LICENSE](LICENSE). Uses the [Catppuccin](https://github.com/catppuccin/catppuccin)
palettes (MIT, copyright (c) 2021 Catppuccin).
