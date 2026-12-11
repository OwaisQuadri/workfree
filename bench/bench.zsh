#!/bin/zsh
set -euo pipefail
zmodload zsh/datetime
usage='usage: PATH="$PWD/target/release:$PATH" bench/bench.zsh [--runs N] [--files N] [--target-mb N] [--keep]'

runs=5 files=20000 target_mb=1024 is_keeping=0
while (( $# )); do
  case $1 in
    --runs) runs=$2; shift 2 ;;
    --files) files=$2; shift 2 ;;
    --target-mb) target_mb=$2; shift 2 ;;
    --keep) is_keeping=1; shift ;;
    *) print -u2 -r -- $usage; exit 2 ;;
  esac
done

root=${0:A:h:h}
cargo build --release --quiet --manifest-path $root/Cargo.toml
if [[ ${commands[wf]:-} != $root/target/release/wf ]]; then
  print -u2 -r -- "wf-bench: wf must resolve to $root/target/release/wf, not ${commands[wf]:-nothing}"
  print -u2 -r -- $usage
  exit 2
fi

tmp=$(mktemp -d ${TMPDIR:-/tmp}/wf-bench.XXXXXX)
tmp=${tmp:A}
cleanup() {
  if (( is_keeping )); then print -u2 "kept $tmp"; return; fi
  chmod -R u+rwx $tmp
  rm -rf $tmp
}
trap cleanup EXIT
trap 'exit 130' INT TERM

export HOME=$tmp/home
mkdir -p $HOME
cache=$HOME/Library/Caches/workfree/WorktreeStorageCacheEntries.json

free_kb() {
  sync
  df -k $tmp | awk 'NR == 2 { print $4 }'
}

require_free() {
  local need_kb=$1 free=$(free_kb)
  if (( free - need_kb < 10 * 1048576 )); then
    print -u2 "wf-bench: aborting, $(( free / 1048576 )) GB free and this case needs $(( need_kb / 1048576 )) GB, which would leave under 10 GB"
    exit 1
  fi
}

repo=$tmp/repo
wts=$tmp/repo.worktrees
require_free $(( target_mb * 1024 + files ))
print -u2 "creating $repo: $files tracked files, ${target_mb} MB target/, $(( files / 2 )) node_modules/ files"
mkdir -p $repo
cd $repo
git init -q -b main
git config user.name bench
git config user.email bench@example.com
print -l target/ node_modules/ > .gitignore
mkdir -p src/a{0..19}/b{0..9}
for i in {1..$files}; do
  print -r -- "file $i" > src/a$(( i % 20 ))/b$(( i / 20 % 10 ))/f$i.txt
done
mkdir -p target/release/deps node_modules/pkg{0..999}
head -c $(( target_mb * 1048576 )) /dev/urandom | split -a 4 -b 512k - target/release/deps/blob.
for i in {1..$(( files / 2 ))}; do
  print -r -- "module.exports = $i" > node_modules/pkg$(( i % 1000 ))/f$i.js
done
git add -A
git commit -q -m init

run_step() {
  case $1 in
    add_git) git worktree add -q -b ${2:t} $2 ;;
    add_copy) git worktree add -q -b ${2:t} $2 && cp -R target node_modules $2/ ;;
    add_wf) wf new ${2:t} ;;
    list) wf list ;;
  esac
}

integer elapsed_us
typeset -a samples
time_once() {
  local start=$EPOCHREALTIME
  run_step "$@" > /dev/null
  (( elapsed_us = (EPOCHREALTIME - start) * 1000000 ))
  samples+=$elapsed_us
}

median() {
  local -a sorted=(${(on)@})
  print ${sorted[(${#sorted} + 1) / 2]}
}

row() {
  local label=$1 disk=${2:-} du=${3:-}
  local -a sorted=(${(on)samples})
  printf "%-34s %9.1f %9.1f %9.1f %11s %11s\n" $label \
    $(( sorted[1] / 1000.0 )) $(( $(median $samples) / 1000.0 )) $(( sorted[-1] / 1000.0 )) $disk $du
  samples=()
}

bench_new() {
  local label=$1 step=$2 target before
  local -a disk du
  for i in {1..$runs}; do
    target=$wts/$step-$i
    before=$(free_kb)
    time_once $step $target
    disk+=$(( before - $(free_kb) ))
    du+=$(du -sk $target | cut -f1)
    chmod -R u+rwx $target
    git worktree remove --force $target
    git branch -q -D ${target:t}
  done
  row $label "$(( $(median $disk) / 1024 )) MB" "$(( $(median $du) / 1024 )) MB"
}

print "repo: $(git ls-files | wc -l | tr -d ' ') tracked files, target/ $(du -sh target | cut -f1), node_modules/ $(du -sh node_modules | cut -f1); $runs runs each"
print
printf "%-34s %9s %9s %9s %11s %11s\n" case "min ms" "median ms" "max ms" "df delta" "du"
require_free 0
bench_new "git worktree add" add_git
require_free $(du -sk target node_modules | awk '{ sum += $1 } END { print sum }')
bench_new "git worktree add + cp -R ignored" add_copy
require_free 0
bench_new "wf new" add_wf
require_free 0

worktree_count=1
for count in 1 4 8; do
  while (( worktree_count < count )); do
    wf new list-$worktree_count > /dev/null
    (( worktree_count += 1 ))
  done
  for i in {1..$runs}; do
    rm -f $cache
    time_once list
  done
  row "wf list cold, $count worktrees"
done

wf list > /dev/null
for i in {1..$runs}; do
  time_once list
done
row "wf list warm, 8 worktrees"

for i in {1..$runs}; do
  print -r -- "edit $i" >> $wts/list-1/src/a0/b0/f200.txt
  time_once list
done
row "wf list after 1 edit, 8 worktrees"
