wf() {
  emulate -L zsh
  local is_changing_dir=0 arg out
  if [[ $1 == open || $1 == close ]]; then
    is_changing_dir=1
  elif [[ $1 == new ]]; then
    for arg in "${@:2}"; do
      [[ $arg == -o || $arg == --open ]] && is_changing_dir=1
    done
  fi
  if (( ! is_changing_dir )); then
    command wf "$@"
    return
  fi
  out=$(command wf "$@") || return
  if [[ -n $out && -d $out ]]; then
    builtin cd -- "$out"
  elif [[ -n $out ]]; then
    print -r -- "$out"
  fi
}
