# 🥩 TartarFS

> The most delicious of filesystems, although a bit raw. 😋

TartarFS is a simple FUSE filesystem that allows you to navigate [tar](https://en.wikipedia.org/wiki/Tar_(computing))
file's contents as if it were a directory. With `--write`, you can also create, edit, move and delete files in it.

Requirements:

- Linux on x86-64. It's tested on Ubuntu 22.04 to 26.10.
- A recent version of [Rust](https://rustup.rs/), as you build it yourself.
- FUSE, and a C compiler that Rust uses for linking:

```bash
sudo apt install fuse3 gcc
```

Install it from this directory, which adds the program `tartarfs`:

```bash
cargo install --locked --path .
```

The tar file can't be compressed. These turn a compressed one into `files.tar` without unpacking the files in it:

```bash
gunzip --keep files.tar.gz
unxz --keep files.tar.xz
bunzip2 --keep files.tar.bz2
unzstd --keep files.tar.zst
```

Ubuntu 26.04 and later only allow mounting inside your home directory, `/mnt`, `/media`, `/tmp` or `/run/user`.

Usage:

```bash
tartarfs files.tar out

# the tar file will be mounted until the process receives an interrupt signal like Ctrl+C

# manually unmounting the mount point also kills the process:
fusermount -u out
# or
fusermount3 -u out
# or
umount out
```

If the process is killed with `kill -9` or crashes, it leaves a broken mount behind. `fusermount -uz out` removes it.

To see what it does, run it with `RUST_LOG=info`.

Running a program while the tar file is mounted:

```bash
# unmounts it when the program ends
tartarfs files.tar out -- python train.py

# also saves what the program changed
tartarfs --write files.tar out -- python train.py
```

Everything is saved once that returns. The exit code is that of the program, or 1 if only saving failed. Ctrl+C goes to
the program, which decides what to do with it. If it leaves something running in the background, what that writes later
isn't saved to the tar file.

Mounting several tar files:

```bash
# mounts them at data/alpha, data/beta and data/gamma
tartarfs --into data alpha.tar beta.tar gamma.tar

# mounts them at data/alpha, data/b and /mnt/gamma
tartarfs --into data alpha.tar beta.tar=b gamma.tar=/mnt/gamma

# mounts only the folder alpha-1.0 from alpha.tar at data/alpha
tartarfs --into data alpha.tar/alpha-1.0=alpha

# mounts what's in the top folder of each tar file, or everything if it doesn't have just one folder
tartarfs --into data --skip-root *.tar
```

After `=`, write `$HOME` instead of `~`, which the shell wouldn't replace there.

Without a name, a folder keeps the one that it has in the tar file. With a single tar file, `alpha.tar/alpha-1.0 out`
works too.

They are mounted by one process. Ctrl+C unmounts all of them, and unmounting one leaves the others. If one of them can't
be read, none are mounted.

With `--write`, you can change files in all of them, but list each tar file only once.

Changing files:

```bash
# creates the tar file if it doesn't exist
tartarfs --write files.tar out
```

You can then create, edit, move, link and delete files as in any other directory, also the ones that the tar file
already had. Changes are saved to the tar file as you go.

- There is no undo. What you delete or replace is erased from the tar file.
- After unmounting, wait for the process to exit, as it saves the last changes before that. It says so if that takes
  longer than a second.
- If the process is killed, you can lose changes from the last few seconds, or from about the last 30 seconds for files
  that were still open. The tar files stay readable, and everything that a program has synced with `fsync` is there.
- If another program fills the disk, or you reach a quota, the changes from the last few seconds can wait in memory.
  Free some space before unmounting to save them. Otherwise they are lost, and the process says so and exits with 1.

The tar file can be on a network drive (NFS or SMB), which is usually a lot faster than having many small files there.
While it's mounted with `--write`, other mounts of it are refused, also on other computers. That doesn't work between
the server itself and other computers, or between NFS and SMB. Don't mount it in two such places if one of them has
`--write`, as changes get lost.

[DETAILS.md](DETAILS.md) has more on saving changes, disk space, permissions, network drives and extracting with
`cpio` or 7-Zip.
