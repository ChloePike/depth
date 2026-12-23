#!/bin/bash
# What CI has to build for the files changed since $1, as "app=" and "firmware=" lines; no such commit = everything.
files=$(git diff --name-only "$1" HEAD 2>/dev/null) || files=$(git ls-files)
touched() { if grep -qE "$1" <<< "$files"; then echo true; else echo false; fi; }
# hardware/ counts for the app too: a test in ui/src/hotkeys.rs reads the firmware's depth.h
echo "app=$(touched '^(src|ui|proto|examples|assets|hardware/keyboard/qmk|\.cargo|\.github/workflows)/|^Cargo\.|^scripts/(bundle|ci-changes)\.sh$')"
echo "firmware=$(touched '^hardware/keyboard/qmk/|^\.github/workflows/|^scripts/ci-changes\.sh$')"
