---
name: rewind
description: list, diff, and restore workspace file checkpoints saved by grok-rewind
---

Use the `grok-rewind` MCP tools (`list`, `diff`, `restore`, `snapshot`, `status`, `gc`) or run `grok-rewind` in the shell when the user wants to inspect or undo file changes from earlier turns.

Always inspect with `list` and `diff` (or `restore` with `dry_run: true`) before restoring files. Every restore automatically creates a pre-restore backup snapshot first unless `no_backup` is set.
