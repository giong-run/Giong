// LD_PRELOAD shim: every fdatasync (PostgreSQL's WAL flush) lasts at least the
// number of microseconds stored in the file $SLOWSYNC_FILE (a uint32, mmap'd,
// so it can be changed while the server runs). 0 = the real disk.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <time.h>
#include <unistd.h>
#include <errno.h>
static int (*real)(int);
static volatile uint32_t *delay;
__attribute__((constructor)) static void init(void) {
  real = dlsym(RTLD_NEXT, "fdatasync");
  const char *f = getenv("SLOWSYNC_FILE");
  if (!f) return;
  int fd = open(f, O_RDONLY);
  if (fd < 0) return;
  void *p = mmap(0, 4096, PROT_READ, MAP_SHARED, fd, 0);
  close(fd);
  if (p != MAP_FAILED) delay = p;
}
int fdatasync(int fd) {
  struct timespec t;
  uint32_t d = delay ? *delay : 0;
  if (!d) return real(fd);
  clock_gettime(CLOCK_MONOTONIC, &t);
  int r = real(fd), e = errno;
  prctl(PR_SET_TIMERSLACK, 1000);
  t.tv_nsec += (long)d * 1000;
  while (t.tv_nsec >= 1000000000) { t.tv_nsec -= 1000000000; t.tv_sec++; }
  while (clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &t, 0) == EINTR) {}
  errno = e;
  return r;
}
