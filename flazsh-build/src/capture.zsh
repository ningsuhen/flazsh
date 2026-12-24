# Executed only by the compiler in a disposable interactive zsh process.
# The input is trusted executable code, not sandboxed data.
builtin zmodload zsh/zle || exit 1
typeset -ga __flazsh_original_maps=( ${(f)"$(builtin bindkey -l)"} )
typeset -ga __flazsh_baseline
typeset -gA __flazsh_before __flazsh_original_options
# Names a replaced plugin (profile.zsh: powerlevel10k) left behind and that cannot be unset.
(( ${+parameters[__flazsh_excluded_params]} )) || typeset -ga __flazsh_excluded_params=() __flazsh_excluded_mathfuncs=()
# Special parameters that are user configuration: a changed one is replayed.
typeset -ga __flazsh_special_config=(path cdpath PROMPT PS2 PS3 PS4 RPROMPT RPS2 SPROMPT HISTCHARS WORDCHARS
  HISTFILE HISTSIZE SAVEHIST KEYTIMEOUT REPORTTIME TIMEFMT LISTMAX DIRSTACKSIZE PROMPT_EOL_MARK
  ZLE_RPROMPT_INDENT ZLE_REMOVE_SUFFIX_CHARS ZLE_SPACE_SUFFIX_CHARS fignore TMPPREFIX PERIOD TMOUT
  FUNCNEST LANG histchars LISTPROMPT MAILCHECK NULLCMD READNULLCMD IFS psvar mailpath manpath module_path)
# Replayed even when unchanged from the build's inherited environment: /etc/zshrc (macOS)
# runs between the environment and the user's rc at runtime and resets these.
typeset -ga __flazsh_special_pinned=(HISTFILE HISTSIZE SAVEHIST KEYTIMEOUT REPORTTIME TIMEFMT LISTMAX DIRSTACKSIZE
  PROMPT_EOL_MARK ZLE_RPROMPT_INDENT ZLE_REMOVE_SUFFIX_CHARS ZLE_SPACE_SUFFIX_CHARS fignore TMPPREFIX PERIOD TMOUT)
# Search paths every shell inherits from its caller. The rc edits the inherited
# value, so the replay re-applies that edit at runtime: entries the caller added
# (a venv, a CI shim directory) survive instead of being replaced by the build's.
typeset -ga __flazsh_special_inherited=(path manpath)
# Special parameters that change by themselves or mirror live state: never replayed.
# A changed special in neither list fails the build, so nothing is dropped silently.
typeset -ga __flazsh_special_volatile=(RANDOM SECONDS EPOCHSECONDS EPOCHREALTIME LINENO HISTCMD PWD OLDPWD
  COLUMNS LINES TTY TTYIDLE status pipestatus ERRNO ARGC argv funcstack functrace funcsourcetrace funcfiletrace
  zsh_eval_context ZSH_EVAL_CONTEXT ZSH_SUBSHELL ZSH_ARGZERO ZSH_NAME ZSH_VERSION USERNAME UID EUID GID EGID
  LOGNAME HOST HOSTTYPE MACHTYPE OSTYPE VENDOR CPUTYPE SHLVL TERM TERMINFO TERMINFO_DIRS
  LOGCHECK WATCH watch WATCHFMT FPATH fpath FIGNORE PATH CDPATH MANPATH MAILPATH MODULE_PATH PSVAR
  PS1 RPS1 prompt rprompt BUFFER CURSOR LBUFFER RBUFFER PREBUFFER PREDISPLAY POSTDISPLAY WIDGET LASTWIDGET
  KEYS NUMERIC HISTNO CONTEXT PENDING KEYMAP CUTBUFFER MARK REGION_ACTIVE ZLE_STATE LASTSEARCH
  BUFFERLINES CURRENT UNDO_CHANGE_NO ZLS_COLORS ZLS_COLOURS
  history historywords commands functions aliases galiases saliases builtins reswords widgets keymaps
  options parameters modules nameddirs userdirs usergroups jobstates jobtexts jobdirs dirstack dis_aliases
  dis_builtins dis_functions dis_galiases dis_patchars dis_reswords dis_saliases patchars errnos sysparams
  termcap terminfo mapfile signals zsh_scheduled_events zle_bracketed_paste ZLE_LINE_ABORTED ZLE_RECURSIVE_EDIT
  sysexits PPID OPTARG OPTIND TRY_BLOCK_ERROR TRY_BLOCK_INTERRUPT dis_functions_source functions_source
  epochtime PROMPT2 PROMPT3 PROMPT4
  langinfo SRANDOM zgdbm)
