# grok-rewind

undo file edits made by coding agents without touching git history.

grok-build's built-in `/rewind` rolls back chat messages, not files on disk. `grok-rewind` saves a local snapshot of tracked and untracked files before an agent edits them (stored with blake3 + zstd) so you can diff or restore any step. before every restore, it also saves a backup of your current files.

## install

```sh
cargo install --path .
```

## hook & plugin setup

grok-build plugin:

```sh
grok plugin install bimboooo55/grok-rewind --trust
```

or add hooks to a project:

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

## commands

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

selectors accept snapshot id, prefix, number, `latest`, `~N`, or `prompt:<id>`. pass `--json` for json output or `--root DIR` to target another repo.

## storage

snapshots live in `.grok-rewind/` (added to `.git/info/exclude`), or set `GROK_REWIND_DIR` to store them outside the repo.

## license

MIT
