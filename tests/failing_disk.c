// Stands in for a disk that fails once, when loaded with LD_PRELOAD. What a program writes to
// files.tar gets to disk.tar when the program waits for that. The wait that FAILING_SYNC counts to
// fails instead, and what it was for never gets there, although files.tar still has it. With
// KEEPS_LAST_WRITE, only the last part does, as disks can write in any order. With FAILS_TWICE, the
// next wait fails too, without anything getting there. It gets new sizes of files.tar right away, as
// filesystems have them in their journal, but not that the end of a block is empty after shortening
// it. With KEEPS_SIZE, it only gets new sizes together with everything else. With LOSES_UNSAVED, it
// loses what is written to files without a name, which only sync_file_range reports, and only once.
//
// With IS_EXT4, there can be holes, and a block that was one when writing to it failed stays empty on
// the disk until there's a hole again or the file is cut. Writing the same block again helps only on
// other filesystems, although ext4 (seen on Linux 6.8) reports no error for it.
//
// Once there's a file called bad_block, it can't read the block of files.tar with that number, or
// write only a part of it. Writing all of it helps.
//
// With IS_SMB, files.tar is on a network drive. Once there's a file called is_gone, another computer
// has deleted it, so that nothing can tell its size anymore. If is_gone has "writing" in it, writing
// fails too, and if it has "resizing", only setting the size does. If it has "network", the network
// is gone instead, and failed_writes gets a byte for everything that couldn't be written. If it has
// "unreadable", the network was gone for a while, so the server doesn't have files without a name
// anymore, and with "unknown", Linux has noticed that. What is in /var/tmp stays on this computer,
// where there's enough space until there's a file called local_is_full. If that has "quota" in it,
// only writing tells about it.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/statvfs.h>
#include <sys/uio.h>
#include <unistd.h>

struct write {
  off64_t start;
  size_t size;
  char *data;  // or none for a hole
  struct write *next;
};

static struct write *first, **last = &first;
static int disk = -1, syncs, has_lost;
static off64_t smallest = -1;  // size since the last sync

#define BLOCK_SIZE 4096
#define PUNCH_HOLE (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)

static char is_lost[16 * 1024];  // by block

static int is_archive(int file) {
  static struct stat archive;
  struct stat other;
  if (disk < 0) {
    disk = open("disk.tar", O_WRONLY | O_CLOEXEC);
    stat("files.tar", &archive);
  }
  return !fstat(file, &other) && other.st_ino == archive.st_ino && other.st_dev == archive.st_dev;
}

static int loses(int file) {
  struct stat other;
  return getenv("LOSES_UNSAVED") && !fstat(file, &other) && !other.st_nlink;
}

static off64_t bad_block(int file) {
  char number[16] = "";
  int noted = open("bad_block", O_RDONLY | O_CLOEXEC);
  if (noted < 0) return -1;
  ssize_t size = read(noted, number, sizeof number - 1);
  close(noted);
  return size > 0 && is_archive(file) ? atoi(number) : -1;
}

static int has_note(const char *name, const char *how) {
  char noted[16] = "";
  int note = open(name, O_RDONLY | O_CLOEXEC);
  if (note < 0) return 0;
  ssize_t size = read(note, noted, sizeof noted - 1);
  close(note);
  return size >= 0 && !strcmp(noted, how);
}

static int is_noted(const char *how) { return has_note("is_gone", how); }

static int is_local(int file) {
  char link[64], path[4096] = "";
  snprintf(link, sizeof link, "/proc/self/fd/%d", file);
  return readlink(link, path, sizeof path - 1) > 0 && !strncmp(path, "/var/tmp", 8);
}

static int is_unnamed(int file) {
  struct stat found;
  return !fstat(file, &found) && !found.st_nlink && !is_local(file);
}

static int is_gone(int file, const char *how) { return is_noted(how) && is_archive(file); }

int statx(int file, const char *path, int flags, unsigned int mask, struct statx *found) {
  int (*real)(int, const char *, int, unsigned int, struct statx *) = dlsym(RTLD_NEXT, "statx");
  // the kernel remembers the rest
  if (!*path && (flags & AT_STATX_FORCE_SYNC) && is_gone(file, "network")) {
    errno = EIO;
    return -1;
  }
  if (!*path && (is_gone(file, "") || is_gone(file, "writing"))) {
    errno = ENOENT;
    return -1;
  }
  if (!*path && is_noted("unknown") && is_unnamed(file)) {
    errno = ENOENT;
    return -1;
  }
  return real(file, path, flags, mask, found);
}

