#!/bin/sh
# Mounts like fusermount, but refuses what it does unless /etc/fuse.conf allows it.
case "$*" in *allow_other*)
    echo "fusermount3: option allow_other only allowed if 'user_allow_other' is set in /etc/fuse.conf" >&2
    exit 1
esac
exec fusermount "$@"
