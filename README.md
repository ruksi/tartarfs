# 🥩 TartarFS

> The most delicious of filesystems, although a bit raw. 😋

TartarFS mounts a [tar](https://en.wikipedia.org/wiki/Tar_(computing)) file as a directory, using FUSE. With `--write`,
you can also create, edit, move and delete files in it.

## Install

You need Linux on x86-64 (tested on Ubuntu 22.04 to 26.10), [Rust](https://rustup.rs/) 1.91 or later, FUSE and a C
compiler for linking:

```bash
sudo apt install fuse3 gcc
cargo install --locked --path .
```

## Use

```bash
# mounts it until you press Ctrl+C or run `fusermount -u out`
tartarfs files.tar out

# also allows changes, and creates the tar file if it doesn't exist
tartarfs --write files.tar out

# mounts it while a program runs, and exits with the program's exit code
tartarfs --write files.tar out -- python train.py

# also lets other users open the files, like programs in Docker containers
tartarfs --allow-other files.tar out -- docker run --rm -v "$PWD/out:/data" my-image
```

- Unpack a compressed tar file first, like with `gunzip --keep files.tar.gz`. TartarFS shows the command for `.gz`,
  `.xz`, `.bz2` and `.zst`.
- Ubuntu 26.04 and later only allow mounting inside your home directory, `/mnt`, `/media`, `/tmp` or `/run/user`.
- With `--allow-other`, everyone who can get to `out` can read all files, and change them with `--write`. Root has to
  allow this option once, and TartarFS shows the command for that.
- If the process is killed or crashes, `fusermount -uz out` removes the broken mount that it leaves behind.

## Download and Upload

One tar file transfers faster than many small files. Compress it only for the transfer:

```bash
# unpacks it while it downloads, for programs that only read files
curl -fL https://example.com/files.tar.zst | unzstd | tartarfs - out -- python train.py

# keeps it to save changes to, and only mounts it if the download worked
curl -fL https://example.com/files.tar.zst | unzstd > files.tar &&
  tartarfs --write files.tar out -- python train.py

# makes files.tar.zst to upload
zstd -T0 files.tar
```

Compressing helps with text, code and CSV files, but hardly with images, videos or anything that's already compressed.
Unmount before you compress or upload the tar file, as it can be incomplete until then.

## Mount Several Tar Files

```bash
# mounts them at data/alpha, data/b and ~/gamma
tartarfs --into data alpha.tar beta.tar=b gamma.tar=$HOME/gamma

# mounts only the folder alpha-1.0 from alpha.tar at data/alpha
tartarfs --into data alpha.tar/alpha-1.0=alpha

# leaves out the top folder of each tar file that has everything in one
tartarfs --into data --skip-root *.tar
```

Ctrl+C unmounts all of them, and unmounting one leaves the others.

## Before You Change Files

- There is no undo. What you delete or replace is erased from the tar file.
- After unmounting, wait for the process to exit, as it saves the last changes before that.
- If the process is killed, you can lose the last few seconds of changes, or about 30 seconds for files that are still
  open, and more if they are over 64 MB. The tar file stays readable, and has everything that was synced with `fsync`.
- If the disk gets full, free some space before unmounting. Otherwise the last changes can be lost, and the process says
  so and exits with 1.
- You can mount a tar file in several places at once, but not while one of them has `--write`. To have the files in
  another place then, link to the directory that it's mounted at, like with `ln -s "$PWD/out" elsewhere`.
- The tar file can be on a network drive (NFS or SMB), where the same goes for mounts on other computers. TartarFS can't
  notice a mount on the server itself, or one over NFS if the other uses SMB, so changes get lost if you mount it in two
  such places with `--write` in one of them.

[DETAILS.md](DETAILS.md) has more on saving changes, disk space, permissions, several tar files and network drives.