int fstatfs(int file, struct statfs *found) {
  int (*real)(int, struct statfs *) = dlsym(RTLD_NEXT, "fstatfs");
  if (is_noted("unknown") && is_unnamed(file)) {
    errno = ENOENT;
    return -1;
  }
  int result = real(file, found);
  if (getenv("IS_SMB")) found->f_type = is_local(file) ? 0xef53 : 0xfe534d42;
  return result;
}

int fstatvfs(int file, struct statvfs *found) {
  int (*real)(int, struct statvfs *) = dlsym(RTLD_NEXT, "fstatvfs");
  int result = real(file, found);
  if (getenv("IS_SMB") && is_local(file)) {
    found->f_bavail = has_note("local_is_full", "") ? 0 : (1ULL << 40) / found->f_frsize;
  }
  return result;
}

ssize_t pread64(int file, void *data, size_t size, off64_t start) {
  ssize_t (*real)(int, void *, size_t, off64_t) = dlsym(RTLD_NEXT, "pread64");
  if (is_noted("unreadable") && is_unnamed(file)) {
    errno = EINVAL;
    return -1;
  }
  off64_t bad = bad_block(file) * BLOCK_SIZE;
  if (bad >= 0 && start < bad + BLOCK_SIZE && start + (off64_t)size > bad) {
    errno = EIO;
    if (start >= bad) return -1;
    size = bad - start;
  }
  return real(file, data, size, start);
}

// so that every read is one of the above
ssize_t preadv64v2(int file, const struct iovec *data, int count, off64_t start, int flags) {
  errno = EAGAIN;
  return -1;
}

ssize_t preadv2(int file, const struct iovec *data, int count, off_t start, int flags) {
  errno = EAGAIN;
  return -1;
}

static void add_write(off64_t start, const void *data, size_t size) {
  struct write *new = malloc(sizeof *new);
  *new = (struct write){start, size, data ? malloc(size) : NULL, NULL};
  if (data) memcpy(new->data, data, size);
  *last = new;
  last = &new->next;
}

// Have whole blocks be new again.
static void renew(off64_t start, off64_t end) {
  off64_t block = (start + BLOCK_SIZE - 1) / BLOCK_SIZE;
  for (; (block + 1) * BLOCK_SIZE <= end; block++) is_lost[block] = 0;
}

static int write_to_disk(struct write *w) {
  ssize_t (*write_to)(int, const void *, size_t, off64_t) = dlsym(RTLD_NEXT, "pwrite64");
  int (*allocate)(int, int, off64_t, off64_t) = dlsym(RTLD_NEXT, "fallocate64");
  if (!w->data) return allocate(disk, PUNCH_HOLE, w->start, w->size);
  for (off64_t start = w->start, end = start + w->size, next; start < end; start = next) {
    next = (start / BLOCK_SIZE + 1) * BLOCK_SIZE;
    if (next > end) next = end;
    if (is_lost[start / BLOCK_SIZE]) continue;
    if (write_to(disk, w->data + (start - w->start), next - start, start) < 0) return -1;
  }
  return 0;
}

static void lose(struct write *w) {
  if (!getenv("IS_EXT4") || !w->data) return;
  off64_t block = w->start / BLOCK_SIZE, end = w->start + w->size;
  for (; block * BLOCK_SIZE < end; block++) {
    off64_t data = lseek64(disk, block * BLOCK_SIZE, SEEK_DATA);
    if (data < 0 || data >= (block + 1) * BLOCK_SIZE) is_lost[block] = 1;
  }
}

