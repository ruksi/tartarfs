# TartarFS in Detail

The [README](README.md) has what you need to know before using TartarFS. These are smaller things that can surprise you.

## Running a Program

- Ctrl+C goes to the program, which decides what to do with it. Everything is saved and unmounted once the program ends,
  also if you unmount the directory before that.
- The exit code is that of the program, or 1 if only saving failed.
- If the program leaves something running in the background, what that writes later isn't saved to the tar file. It ends
  up in the directory that the tar file was mounted at, and is hidden while something is mounted there.

## Tar Files from a Pipe

- Programs only start once the whole tar file has arrived, as it's copied to a temporary file first. That's in `/var/tmp`,
  or in `$TMPDIR` if you set it, and goes away with the process.
- If a download stops early, the tar file is refused, also if the part that arrived would be a valid one. When you mount
  a file like that, you only get a warning, as some programs write tar files without an end marker.
- To mount only a folder from it or give it another name, write `/dev/stdin` instead of `-`, like `/dev/stdin/docs` or
  `/dev/stdin=alpha`.

## Docker and Other Users

- Without `--allow-other`, only you can open the files, not even root can. Docker containers often run programs as root or
  another user.
- With it, all users can do what you can. Files that they add belong to them, like to root.
- Mount the tar file before you start a container, as one that already runs can't see it.
- If you run `fusermount -u out` while a container has the directory, the process only exits once the container has
  stopped. What the container changes until then is saved too. With Ctrl+C, everything is saved right away, and the
  container gets errors from then on.

## Several Tar Files

- One process mounts them all. If one of them can't be read, none are mounted.
- Without a name after `=`, a folder keeps the one that it has in the tar file, so `alpha.tar/docs` is mounted at
  `data/docs`. With a single tar file, `tartarfs alpha.tar/docs out` works too.
- After `=`, write `$HOME` instead of `~`, which the shell wouldn't replace there.
- With `--skip-root`, a tar file that doesn't have just one top folder is mounted as it is.
- With `--write`, you can change files in all of them, but list each tar file only once.

## Saving Changes

- When you unmount, the process says so if saving the last changes takes longer than a second.
- If the disk can't keep up, up to 512 MB of changes take up memory until they are saved, and are lost if the process is
  killed. Several tar files that are mounted together share those 512 MB.
- Only the parts of a file that change are saved, unless that's most of the file or it doesn't have space to grow where
  it is in the tar file. If the process is killed during that, what wasn't synced can be a mix of the old and the new,
  with zeros where the file got longer.
- While a file stays open, its changes are saved about every 30 seconds. That takes longer for files of over 64 MB if
  they have to be copied to another place in the tar file: until as much has changed as hasn't, or 30 seconds for every
  64 MB, like 8 minutes for 1 GB.
- If the disk fails to write changes to a file of over 1 MB before they are saved, syncing the file or a folder that it's
  in fails until you empty or replace the file. The tar file keeps the version from before, and everything else is saved.
- If the disk can't read a part of the tar file, everything else is saved. Files that need that part stay as they were,
  and files next to it that you delete can stay in the tar file. The process says so when you unmount and exits with 1.
- If nothing can be added to the tar file anymore when you unmount, `files-unsaved.tar` next to it gets the files that
  you added, edited or moved but that couldn't be saved. The process says which paths the tar file still has although
  you moved or deleted them. To get everything, extract the tar file, delete those paths and extract
  `files-unsaved.tar` over the rest. New permissions and times of files that you didn't change otherwise are lost.
- When a program syncs a small file with `fsync`, the version that it replaces is erased up to 5 seconds later, so that
  the program doesn't have to wait for that. If the process is killed before, the older versions of up to 100 files stay
  in the tar file until you mount it with `--write` again.
- Unmount before you copy or upload the tar file. A copy can be incomplete if changes are being saved meanwhile, which
  can start up to 5 seconds after the last change.
- You can move or rename the tar file while it's mounted with `--write`. If another program deletes it or puts another
  file in its place, like some sync tools do, you can't change anything from then on. `files-unsaved.tar` next to it
  then gets everything when you unmount, and the process says so and exits with 1.
