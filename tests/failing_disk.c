// Stands in for a disk that fails once, when loaded with LD_PRELOAD. What a program writes to
// files.tar gets to disk.tar when the program waits for that. The wait that FAILING_SYNC counts to
// fails instead, and what it was for never gets there, although files.tar still has it. With
// KEEPS_LAST_WRITE, only the last part does, as disks can write in any order. With LOSES_UNSAVED, it
// loses what is written to files without a name, which only sync_file_range reports, and only once.
// Once there's a file called bad_block, it can't read the block of files.tar with that number, or
// write only a part of it. Writing all of it helps.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <unistd.h>

struct write {
  off64_t start;
  size_t size;
  char *data;
  struct write *next;
};

static struct write *first, **last = &first;
static int disk = -1, syncs, has_lost;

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

#define BLOCK_SIZE 4096

static off64_t bad_block(int file) {
  char number[16] = "";
  int noted = open("bad_block", O_RDONLY | O_CLOEXEC);
  if (noted < 0) return -1;
  ssize_t size = read(noted, number, sizeof number - 1);
  close(noted);
  return size > 0 && is_archive(file) ? atoi(number) : -1;
}

ssize_t pread64(int file, void *data, size_t size, off64_t start) {
  ssize_t (*real)(int, void *, size_t, off64_t) = dlsym(RTLD_NEXT, "pread64");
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

ssize_t pwrite64(int file, const void *data, size_t size, off64_t start) {
  ssize_t (*real)(int, const void *, size_t, off64_t) = dlsym(RTLD_NEXT, "pwrite64");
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
  if (written > 0 && is_archive(file)) {
    struct write *new = malloc(sizeof *new);
    *new = (struct write){start, written, malloc(written), NULL};
    memcpy(new->data, data, written);
    *last = new;
    last = &new->next;
  }
  return written;
}

int ftruncate64(int file, off64_t size) {
  int (*real)(int, off64_t) = dlsym(RTLD_NEXT, "ftruncate64");
  if (is_archive(file)) {
    for (struct write *w = first; w; w = w->next) {
      off64_t left = size > w->start ? size - w->start : 0;
      if (left < (off64_t)w->size) w->size = left;
    }
    if (real(disk, size)) return -1;
  }
  return real(file, size);
}

// so that everything is erased by writing over it
int fallocate64(int file, int mode, off64_t start, off64_t size) {
  errno = EOPNOTSUPP;
  return -1;
}

int sync_file_range(int file, off64_t start, off64_t size, unsigned int flags) {
  int fails = has_lost && loses(file);
  if (fails) has_lost = 0;
  errno = EIO;
  return fails ? -1 : 0;
}

int fdatasync(int file) {
  ssize_t (*write_to)(int, const void *, size_t, off64_t) = dlsym(RTLD_NEXT, "pwrite64");
  if (!is_archive(file)) return 0;
  int fails = ++syncs == atoi(getenv("FAILING_SYNC"));
  for (struct write *w = first, *next; w; w = next) {
    next = w->next;
    int is_kept = !fails || (!next && getenv("KEEPS_LAST_WRITE"));
    if (is_kept && w->size && write_to(disk, w->data, w->size, w->start) < 0) return -1;
    free(w->data);
    free(w);
  }
  first = NULL;
  last = &first;
  errno = EIO;
  return fails ? -1 : 0;
}
