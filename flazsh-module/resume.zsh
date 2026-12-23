# Resume offer: after an interactive agent exits it prints how to resume its session, each in its
# own words ("Resume this session with:", "To continue this session, run:", "To resume this
# session: …"). On an empty line, Ctrl-Space reads the pane's scrollback (FlashTTY or tmux; zsh never
# sees a program's output) and fills in the last such command printed after the previous command.
typeset -g _FLAZSH_RESUME_LAST=''
_flazsh_resume_preexec() { _FLAZSH_RESUME_LAST=$1 }
add-zsh-hook preexec _flazsh_resume_preexec

# The pane's last rows on stdout; fails outside a multiplexer that can capture them.
_flazsh_resume_capture() {
  if [[ -n ${FLASHTTY_PANE-} ]] && (( $+commands[fty] )); then
    fty capture-pane -p -t "$FLASHTTY_PANE" -S -200 2>/dev/null
  elif [[ -n ${TMUX_PANE-} ]] && (( $+commands[tmux] )); then
    tmux capture-pane -p -t "$TMUX_PANE" -S -200 2>/dev/null
  else
    return 1
  fi
}

# _flazsh_resume_find COMMAND WIDTH < rows: print the resume command for COMMAND's program.
# A row exactly WIDTH wide wrapped, so it is also read joined with the next one (agents print their
# exit text with bare line feeds, so a wrapped id lands on the next row). Only text after COMMAND's
# own echo counts, so an earlier session's line is never offered for a later run.
_flazsh_resume_find() {
  emulate -L zsh
  setopt extended_glob
  local command=$1 line candidate rest word before program
  local -i width=$2 i j
  local -a rows lines programs segment
  local -A typed
  # Every program the line ran (`cd x && neoclaude …`, `openclaude …; printf …`): the command
  # word of each simple command, past assignments and precommand modifiers, and that simple
  # command's words, which the offer keeps (model, name, settings: claude prints none of them).
  local -i head=1
  for word in ${(z)command} \;; do
    if [[ $word == (\;|\&\&|\|\||\||\&|\|\&|\(|\)|\{|\}) ]]; then
      (( $#segment && $#programs )) && [[ -z ${typed[$programs[-1]]} ]] && typed[$programs[-1]]=${(pj:\0:)segment}
      head=1
      segment=()
      continue
    fi
    segment+=( $word )
    if (( head )) && [[ $word != ([A-Za-z_][A-Za-z0-9_]#=*|command|exec|nocorrect|noglob|builtin|time) ]]; then
      head=0
      programs+=( ${word:t} )
    fi
  done
  (( $#programs )) || return 1
  rows=( "${(@f)$(< /dev/stdin)}" )
  # Each row as printed, then joined with its wrapped continuation rows. A full row followed by
  # one that starts like the rest of a word wrapped; a prompt or an indented line did not.
  for (( i = 1; i <= $#rows; i++ )); do
    lines+=( "$rows[i]" )
    line=$rows[i]
    j=i
    while (( ${#rows[j]} >= width && j < $#rows )) && [[ ${rows[j+1]%%[[:space:]]*} == [[:alnum:]._=-]## ]]; do
      line+=$rows[j+1]
      (( j++ ))
    done
    (( j == i )) || lines+=( "$line" )
  done
  # Start after the command's own echo: the command behind a prompt. A label ending in ':' is
  # an agent's exit text quoting a similar command, and blank text before it is output too.
  for (( i = $#lines; i >= 1; i-- )); do
    [[ $lines[i] == *"$command"* ]] || continue
    before=${lines[i]%%"$command"*}
    [[ $before == *[^[:space:]]* && $before != *:[[:space:]]# ]] || continue
    lines=( "${(@)lines[i+1,-1]}" )
    break
  done
  for (( i = $#lines; i >= 1; i-- )); do
    line=${lines[i]##[[:space:]]#}
    for candidate in "$line" "${${line#*: }##[[:space:]]#}"; do
      word=${${(z)candidate}[1]:t}
      rest=${candidate#*[[:space:]]}
      [[ -n $word && $rest != $candidate ]] || continue
      [[ " $rest" == (#b)*[[:space:]](--resume|resume|--session|--conversation|-r)(=|[[:space:]]##)([[:alnum:]][[:alnum:]._-](#c5,))(|[[:space:]]*) ]] || continue
      local flag=$match[1] sep=${${match[2]:#=}:+ } id=$match[3]
      [[ $match[2] == = ]] && sep==
      # The program itself, or the tool a wrapper runs (neoclaude prints claude's line).
      for program in $programs; do
        [[ $word == $program || $program == *?$word ]] || continue
        _flazsh_resume_rebuild $flag $sep $id "${(@0)typed[$program]}"
        return 0
      done
    done
  done
  return 1
}

# _flazsh_resume_rebuild FLAG SEP ID WORDS…: the command as typed, resuming session ID. Its own
# resume flag is replaced; redirections and prompts (quoted text with a space that is no flag's
# value) are dropped, so the old prompt is not sent again.
_flazsh_resume_rebuild() {
  emulate -L zsh
  setopt extended_glob
  local flag=$1 sep=$2 id=$3 w previous=
  shift 3
  local -a out
  local -i skip=0
  for w; do
    if (( skip )); then
      skip=0
    elif [[ $w == $flag || $w == ([0-9]#|\&)(\<|\>|\>\>|\>\&|\<\&|\>\||\<\<\<|\&\>|\&\>\>) ]]; then
      skip=1
    elif [[ $w == $flag=* || $w == ([0-9]#|\&)(\<|\>|\>\>|\>\&|\&\>)?* ]]; then
      :
    elif [[ $w == (\'*\'|\"*\") && $w == *[[:space:]]* && $previous != -[^=]# ]]; then
      :
    else
      out+=( "$w" )
    fi
    previous=$w
  done
  print -r -- "${(j: :)out} $flag$sep$id"
}

# Puts the offer in the buffer; fails when there is none, so the caller keeps its own behaviour.
_flazsh_resume_offer() {
  [[ -z $BUFFER && -n $_FLAZSH_RESUME_LAST ]] || return 1
  local offer
  offer=$(_flazsh_resume_capture | _flazsh_resume_find "$_FLAZSH_RESUME_LAST" ${COLUMNS:-80}) || return 1
  BUFFER=$offer
  CURSOR=${#BUFFER}
  return 0
}
