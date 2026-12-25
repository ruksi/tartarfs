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
- If the process is killed, you can lose changes from the last few seconds and changes to files that were still open.
  If the disk can't keep up, that can be up to 512 MB of changes, which also take up memory until they are saved. Several
  tar files that are mounted together share those 512 MB. The tar files stay readable, and everything that a program has
  synced with `fsync` is there. They can have unused space after their end until the next time you change something.
- When only about 4 MB are left on the disk, programs get an error, as in any other directory on a full disk. What they
  wrote before that is saved. Changes can take longer when it's nearly full.
- If another program fills the disk, or you reach a quota, the changes from the last few seconds can wait in memory.
  Free some space before unmounting to save them. Otherwise they are lost, and the process says so and exits with 1.
- Files of up to 1 MB are saved whole when you edit them. Of larger files, only the parts that change are saved, unless
  that's most of the file. If the process is killed during that, what wasn't synced can be a mix of the old and the new.
- Erasing something leaves a gap in the tar file, which later changes fill. Gaps take no disk space on most filesystems,
  but copying or uploading the tar file can fill them with zeros.
- Unmounting removes the gaps when that's quick, like in tar files of up to 4 MB, or when they are at least a quarter
  of the tar file, which can take a while.
- A deleted file of over 64 MB stays in the tar file until every program has closed it.
- Extended attributes in the tar file, like ACLs, are kept, but you can't see or change them in the directory.
- Times stay exact when you mount the tar file again, except those of pipes and devices. Other programs that read or
  extract the tar file only see whole seconds of what you add or change.
- Permissions apply as if you owned everything, like after extracting the tar file, so you can also change the
  permissions of files that belong to somebody else. Without `--write`, you can read everything.
- If you remove the permission to enter a folder, programs can still open what was already used in it until you unmount.
- You can add pipes but not sockets, which tar files can't have. Adding devices needs root, as in any other directory.
- Devices can't be opened in the directory, not even by root. They work once you extract them from the tar file.

The tar file can be on a network drive (NFS or SMB), which is usually a lot faster than having many small files there:

- While it's mounted with `--write`, other mounts of it are refused, also on other computers. That doesn't work between
  the server itself and other computers, or between NFS and SMB. Don't mount it in two such places if one of them has
  `--write`, as changes get lost.
- On SMB, other computers can't read or copy the tar file while it's mounted with `--write`.
- Gaps take disk space on NFS versions before 4.2.
- NFS is the safer choice. If an SMB server doesn't answer for 3 minutes, programs that are saving something can hang
  for good, which is a bug of Linux (seen with version 6.8).