# `typeset -p` omits the value of a hidden parameter, and compinit declares all its tables
# hidden. Snapshot and serialize with the flag off; globals.zsh turns it back on.
typeset -ga __flazsh_hidden=()
function __flazsh_unhide {
  local __flazsh_name
  for __flazsh_name in ${(k)parameters}; do
    [[ $parameters[$__flazsh_name] == *hideval* && $parameters[$__flazsh_name] != *(local|readonly|special)* ]] || continue
    builtin typeset -g +H -- "$__flazsh_name"
    __flazsh_hidden+=( "$__flazsh_name" )
  done
}
# Inspecting tied defaults (for example watch) materializes companion globals
# such as LOGCHECK. The second pass includes those native defaults as well.
repeat 2; do
__flazsh_unhide
__flazsh_baseline=( ${(k)parameters} )
() {
  local __flazsh_parameter
  for __flazsh_parameter in $__flazsh_baseline; do
    if [[ $parameters[$__flazsh_parameter] == *special* ]]; then
      (( ${__flazsh_special_volatile[(Ie)$__flazsh_parameter]} )) && continue
    fi
    __flazsh_before[$__flazsh_parameter]=$(builtin typeset -p "$__flazsh_parameter")
  done
}
done
for __flazsh_parameter in $__flazsh_special_inherited; do
  builtin set -A "__flazsh_inherited_$__flazsh_parameter" "${(@P)__flazsh_parameter}"
