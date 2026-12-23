# flazsh-cutover

Staged, reversible switch of an existing zsh setup to flazsh. No dotfile manager
is assumed: think vanilla zsh with some plugins.

```sh
flazsh-cutover prepare .tmp/cutover   # read-only; writes only inside the .tmp directory
sh .tmp/cutover/backup.sh             # checksummed copy of .zshrc, .zshenv, .zprofile
sh .tmp/cutover/install-assets.sh     # module, adapter and tools into an immutable directory
sh .tmp/cutover/build-store.sh        # compile the previous config into a generation
FLAZSH_CUTOVER_CONFIRM=yes sh .tmp/cutover/apply.sh
sh .tmp/cutover/rollback.sh           # restore the backed-up files, byte for byte
```

`prepare` ends by printing these scripts in order. `build-store.sh` and
`preflight.sh` name the script to run when something they need is missing.

Stages: prepare, backup, apply, rollback. `apply.sh` is a dry run without
`FLAZSH_CUTOVER_CONFIRM=yes`; with it, it runs preflight and backup first, then
swaps files in atomically (a failure leaves every old file intact).

**Re-running on a machine already cut over.** If the installed `.zshrc` has been
edited by hand, `prepare` lists the added lines and `apply.sh` first saves the
edited file to `~/.local/state/flazsh-cutover/edited-<time>/.zshrc`. Re-add what
you still need afterwards.

**Where.** Startup files are read from `$ZDOTDIR`, else `$HOME`: `.zshrc`,
`.zshenv`, `.zprofile`. Only `.zshrc` is replaced; the old one stays beside it as
`.zshrc.pre-flazsh` and is what `flazsh-build` compiles.

**What it recognises** (reported by `prepare`, never required): a plain `.zshrc`
with hand-sourced plugins; oh-my-zsh, zinit, antidote, zplug; zsh-autosuggestions,
zsh-syntax-highlighting, zsh-history-substring-search; powerlevel10k, starship,
pure or the default prompt. Plugins flazsh replaces are listed; remove them with
`flazsh-retire`.

**Symlinked or read-only `.zshrc`.** It is never edited through. `prepare` stages
nothing and prints the one line to add by hand, then stops.

`build-store.sh` keeps the store fresh with a launchd agent on macOS; elsewhere run
`flazsh-build refresh` after editing the config.
