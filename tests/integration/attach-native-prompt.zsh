# Dedicated test shell only. Loading the module never changes home configuration.
if zmodload -e flazsh; then
  print -u2 -- 'native prompt test requires a shell without flazsh already loaded'
  return 1
fi
typeset -g _FLAZSH_TEST_OLD_PROMPT=$PROMPT _FLAZSH_TEST_OLD_RPROMPT=$RPROMPT
typeset -g _FLAZSH_TEST_OLD_SUBST=$options[promptsubst]
typeset -g _FLAZSH_TEST_OLD_SOCKET=${FLAZSH_SOCKET-}
typeset -gi _FLAZSH_TEST_HAD_SOCKET=${+FLAZSH_SOCKET}
typeset -ga _FLAZSH_TEST_OLD_PRECMD=("${precmd_functions[@]}")
typeset -ga _FLAZSH_TEST_OLD_MODULE_PATH=("${module_path[@]}")
typeset -ga _FLAZSH_TEST_OLD_SUGGEST_IGNORE=("${ZSH_AUTOSUGGEST_IGNORE_WIDGETS[@]}")
typeset -ga _FLAZSH_TEST_OLD_PULSE_BINDINGS=()
for _flazsh_test_map in emacs viins vicmd; do
  _FLAZSH_TEST_OLD_PULSE_BINDINGS+=("$(bindkey -M $_flazsh_test_map '^X^P')")
done
FLAZSH_SOCKET=${1:?socket path}
module_path=("${2:?module directory}" $module_path)
zmodload flazsh || return 1
setopt promptsubst
PROMPT='${_FLAZSH_PROMPT:-%~ %# }'
RPROMPT='${_FLAZSH_RPROMPT}'
typeset -gi _FLAZSH_PROMPT_ACTIVE=1
_flazsh_test_precmd() { flazsh prompt "$?" }
precmd_functions=( ${precmd_functions:#_zsh_prompt_rs_precmd} _flazsh_test_precmd )
_flazsh_test_pulse() { flazsh prompt 17 }
zle -N _flazsh_test_pulse
ZSH_AUTOSUGGEST_IGNORE_WIDGETS+=(_flazsh_test_pulse _flazsh_fd)
for _flazsh_test_map in emacs viins vicmd; do
  bindkey -M $_flazsh_test_map '^X^P' _flazsh_test_pulse
done
unset _flazsh_test_map
_flazsh_test_native_detach() {
  _FLAZSH_PROMPT_ACTIVE=0
  precmd_functions=("${_FLAZSH_TEST_OLD_PRECMD[@]}")
  PROMPT=$_FLAZSH_TEST_OLD_PROMPT RPROMPT=$_FLAZSH_TEST_OLD_RPROMPT
  [[ $_FLAZSH_TEST_OLD_SUBST == on ]] || unsetopt promptsubst
  local -a maps=(emacs viins vicmd)
  local i
  for ((i=1;i<=3;i++)); do
    eval "bindkey -M $maps[$i] $_FLAZSH_TEST_OLD_PULSE_BINDINGS[$i]"
  done
  zle -D _flazsh_test_pulse
  zmodload -u flazsh
  module_path=("${_FLAZSH_TEST_OLD_MODULE_PATH[@]}")
  ZSH_AUTOSUGGEST_IGNORE_WIDGETS=("${_FLAZSH_TEST_OLD_SUGGEST_IGNORE[@]}")
  if (( _FLAZSH_TEST_HAD_SOCKET )); then
    FLAZSH_SOCKET=$_FLAZSH_TEST_OLD_SOCKET
  else
    unset FLAZSH_SOCKET
  fi
  unset _FLAZSH_TEST_OLD_PROMPT _FLAZSH_TEST_OLD_RPROMPT _FLAZSH_TEST_OLD_SUBST
  unset _FLAZSH_TEST_OLD_SOCKET _FLAZSH_TEST_HAD_SOCKET _FLAZSH_TEST_OLD_PRECMD
  unset _FLAZSH_TEST_OLD_PULSE_BINDINGS _FLAZSH_PROMPT_ACTIVE
  unset _FLAZSH_TEST_OLD_MODULE_PATH
  unset _FLAZSH_TEST_OLD_SUGGEST_IGNORE
  unfunction _flazsh_test_precmd _flazsh_test_pulse _flazsh_test_native_detach
}
print -r -- FLAZSH_NATIVE_PROMPT_READY
