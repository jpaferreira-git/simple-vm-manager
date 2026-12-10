#!/bin/bash
# Simple VM Manager's Helper VM: brings itself up to date when the app asks (its Update button).
#
# svm-helper-update.service runs it, as root, once the helper leaves the version to install in
# /var/lib/svm-helper/update.request (the helper itself runs unprivileged and can't install
# anything). It fetches that version's setup.sh from GitHub and runs it without questions, as
# 'sudo bash setup.sh' would, and leaves how it went in update.json for the helper to tell the app.
#
# Free software under the MIT license, given as it is, with no warranty.

set -uo pipefail
REPO=jpaferreira-git/simple-vm-manager
REQ=/var/lib/svm-helper/update.request
# The helper's folder is the helper's to write, so root reads nothing there in place and writes
# nothing there: it first moves the request into a folder of its own (a move takes a link itself,
# never what it points at) and leaves its answer there too, for the helper to read.
OWN=/var/lib/svm-helper-update
OUT=$OWN/update.json
LOG=/var/log/svm-helper-update.log
ref=""

said() {  # said ok|failed "why"
  printf '{"ref": "%s", "at": %s, "ok": %s, "error": "%s"}\n' "$ref" "$(date +%s)" "$([[ $1 == ok ]] && echo true || echo false)" "$2" >"$OUT.new"
  chgrp svm-helper "$OUT.new" 2>/dev/null
  chmod 0640 "$OUT.new"
  mv -fT "$OUT.new" "$OUT"
}

[[ -e $REQ || -L $REQ ]] || exit 0
if [[ -L $OWN ]] || ! install -d -m 0750 -o root -g svm-helper "$OWN"; then
  echo "--- $(date '+%F %T') $OWN isn't a folder of root's: no update" >>"$LOG"
  exit 1
fi
rm -rf -- "$OWN/request"
if ! mv -fT -- "$REQ" "$OWN/request"; then
  said failed "couldn't take the request"
  exit 1
fi
# a plain file of its own (not a link, not another name of a file), a line long
if [[ -L $OWN/request || ! -f $OWN/request || $(stat -c '%h' "$OWN/request") != 1 || $(stat -c '%s' "$OWN/request") -gt 64 ]]; then
  rm -rf -- "$OWN/request"
  said failed "the request wasn't a plain file"
  exit 1
fi
asked=$(head -c 64 -- "$OWN/request" | tr -d '[:space:]')
rm -rf -- "$OWN/request"

# only a released version: a tag, never a branch that moves
if ! [[ $asked =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  said failed "not a released version"
  exit 1
fi
ref=$asked
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
echo "--- $(date '+%F %T') updating to $ref" >>"$LOG"
if ! curl -fsSL "https://raw.githubusercontent.com/$REPO/$ref/helper-vm/setup.sh" -o "$tmp/setup.sh" 2>>"$LOG"; then
  said failed "couldn't fetch its setup for $ref from GitHub"
  exit 1
fi
if SVM_HELPER_REF="$ref" SVM_HELPER_NO_QUESTIONS=1 bash "$tmp/setup.sh" </dev/null >>"$LOG" 2>&1; then
  said ok ""
else
  said failed "its setup stopped: see $LOG on the Helper VM"
  exit 1
fi
