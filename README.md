# grok-rewind

file-level rewind and checkpoint undo for grok-build, claude code, codex, and other coding agents.

grok-build's built-in `/rewind` rolls back chat history, not files on disk. `grok-rewind` snapshots tracked and untracked files before agent edits into a local blake3 + zstd content-addressed store without touching git history, and saves an automatic pre-restore backup before every restore.

## build

```sh
cargo install --path .
```

## hook & plugin setup

grok-build plugin:

```sh
grok plugin install bimboooo55/grok-rewind --trust
```

or install hooks directly into a project:

```sh
grok-rewind install grok
grok-rewind install claude
```

for codex / mcp clients (`~/.grok/config.toml` or `.mcp.json`):

```toml
[mcp_servers.grok-rewind]
command = "grok-rewind"
args = ["mcp"]
```

## usage

```sh
grok-rewind snap -m "before refactor"
grok-rewind list
grok-rewind diff ~1
grok-rewind restore ~1 --dry-run
grok-rewind restore ~1
grok-rewind restore s0002 --file src/main.rs
grok-rewind status
grok-rewind gc --keep 30
grok-rewind sessions
```

selectors accept snapshot id, prefix, sequence number, `latest`, `~N`, or `prompt:<id>`. pass `--json` for machine output or `--root DIR` to target another repo.

## storage

snapshots live in `.grok-rewind/` (auto-added to `.git/info/exclude`), or set `GROK_REWIND_DIR` to store them outside the repo.

## license

MIT
