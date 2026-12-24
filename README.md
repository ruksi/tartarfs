# 🥩 TartarFS

> The most delicious of filesystems, although a bit raw. 😋

TartarFS is a simple FUSE filesystem that allows you to navigate [tar](https://en.wikipedia.org/wiki/Tar_(computing))
file's contents as if it were a directory. With `--write`, you can also create, edit, move and delete files in it.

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

Changing files:

```bash
# creates the tar file if it doesn't exist
cargo run -- --write $PWD/files.tar $PWD/out
```

You can then create, edit, move, link and delete files as in any other directory, also the ones that the tar file
already had. Changes are saved to the tar file as you go.

- There is no undo. What you delete or replace is erased from the tar file.
- After unmounting, wait for the process to exit, as it saves the last changes before that.
- If the process is killed, you can lose changes from the last few seconds and changes to files that were still open.
  The tar file stays readable, and everything that a program has synced with `fsync` is there.
- Editing any part of a file saves the whole file again and leaves a gap where it was. Gaps take no disk space on most
  filesystems, but they count in the size of the tar file, and copying or uploading it can fill them with zeros.
  Files that change all the time, like databases, work but are slow and make the tar file grow a lot.
- Extended attributes that the tar file has for a file, like ACLs, are lost when you change the file.
- Pipes and devices can't be added.