ssize_t pwrite64(int file, const void *data, size_t size, off64_t start) {
  ssize_t (*real)(int, const void *, size_t, off64_t) = dlsym(RTLD_NEXT, "pwrite64");
  if (is_gone(file, "network")) {
    int failed = open("failed_writes", O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
    real(failed, "x", 1, 0);
    close(failed);
    errno = EIO;
    return -1;
  }
  if (is_gone(file, "writing")) {
    errno = ENOENT;
    return -1;
  }
  int is_full = has_note("local_is_full", "") || has_note("local_is_full", "quota");
  if (is_full && is_local(file)) {
    errno = ENOSPC;
    return -1;
  }
  off64_t bad = bad_block(file) * BLOCK_SIZE, end = start + size;
  int has_part = (start > bad && start < bad + BLOCK_SIZE) || (end > bad && end < bad + BLOCK_SIZE);
  if (bad >= 0 && has_part) {
    errno = EIO;
    return -1;
  }
  if (bad >= 0 && start <= bad && end >= bad + BLOCK_SIZE) unlink("bad_block");
  if (loses(file)) {
    has_lost = 1;
    char *empty = calloc(1, size);
    ssize_t written = real(file, empty, size, start);
    free(empty);
    return written;
  }
  ssize_t written = real(file, data, size, start);
  if (written > 0 && is_archive(file)) add_write(start, data, written);
  return written;
}

int ftruncate64(int file, off64_t size) {
  static char tail[BLOCK_SIZE], empty[BLOCK_SIZE];  // what the disk has after the end
  static off64_t end = -1;
  static ssize_t tail_size;
  int (*real)(int, off64_t) = dlsym(RTLD_NEXT, "ftruncate64");
  if (is_gone(file, "resizing")) {
    errno = ENOENT;
    return -1;
  }
  if (is_archive(file)) {
    renew(size, sizeof is_lost * BLOCK_SIZE);
    for (struct write *w = first; w; w = w->next) {
      off64_t left = size > w->start ? size - w->start : 0;
      if (left < (off64_t)w->size) w->size = left;
    }
    if (getenv("KEEPS_SIZE")) {
      if (smallest < 0 || size < smallest) smallest = size;
      return real(file, size);
    }
    struct stat now;
    if (fstat(disk, &now)) return -1;
    if (size < now.st_size) {
      int readable = open("disk.tar", O_RDONLY | O_CLOEXEC);
      ssize_t (*read_from)(int, void *, size_t, off64_t) = dlsym(RTLD_NEXT, "pread64");
      tail_size = read_from(readable, tail, BLOCK_SIZE - size % BLOCK_SIZE, size);
      close(readable);
      end = size;
    }
    if (real(disk, size)) return -1;
    if (size > now.st_size && end == now.st_size && tail_size > 0) {
      ssize_t (*write_to)(int, const void *, size_t, off64_t) = dlsym(RTLD_NEXT, "pwrite64");
      size_t shown = size - end < tail_size ? size - end : tail_size;
      if (write_to(disk, tail, shown, end) < 0) return -1;
      add_write(end, empty, shown);
    }
  }
  return real(file, size);
}

int fallocate64(int file, int mode, off64_t start, off64_t size) {
  int (*real)(int, int, off64_t, off64_t) = dlsym(RTLD_NEXT, "fallocate64");
  // so that everything else is erased by writing over it
  if (!getenv("IS_EXT4") || !is_archive(file) || mode != PUNCH_HOLE) {
    errno = EOPNOTSUPP;
    return -1;
  }
  if (real(file, mode, start, size)) return -1;
  renew(start, start + size);
  add_write(start, NULL, size);
  return 0;
}

int sync_file_range(int file, off64_t start, off64_t size, unsigned int flags) {
  int fails = has_lost && loses(file);
  if (fails) has_lost = 0;
  errno = EIO;
  return fails ? -1 : 0;
}

int fdatasync(int file) {
  if (!is_archive(file)) return 0;
  int failing = atoi(getenv("FAILING_SYNC")), is_first = ++syncs == failing;
  int fails = is_first || (getenv("FAILS_TWICE") && syncs == failing + 1);
  if (!fails && smallest >= 0) {
    int (*resize)(int, off64_t) = dlsym(RTLD_NEXT, "ftruncate64");
    struct stat now;
    if (resize(disk, smallest) || fstat(file, &now) || resize(disk, now.st_size)) return -1;
    smallest = -1;
  }
  for (struct write *w = first, *next; w; w = next) {
    next = w->next;
    int is_kept = !fails || (is_first && !next && getenv("KEEPS_LAST_WRITE"));
    if (is_kept && w->size && write_to_disk(w)) return -1;
    if (!is_kept) lose(w);
    free(w->data);
    free(w);
  }
  first = NULL;
  last = &first;
  errno = EIO;
  return fails ? -1 : 0;
}
