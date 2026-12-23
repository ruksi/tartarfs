# 🥩 TartarFS

> The most delicious of filesystems, although a bit raw. 😋

TartarFS is a simple FUSE filesystem that allows you to navigate [tar](https://en.wikipedia.org/wiki/Tar_(computing))
file's contents as if it were a directory. You can also add files to it with `--write`.

Dependencies:

```bash
sudo apt install fuse3
```

Ubuntu 26.04 and later only allow mounting inside your home directory, `/mnt`, `/media`, `/tmp` or `/run/user`.

Usage:

```bash
RUST_LOG=info cargo run $PWD/files.tar $PWD/out

# the tar file will be mounted until the process receives an interrupt signal like Ctrl+C

# manually unmounting the mount point also kills the process:
fusermount -u out
# or
fusermount3 -u out
# or
umount out
```

Adding files:

```bash
# creates the tar file if it doesn't exist
cargo run -- --write $PWD/files.tar $PWD/out
```

What you add is saved to the tar file as you go, and you can change, rename and delete it until you unmount.
What the tar file already had when it was mounted can't be changed.

- After unmounting, wait for the process to exit, as it saves the last files before that.
- If the process is killed, you can lose files from the last few seconds and files that were still open.
  The tar file stays readable, and everything that a program has synced with `fsync` is there.
- Rewriting or deleting something erases the old content, but can leave a gap of the same size in the tar file.
- Hard links, pipes and devices can't be added.
