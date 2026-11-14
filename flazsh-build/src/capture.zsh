# Executed only by the compiler in a disposable interactive zsh process.
# The input is trusted executable code, not sandboxed data.
builtin zmodload zsh/zle || exit 1
typeset -ga __flazsh_original_maps=( ${(f)"$(builtin bindkey -l)"} )
typeset -ga __flazsh_baseline
typeset -gA __flazsh_before __flazsh_original_options
# Special parameters that are user configuration: a changed one is replayed.
typeset -ga __flazsh_special_config=(path cdpath PROMPT PS2 PS3 PS4 RPROMPT RPS2 SPROMPT HISTCHARS WORDCHARS
  HISTFILE HISTSIZE SAVEHIST KEYTIMEOUT REPORTTIME TIMEFMT LISTMAX DIRSTACKSIZE PROMPT_EOL_MARK
  ZLE_RPROMPT_INDENT ZLE_REMOVE_SUFFIX_CHARS ZLE_SPACE_SUFFIX_CHARS fignore TMPPREFIX PERIOD TMOUT
  FUNCNEST LANG histchars LISTPROMPT MAILCHECK NULLCMD READNULLCMD IFS psvar mailpath manpath module_path)
# Replayed even when unchanged from the build's inherited environment: /etc/zshrc (macOS)
# runs between the environment and the user's rc at runtime and resets these.
typeset -ga __flazsh_special_pinned=(HISTFILE HISTSIZE SAVEHIST KEYTIMEOUT REPORTTIME TIMEFMT LISTMAX DIRSTACKSIZE
  PROMPT_EOL_MARK ZLE_RPROMPT_INDENT ZLE_REMOVE_SUFFIX_CHARS ZLE_SPACE_SUFFIX_CHARS fignore TMPPREFIX PERIOD TMOUT)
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
  epochtime PROMPT2 PROMPT3 PROMPT4)
# Inspecting tied defaults (for example watch) materializes companion globals
# such as LOGCHECK. The second pass includes those native defaults as well.
repeat 2; do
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
builtin source "$1" || exit 1
__flazsh_original_options=( "${(@kv)options}" )
builtin unsetopt aliases
(( $+functions[__flazsh_capture] )) && { print -u2 'reserved function __flazsh_capture exists'; exit 1; }
function __flazsh_capture {
  # Save options before emulate changes this function's execution environment.
  local -A __flazsh_saved_options=( "${(@kv)__flazsh_original_options}" )
  emulate -L zsh
  setopt noaliases extendedglob
  local -a __flazsh_features __flazsh_enabled
  local __flazsh_out=$1 __flazsh_name __flazsh_body __flazsh_map __flazsh_line __flazsh_flags __flazsh_dir __flazsh_file __flazsh_stub
  local -a __flazsh_stable=( ${FLAZSH_BUILD_GLOBALS[@]} )
  local -a __flazsh_runtime=( ${FLAZSH_BUILD_RUNTIME_GLOBALS[@]} )
  local -i __flazsh_invalid=0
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
    (( ${__flazsh_runtime[(Ie)$__flazsh_name]} )) && continue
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
  for __flazsh_name in $__flazsh_stable; do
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
      zsh/complete|zsh/compctl|zsh/complist|zsh/computil|zsh/datetime|zsh/files|zsh/mathfunc|zsh/net/socket|zsh/parameter|zsh/param/private|zsh/regex|zsh/sched|zsh/stat|zsh/system|zsh/termcap|zsh/terminfo|zsh/watch|zsh/zle|zsh/zleparameter|zsh/zpty|zsh/zselect|zsh/zutil)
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
    builtin typeset -p "$__flazsh_name" >> "$__flazsh_out/globals.zsh" || return 1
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
      builtin functions "$__flazsh_name" >> "$__flazsh_out/deferred.zsh"
      __flazsh_deferred+=( "$__flazsh_name" )
    else
      builtin functions "$__flazsh_name" >> "$__flazsh_out/functions.zsh"
      __flazsh_compiled+=( "$__flazsh_name" )
    fi
  done
  if (( ! $#__flazsh_compiled )); then
    print -r -- '__flazsh_empty_digest() { :; }' >> "$__flazsh_out/functions.zsh"
    __flazsh_compiled=(__flazsh_empty_digest)
  fi
  print -rl -- $__flazsh_compiled > "$__flazsh_out/functions.names"
  {
    print -r -- '# Generated shell configuration; arbitrary parameters are not captured.'
    builtin typeset -p fpath
    # User-defined arithmetic functions have a separate native registry; their
    # shell bodies alone do not register expressions such as autocomplete max().
    for __flazsh_line in ${(f)"$(builtin functions -M)"}; do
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
__flazsh_capture "$2" || exit 1
exit 0
