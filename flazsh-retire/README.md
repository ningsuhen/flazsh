# flazsh-retire

Staged, reversible removal of what flazsh replaces in an existing zsh setup, plus a
one-time history import. Plugins retired: zsh-autosuggestions,
zsh-history-substring-search, zsh-histdb, and prompt git-status plugins
(gitstatus, git-prompt, zsh-git-prompt).

```sh
flazsh-retire plan                  # read-only report and readiness gates
flazsh-retire [--execute] backup    # copy the files to edit, $HISTFILE and any zsh-histdb database
flazsh-retire [--execute] import    # add that history to flazsh's database (once)
flazsh-retire [--execute] disable   # switch off the replaced plugins in the startup files
flazsh-retire [--execute] rollback  # remove the import, restore edited files byte for byte
```

Every command is a dry run without `--execute`. Files are read from `$ZDOTDIR`, else
`$HOME`: `.zshrc`, `.zshenv`, `.zprofile`, and an antidote `.zsh_plugins.txt`.

- **Disable** comments out a line with a `: # flazsh-retired:` prefix (`#` in a plugin
  list), or drops the name from a `plugins=( ... )` array. A match inside a multi-line
  statement is reported, not edited. A symlinked or read-only file is never edited;
  the lines to change are printed instead.
- **Import** reads `$HISTFILE` (else a `HISTFILE=` assignment in the config, else
  `.zsh_history`) and a zsh-histdb database (`$HISTDB_FILE`, else
  `~/.histdb/zsh-history.db`), skips file entries histdb already has, and writes into
  `$FLAZSH_HISTORY_DB` (else `~/.local/share/flazsh/history.db`) in one transaction.
- **Gates:** `import` and `disable` need a verified backup; `disable` also needs a
  reachable flazsh daemon and files unchanged since the backup. `import` runs once
  until rolled back.
- **Rollback** refuses to overwrite a file changed since it was edited. Backups are
  never deleted. State is an append-only manifest under
  `~/.local/state/flazsh-retire/`.
