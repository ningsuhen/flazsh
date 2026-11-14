# Source in the owner's dedicated interactive test pane. Writes only shell UX
# configuration; never dumps history, aliases, environment values, or private paths.
() {
  local report=${1:?pass an output path}
  {
    print -r -- "zsh=$ZSH_VERSION terminal=$TERM colors=${terminfo[colors]:-unknown} size=${COLUMNS}x${LINES}"
    print -r -- '--- keymaps ---'
    bindkey -lL
    print -r -- '--- interactive bindings ---'
    local keymap key
    for keymap in main emacs viins vicmd; do
      print -r -- "keymap=$keymap"
      for key in '^R' '^T' '^I' '^ ' '^[[F' '^[[C' '^[^[[C' '^A' '^E' '^P' '^N' '^?' '^[[Z'; do
        bindkey -M "$keymap" "$key"
      done
    done
    print -r -- '--- widget presence ---'
    local widget
    for widget in autosuggest-accept autosuggest-execute histdb-fzf-widget fzf-file-widget fzf-history-widget expand-or-complete menu-complete backward-kill-word; do
      if (( ${+widgets[$widget]} )); then
        print -r -- "$widget=${widgets[$widget]}"
      else
        print -r -- "$widget=MISSING"
      fi
    done
    print -r -- '--- active hooks ---'
    print -rl -- "precmd:${(j:,:)precmd_functions}" "preexec:${(j:,:)preexec_functions}" "chpwd:${(j:,:)chpwd_functions}"
    print -r -- '--- prompt behavior ---'
    print -r -- "promptsubst=$options[promptsubst] transientrprompt=$options[transientrprompt] interactivecomments=$options[interactivecomments]"
    print -r -- "suggestion_style=${ZSH_AUTOSUGGEST_HIGHLIGHT_STYLE:-unset}"
  } >| "$report"
  print -r -- "FLAZSH_BINDINGS_CAPTURED"
} "$@"
