#!/bin/sh
# Mounts like fusermount, but renames the folder above before the program knows that it's mounted.
for mount_path; do :; done
fusermount "$@" || exit
case "$1" in -u) ;; *)
    folder=$(dirname "$mount_path")
    mv "$folder" "$(dirname "$folder")/moved"
esac