- If another program writes to the tar file while it's mounted, like `cp` or `tar -r`, the directory can show damaged
  files, and you can't change anything from then on. TartarFS leaves the tar file as it is. When you unmount,
  `files-unsaved.tar` gets what you have changed since then, as above, but only what you added or edited if the other
  program has written over what the tar file had. A new modification time counts as a change too, like from `touch`.
  On network drives, only a new size does.
- If the process is killed, the tar file can have unused space after its end until the next time you change something.

## Disk Space

- If another program fills the disk, or you reach a quota, the changes from the last few seconds can wait in memory.
  They are saved if you free some space before unmounting.
- When only about 4 MB are left on the disk, programs get an error, as in any other directory on a full disk. What they
  wrote before that is saved. Changes can take longer when it's nearly full.
- Erasing something leaves a gap in the tar file, which later changes fill. Small files that a program syncs with
  `fsync` only do that when there are over 4 MB of gaps, as adding them to the end is faster. On most filesystems,
  gaps take no disk space once nothing has been saved for a moment, but copying or uploading the tar file can fill them
  with zeros.
- Unmounting fills gaps by moving up to 4 MB of the last files in the tar file, which is quick. If at least a quarter
  of the tar file is gaps, it moves more, which can take a while.
- A deleted file of over 64 MB stays in the tar file until every program has closed it.
- Sparse files that you add or edit take up their full size in the tar file, including the empty parts. The ones that it
  already had stay as small as they were if you only move them or change their permissions.

## Permissions, Times and Special Files

- Permissions apply as if you owned everything, like after extracting the tar file, so you can also change the
  permissions of files that belong to somebody else. Without `--write`, you can read everything.
- If you remove the permission to enter a folder, programs can still open what was already used in it until you unmount.
- Extended attributes in the tar file, like ACLs, are kept, but you can't see or change them in the directory.
- Times stay exact when you mount the tar file again, except those of pipes and devices. Other programs that read or
  extract the tar file only see whole seconds of what you add or change.
- Tar files have no place for access times, so the ones that you set only last until you unmount.
- Hard links whose file isn't in the tar file are left out, and you get a warning when you mount it. With `--write`, they
  are erased once you change something.
- Files and folders with names of over 1024 bytes stay in the tar file, but you can't see them in the directory. You get
  a warning when you mount it, and can't delete a folder that has one.
- You can add pipes but not sockets, which tar files can't have. Adding devices needs root, as in any other directory.
- Permissions of pipes have no effect, as Linux opens them itself without asking the program behind the mount.
- Devices can't be opened in the directory, not even by root. They work once you extract them from the tar file.

## Network Drives

- One tar file there is usually a lot faster than many small files.
- On SMB, other computers can't read or copy the tar file while it's mounted with `--write`.
- Move or rename the tar file only on the computer where it's mounted. If another one does that, it can seem deleted, and
  `files-unsaved.tar` gets everything too.
- Gaps take disk space on NFS versions before 4.2.
- If the tar file is on SMB, changes to files of over 1 MB are in `/var/tmp` on your computer until they are saved. That
  can take as much space as the changes, but leaves 1 GB free. If there's less than 2 GB to start with, or `/var/tmp` is
  in memory, they are next to the tar file instead. The server then throws them away if it can't be reached for a while.
  Everything else is saved once it's back. When you unmount, the process names the files that lost changes and exits
  with 1.
- NFS is the safer choice. If an SMB server doesn't answer for 3 minutes, programs that are saving something can hang
  for good, which is a bug of Linux (seen with version 6.8).

## Other Programs

- `cpio` and 7-Zip extract the gaps in some tar files as a file called `pax_global_header`, which you can delete. They
  can also leave out other files, or extract them empty or with older content, unless you let them overwrite files with
  `cpio -idu` or `7z x -y`. After unmounting, this only affects tar files that don't list their folders, like one made
  with `tar cf files.tar *.txt`. While it's mounted, or if the process was killed, it can be any tar file.
