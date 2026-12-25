#!/bin/sh
# Mounts like fusermount, but unmounts before the program can talk to the kernel.
for mount_path; do :; done
fusermount "$@" && fusermount -uz "$mount_path"