done
builtin source "$1" || exit 1
__flazsh_original_options=( "${(@kv)options}" )
builtin unsetopt aliases
(( $+functions[__flazsh_capture] )) && { print -u2 'reserved function __flazsh_capture exists'; exit 1; }
function __flazsh_capture {
  # Save options before emulate changes this function's execution environment.
  local -A __flazsh_saved_options=( "${(@kv)__flazsh_original_options}" )
  emulate -L zsh
  setopt noaliases extendedglob
  local -a __flazsh_features __flazsh_enabled __flazsh_inherited __flazsh_value
  local __flazsh_out=$1 __flazsh_name __flazsh_body __flazsh_map __flazsh_line __flazsh_flags __flazsh_dir __flazsh_file __flazsh_stub __flazsh_anchor
  local -a __flazsh_stable=( ${FLAZSH_BUILD_GLOBALS[@]} )
  local -a __flazsh_runtime=( ${FLAZSH_BUILD_RUNTIME_GLOBALS[@]} )
  local -i __flazsh_invalid=0
  # A generation is plain text on disk and outlives a rotated value, so a name that
  # looks like it holds a secret is never written: the shell takes it from its
  # environment. Names that only say where something is (a file, a directory) stay.
  local -a __flazsh_secrets=()
  for __flazsh_name in ${(ok)parameters}; do
    [[ $__flazsh_name == (#i)((*_|)(key|keys|secret|secrets|token|tokens|password|passwd|passphrase|pat|dsn|credential|credentials|auth|sid)(_*|)|*(apikey|secretkey|accesskey|token|secret|password|passwd)|*_url) ]] || continue
    [[ $__flazsh_name == __flazsh_* || $__flazsh_name == (#i)*_(file|path|dir|sock|home) ]] && continue
    [[ $parameters[$__flazsh_name] == *special* ]] && continue
    (( ${__flazsh_special_config[(Ie)$__flazsh_name]} )) && continue
    __flazsh_secrets+=( $__flazsh_name )
  done
  __flazsh_excluded_params+=( $__flazsh_secrets )
  local -a __flazsh_dropped=( ${__flazsh_secrets:*__flazsh_stable} )
  (( $#__flazsh_dropped )) && print -u2 -r -- "not written, looks like a secret: $__flazsh_dropped"
  __flazsh_unhide
  builtin unfunction __flazsh_unhide
  # Capturing arbitrary globals could freeze a PID, descriptor, daemon session,
  # or a plugin's half-initialized runtime. Require an explicit static contract.
  for __flazsh_name in ${(k)__flazsh_before}; do
    [[ $__flazsh_name == __flazsh_* ]] && continue
    [[ -n $parameters[$__flazsh_name] ]] && continue
    (( ${__flazsh_special_config[(Ie)$__flazsh_name]} )) && continue
    print -u2 -r -- "uncaptured unset global: $__flazsh_name"
    __flazsh_invalid=1
  done
  for __flazsh_name in ${(k)parameters}; do
    [[ $__flazsh_name == __flazsh_* || $__flazsh_name == FLAZSH_BUILD_* ]] && continue
    (( ${__flazsh_runtime[(Ie)$__flazsh_name]} || ${__flazsh_excluded_params[(Ie)$__flazsh_name]} )) && continue
    if [[ $parameters[$__flazsh_name] == *special* ]]; then
      (( ${__flazsh_special_config[(Ie)$__flazsh_name]} || ${__flazsh_special_volatile[(Ie)$__flazsh_name]} )) && continue
      # Punctuation/positional parameters ($$, $!, $_, $0 ...) are per-process by definition.
      [[ $__flazsh_name == [A-Za-z][A-Za-z0-9_]# ]] || continue
      [[ $__flazsh_name == [A-Za-z_][A-Za-z0-9_]# && -n $__flazsh_before[$__flazsh_name] &&
         $__flazsh_before[$__flazsh_name] == "$(builtin typeset -p "$__flazsh_name" 2>/dev/null)" ]] && continue
      print -u2 -r -- "uncaptured special parameter: $__flazsh_name (add to __flazsh_special_config or __flazsh_special_volatile)"
      __flazsh_invalid=1
      continue
    fi
    [[ $parameters[$__flazsh_name] == *local* ]] && continue
    # Plain (non-special) config names such as HISTFILE are replayed by the loop below.
    (( ${__flazsh_special_config[(Ie)$__flazsh_name]} )) && continue
    if (( ${__flazsh_baseline[(Ie)$__flazsh_name]} )); then
      [[ $__flazsh_before[$__flazsh_name] == "$(builtin typeset -p "$__flazsh_name")" ]] && continue
    fi
    (( ${__flazsh_stable[(Ie)$__flazsh_name]} )) || {
      print -u2 -r -- "uncaptured global: $__flazsh_name (declare static names in FLAZSH_BUILD_GLOBALS)"
      __flazsh_invalid=1
    }
  done
  : > "$__flazsh_out/globals.zsh"
  for __flazsh_name in ${__flazsh_stable:|__flazsh_excluded_params}; do
    (( ${__flazsh_runtime[(Ie)$__flazsh_name]} )) && { print -u2 -r -- "conflicting static/runtime global: $__flazsh_name"; __flazsh_invalid=1; continue; }
    [[ $__flazsh_name == [A-Za-z_][A-Za-z0-9_]# ]] || { print -u2 'invalid static global name'; __flazsh_invalid=1; continue; }
    [[ $__flazsh_name == (#i)(*_|)(session|pid|fd)(_*|) || $__flazsh_name == SECURITYSESSIONID || $__flazsh_name == FLAZSH_* || $__flazsh_name == __flazsh_* ]] && {
      print -u2 -r -- "process identity cannot be captured: $__flazsh_name"; __flazsh_invalid=1; continue
    }
    if [[ -z $parameters[$__flazsh_name] || $parameters[$__flazsh_name] == *readonly* ]]; then
      print -u2 -r -- "static global is missing, special, or readonly: $__flazsh_name"; __flazsh_invalid=1; continue
    fi
    if [[ $parameters[$__flazsh_name] == *special* ]]; then
      (( ${__flazsh_special_config[(Ie)$__flazsh_name]} )) && continue
      case $__flazsh_name in PATH|CDPATH|prompt|PS1|RPS1|FPATH|fpath) continue ;; esac
      print -u2 -r -- "static global is missing, special, or readonly: $__flazsh_name"; __flazsh_invalid=1; continue
    fi
    # Config names (e.g. HISTFILE) are emitted once, by the special-config loop below.
    (( ${__flazsh_special_config[(Ie)$__flazsh_name]} )) && continue
    # Inherited from the environment and left alone by the rc: not the rc's to set.
    [[ $parameters[$__flazsh_name] == *export* &&
       $__flazsh_before[$__flazsh_name] == "$(builtin typeset -p "$__flazsh_name")" ]] && continue
    builtin typeset -p "$__flazsh_name" >> "$__flazsh_out/globals.zsh" || return 1
  done
  (( __flazsh_invalid )) && return 1
  : > "$__flazsh_out/fpath.inputs"
  for __flazsh_name in "${fpath[@]}"; do
    builtin printf '%s\0' "$__flazsh_name" >> "$__flazsh_out/fpath.inputs"
  done
  print -rl -- $__flazsh_runtime > "$__flazsh_out/runtime-required.txt"
  : > "$__flazsh_out/modules.zsh"
  for __flazsh_name in ${(f)"$(builtin zmodload)"}; do
    case $__flazsh_name in
      zsh/main) continue ;;
      zsh/complete|zsh/compctl|zsh/complist|zsh/computil|zsh/datetime|zsh/files|zsh/langinfo|zsh/mathfunc|zsh/nearcolor|zsh/net/socket|zsh/parameter|zsh/param/private|zsh/regex|zsh/sched|zsh/stat|zsh/system|zsh/termcap|zsh/terminfo|zsh/watch|zsh/zle|zsh/zleparameter|zsh/zpty|zsh/zselect|zsh/zutil)
        __flazsh_features=( ${(f)"$(builtin zmodload -lF "$__flazsh_name" 2>/dev/null)"} )
        __flazsh_enabled=( ${(M)__flazsh_features:#+*} )
        # Some modules act when loaded, beyond their features: zle (keymaps,
        # widgets), param/private (`local -P`, `typeset -P`) and featureless ones
        # such as complist (the menuselect keymap). These load eagerly.
        if [[ $__flazsh_name == (zsh/zle|zsh/param/private) ]] || (( ! $#__flazsh_features )); then
          print -r -- "builtin zmodload ${(qqq)__flazsh_name} || return" >> "$__flazsh_out/modules.zsh"
        elif (( $#__flazsh_enabled )); then
          # Every other module autoloads its enabled features: it loads on first
          # use, as in stock zsh, and enables only what was captured (a full load
          # of zsh/files would shadow rm, mv, ln and chmod). An eager replay would
          # also load every parameter module the inspection above touched, at
          # 32 KiB or more of private pages each, in every shell.
          print -r -- "builtin zmodload -Fa ${(qqq)__flazsh_name} ${(j: :)${(@qqq)__flazsh_enabled#+}} || return" >> "$__flazsh_out/modules.zsh"
        fi ;;
      *) print -u2 -r -- "unsupported module: $__flazsh_name"; return 1 ;;
    esac
  done
  # Canonical tied arrays restore their scalar partner automatically. Only
  # changed native config is serialized, leaving inherited runtime defaults live.
  for __flazsh_name in $__flazsh_special_config; do
    if (( ! ${__flazsh_special_pinned[(Ie)$__flazsh_name]} )) || [[ -z $parameters[$__flazsh_name] ]]; then
      [[ $__flazsh_before[$__flazsh_name] == "$(builtin typeset -p "$__flazsh_name" 2>/dev/null)" ]] && continue
    fi
    [[ -n $parameters[$__flazsh_name] ]] || {
      print -r -- "builtin unset ${(qqq)__flazsh_name}" >> "$__flazsh_out/globals.zsh"
      continue
    }
    if (( ${__flazsh_special_inherited[(Ie)$__flazsh_name]} )); then
      __flazsh_inherited=( "${(@P)${:-__flazsh_inherited_$__flazsh_name}}" )
      __flazsh_value=( "${(@P)__flazsh_name}" )
      # The anchor is where the rc expanded the inherited value: its first entry,
      # else the first surviving inherited entry. With none, the rc replaced the
      # value outright, and the snapshot alone is replayed.
      __flazsh_anchor=
      if (( $#__flazsh_inherited && ${__flazsh_value[(Ie)$__flazsh_inherited[1]]} )); then
        __flazsh_anchor=$__flazsh_inherited[1]
      else
        for __flazsh_line in "${__flazsh_value[@]}"; do
          (( ${__flazsh_inherited[(Ie)$__flazsh_line]} )) && { __flazsh_anchor=$__flazsh_line; break; }
        done
      fi
      if [[ -n $__flazsh_anchor ]]; then
        {
          print -r -- "builtin set -A __flazsh_inherited \"\${(@)$__flazsh_name}\""
          builtin typeset -p "$__flazsh_name" || return 1
          print -r -- "builtin typeset -g __flazsh_anchor=${(qqq)__flazsh_anchor}"
          print -r -- "builtin typeset -gi __flazsh_at=\${${__flazsh_name}[(ie)\$__flazsh_anchor]}"
          print -r -- "$__flazsh_name=( \"\${(@)${__flazsh_name}[1,__flazsh_at-1]}\" \"\${(@)__flazsh_inherited:|$__flazsh_name}\" \"\${(@)${__flazsh_name}[__flazsh_at,-1]}\" )"
          print -r -- "builtin unset __flazsh_inherited __flazsh_anchor __flazsh_at"
        } >> "$__flazsh_out/globals.zsh" || return 1
        continue
      fi
    fi
    builtin typeset -p "$__flazsh_name" >> "$__flazsh_out/globals.zsh" || return 1
  done
  for __flazsh_name in ${(u)__flazsh_hidden:*__flazsh_stable}; do
    (( ${__flazsh_excluded_params[(Ie)$__flazsh_name]} )) && continue
    print -r -- "builtin typeset -g -H -- $__flazsh_name" >> "$__flazsh_out/globals.zsh"
  done
  local -a __flazsh_compiled __flazsh_deferred
  local -a __flazsh_names=( ${(ok)functions} )
  : > "$__flazsh_out/functions.zsh"
  : > "$__flazsh_out/deferred.zsh"
  for __flazsh_name in $__flazsh_names; do
    [[ $__flazsh_name == __flazsh_capture ]] && continue
    __flazsh_body=$functions[$__flazsh_name]
    if [[ $__flazsh_body == *'builtin autoload -X'* ]]; then
      # Opt-in promotion freezes a plain, unambiguous disk provider into the
      # generation. Anything not resolved with certainty keeps lazy disk lookup.
      if (( ${FLAZSH_BUILD_PROMOTE_AUTOLOADS:-0} )) && [[ $__flazsh_name != (*/*|''|.|..) ]] \
         && __flazsh_stub=$(builtin functions -- "$__flazsh_name") \
         && [[ $__flazsh_stub =~ 'builtin autoload -X([A-Za-z]*)' && $match[1] == [Uz]# ]]; then
        # $functions omits the ksh/zsh style flags; `functions` prints them.
        __flazsh_flags=$match[1] __flazsh_file=
        for __flazsh_dir in "${fpath[@]}"; do
          [[ $__flazsh_dir == /* ]] || break
          [[ -e $__flazsh_dir.zwc || -e $__flazsh_dir/$__flazsh_name.zwc ]] && break
          if [[ -f $__flazsh_dir/$__flazsh_name && -r $__flazsh_dir/$__flazsh_name ]]; then
            __flazsh_file=$__flazsh_dir/$__flazsh_name
            break
          fi
        done
        if [[ -n $__flazsh_file ]]; then
          /bin/mkdir -p -- "$__flazsh_out/promoted" &&
            /bin/cp -- "$__flazsh_file" "$__flazsh_out/promoted/$__flazsh_name" || return 1
          print -r -- "$__flazsh_flags $__flazsh_name" >> "$__flazsh_out/promoted.names"
          continue
        fi
      fi
      # Preserve the stub's own zsh/ksh/alias flags and defer disk lookup.
      # Replay as a native autoload, not as a `name () { builtin autoload -X }` stub function:
      # the stub's own call frame shifts compsys' tag nesting, so the first completion that loads
      # _tags fails with "no tags registered". Keep the stub's own zsh/ksh flags.
      # A stub autoloaded by absolute path names its directory (`-XUz /dir`). Keep it: a replay
      # by bare name searches fpath, which need not hold that directory (znap's own helpers).
      __flazsh_stub=$(builtin functions -- "$__flazsh_name")
      [[ $__flazsh_stub =~ 'builtin autoload -X([A-Za-z]*)( (/[^[:space:]]+))?' ]] || { print -u2 -r -- "unrecognized autoload stub: $__flazsh_name"; return 1; }
      __flazsh_file=$__flazsh_name
      [[ -n $match[3] ]] && __flazsh_file=$match[3]/$__flazsh_name
      print -r -- "builtin autoload ${match[1]:+-$match[1] }-- ${(qqq)__flazsh_file}" >> "$__flazsh_out/deferred.zsh"
      __flazsh_deferred+=( "$__flazsh_name" )
    else
      builtin functions -- "$__flazsh_name" >> "$__flazsh_out/functions.zsh"
      __flazsh_compiled+=( "$__flazsh_name" )
    fi
  done
  if (( ! $#__flazsh_compiled )); then
    print -r -- '__flazsh_empty_digest() { :; }' >> "$__flazsh_out/functions.zsh"
    __flazsh_compiled=(__flazsh_empty_digest)
  fi
  print -rl -- $__flazsh_compiled > "$__flazsh_out/functions.names"
  # A function that copies another's body (`functions[x]="$functions[y]"`) copies
  # whatever y is at that moment. Lazily loaded, y is only an autoload stub, and the
  # copy then autoloads x by name and fails ("function definition file not found");
  # zsh-autocomplete's compadd wrapper broke so. Every captured function a body reads
  # through $functions[...] is loaded eagerly. Expansions in the subscript match any
  # text; a subscript that is nothing but an expansion names no particular function.
  local -a __flazsh_eager=() __flazsh_eager_patterns=()
  local __flazsh_rest __flazsh_subscript __flazsh_literal
  for __flazsh_name in $__flazsh_compiled; do
    __flazsh_rest=$functions[$__flazsh_name]
    # The subscript may itself hold one, as in zinit's `$functions[name-$match[7]]`.
    while [[ $__flazsh_rest =~ '\$\{?functions\[(([^][]|\[[^]]*\])+)\]' ]]; do
      __flazsh_subscript=${match[1]//[\"\']/}
      __flazsh_rest=${__flazsh_rest[MEND+1,-1]}
      [[ $__flazsh_subscript == \(* ]] && continue
      # Expansions become NUL, then `*`; what is left is quoted so it matches only itself.
      __flazsh_literal=${${__flazsh_subscript//\$\{[^\}]#\}/$'\0'}//\$[[:alnum:]_\#@]##(\[[^\]]#\])#/$'\0'}
      [[ -n ${__flazsh_literal//$'\0'/} ]] && __flazsh_eager_patterns+=( ${${(b)__flazsh_literal}//$'\0'/\*} )
    done
  done
  for __flazsh_pattern in ${(u)__flazsh_eager_patterns}; do
    __flazsh_eager+=( ${(M)__flazsh_compiled:#${~__flazsh_pattern}} )
  done
  # `print -l` with no words still writes an empty line; an empty list is an empty file.
  : > "$__flazsh_out/eager.names"
  if (( $#__flazsh_eager )); then
    print -rl -- ${(ou)__flazsh_eager} > "$__flazsh_out/eager.names" || return 1
  fi
  {
    print -r -- '# Generated shell configuration; arbitrary parameters are not captured.'
    builtin typeset -p fpath
    # User-defined arithmetic functions have a separate native registry; their
    # shell bodies alone do not register expressions such as autocomplete max().
    for __flazsh_line in ${(f)"$(builtin functions -M)"}; do
      (( ${__flazsh_excluded_mathfuncs[(Ie)${(Q)${(z)__flazsh_line}[3]}]} )) && continue
      print -r -- "builtin $__flazsh_line"
    done
    # Plugins use hash -d names (for example ~autocomplete) inside deferred
    # functions. They are native configuration, not ordinary global variables.
    for __flazsh_name in ${(ok)nameddirs}; do
      __flazsh_line="$__flazsh_name=$nameddirs[$__flazsh_name]"
      print -r -- "builtin hash -d ${(qqq)__flazsh_line}"
    done
    print -r -- "builtin unalias -m '*' 2>/dev/null || :"
    print -r -- "builtin unalias -s -m '*' 2>/dev/null || :"
    builtin alias -L
    builtin alias -L -g
    builtin alias -L -s
    print -r -- 'builtin zstyle -d'
    builtin zstyle -L
    builtin zle -l -L
    for __flazsh_map in $__flazsh_original_maps; do
      builtin bindkey -M "$__flazsh_map" >/dev/null 2>&1 || print -r -- "builtin bindkey -D ${(qqq)__flazsh_map}"
    done
    # Detach every mutable name before restoring bindings. Recreating a map
    # after linking main to it silently breaks the shared keymap identity.
    for __flazsh_map in ${(f)"$(builtin bindkey -l)"}; do
      case $__flazsh_map in .safe|listscroll|menuselect) continue ;; esac
      print -r -- "bindkey -N ${(qqq)__flazsh_map}"
    done
    for __flazsh_map in ${(f)"$(builtin bindkey -l)"}; do
      [[ $__flazsh_map == .safe ]] && continue
      builtin bindkey -M "$__flazsh_map" -L
    done
    # Native -l -L interleaves creations and links in name order. Only publish
    # links here, after all creations and bindings, so later widget updates
    # through viins/emacs also reach main and any custom aliases.
    for __flazsh_line in ${(f)"$(builtin bindkey -l -L)"}; do
      case $__flazsh_line in 'bindkey -A '*) print -r -- "$__flazsh_line" ;; esac
    done
  } > "$__flazsh_out/state.zsh" || return 1
  {
    for __flazsh_name in ${(ok)__flazsh_saved_options}; do
      # Invocation/security/job-control identity belongs to the loading shell.
      case $__flazsh_name in
        aliases|interactive|login|privileged|restricted|shinstdin|singlecommand|zle|monitor|rcs|globalrcs) continue ;;
        # Function-scope controls: captured from inside a function they would make the
        # loader's own scope revert every option set by this file when it returns.
        localoptions|localtraps|localloops|localpatterns) continue ;;
      esac
      if [[ $__flazsh_saved_options[$__flazsh_name] == on ]]; then
        print -r -- "builtin setopt ${(qqq)__flazsh_name}"
      else
        print -r -- "builtin unsetopt ${(qqq)__flazsh_name}"
      fi
    done
    if [[ $__flazsh_saved_options[aliases] == on ]]; then
      print -r -- 'builtin setopt aliases'
    else
      print -r -- 'builtin unsetopt aliases'
    fi
  } > "$__flazsh_out/options.zsh"
  print -r -- "$ZSH_VERSION" > "$__flazsh_out/zsh-version"
  print -r -- "$$" > "$__flazsh_out/capture-pid"
}
# This shell is interactive: a fatal error drops the whole line and reads on, so success must be on it.
__flazsh_capture "$2" && exit 0
exit 1
