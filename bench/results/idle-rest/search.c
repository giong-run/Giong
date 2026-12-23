/* What io_uring takes to find a request to cancel, by how many wait.
 *
 *     cc -O2 -o search search.c && taskset -c 1 ./search REQUESTS
 *
 * In one ring of giong's default size (4,096 completions, so 128 lists):
 * arms REQUESTS receives, turns each into a poll request, oldest first, as
 * the driver does when a connection is parked, then cancels those. Prints
 * the CPU time of the three steps in microseconds per request. The sockets
 * are UDP and at most 15,000; beyond that several requests wait on each. */
#define _GNU_SOURCE
#include <linux/io_uring.h>
#include <poll.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define POLL (1ull << 62)
#define IGNORE (~0ull)
#define BATCH 256

static int ring;
static unsigned *sq_tail, *sq_mask, *sq_array, *cq_head, *cq_tail;
static struct io_uring_sqe *sqes;
static unsigned queued;
/* Completions that came, and that must have come. */
static unsigned long came, wanted;

static void die(const char *what) {
    perror(what);
    exit(1);
}

static double cpu_us(void) {
    struct timespec t;
    clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &t);
    return t.tv_sec * 1e6 + t.tv_nsec / 1e3;
}

/* Hands over what is queued, and takes every completion that is due: the
 * kernel runs only 20 at a time for a ring with deferred task work. */
static void enter(void) {
    do {
        if (syscall(__NR_io_uring_enter, ring, queued, 0, IORING_ENTER_GETEVENTS, 0, 0) != queued)
            die("io_uring_enter");
        queued = 0;
        unsigned tail = atomic_load_explicit((_Atomic unsigned *)cq_tail, memory_order_acquire);
        came += tail - *cq_head;
        atomic_store_explicit((_Atomic unsigned *)cq_head, tail, memory_order_release);
    } while (came < wanted);
}

static struct io_uring_sqe *next(int op, int fd, unsigned long long user_data) {
    if (queued == BATCH)
        enter();
    unsigned tail = *sq_tail, at = tail & *sq_mask;
    struct io_uring_sqe *sqe = &sqes[at];
    memset(sqe, 0, sizeof *sqe);
    sqe->opcode = op;
    sqe->fd = fd;
    sqe->user_data = user_data;
    sq_array[at] = at;
    atomic_store_explicit((_Atomic unsigned *)sq_tail, tail + 1, memory_order_release);
    queued++;
    return sqe;
}

/* The cancelled request completes, the cancellation does not. */
static void cancel(unsigned long long user_data) {
    struct io_uring_sqe *sqe = next(IORING_OP_ASYNC_CANCEL, -1, IGNORE);
    sqe->addr = user_data;
    sqe->flags = IOSQE_CQE_SKIP_SUCCESS;
    wanted++;
}

int main(int argc, char **argv) {
    int n = argc > 1 ? atoi(argv[1]) : 10000, sockets = n < 15000 ? n : 15000;
    struct rlimit files;
    getrlimit(RLIMIT_NOFILE, &files);
    files.rlim_cur = files.rlim_max;
    setrlimit(RLIMIT_NOFILE, &files);

    struct io_uring_params p = {
        .flags = IORING_SETUP_CQSIZE | IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN,
        .cq_entries = 4096,
    };
    ring = syscall(__NR_io_uring_setup, 1024, &p);
    if (ring < 0)
        die("io_uring_setup");
    size_t size = p.cq_off.cqes + p.cq_entries * sizeof(struct io_uring_cqe);
    if (size < p.sq_off.array + p.sq_entries * 4)
        size = p.sq_off.array + p.sq_entries * 4;
    int prot = PROT_READ | PROT_WRITE, flags = MAP_SHARED | MAP_POPULATE;
    char *q = mmap(0, size, prot, flags, ring, IORING_OFF_SQ_RING);
    sqes = mmap(0, p.sq_entries * sizeof *sqes, prot, flags, ring, IORING_OFF_SQES);
    if (q == MAP_FAILED || sqes == MAP_FAILED)
        die("mmap");
    sq_tail = (unsigned *)(q + p.sq_off.tail);
    sq_mask = (unsigned *)(q + p.sq_off.ring_mask);
    sq_array = (unsigned *)(q + p.sq_off.array);
    cq_head = (unsigned *)(q + p.cq_off.head);
    cq_tail = (unsigned *)(q + p.cq_off.tail);

    int *fds = malloc(sockets * sizeof *fds);
    for (int i = 0; i < sockets; i++) {
        struct sockaddr any = {.sa_family = AF_INET};
        fds[i] = socket(AF_INET, SOCK_DGRAM, 0);
        if (fds[i] < 0 || bind(fds[i], &any, sizeof any) < 0)
            die("socket");
    }

    static char buf[64];
    double start = cpu_us();
    for (int i = 0; i < n; i++) {
        struct io_uring_sqe *sqe = next(IORING_OP_RECV, fds[i % sockets], i);
        sqe->addr = (unsigned long)buf;
        sqe->len = sizeof buf;
    }
    enter();
    double armed = cpu_us();
    for (int i = 0; i < n; i++) {
        cancel(i);
        next(IORING_OP_POLL_ADD, fds[i % sockets], POLL | i)->poll32_events = POLLIN | POLLRDHUP;
    }
    enter();
    double parked = cpu_us();
    for (int i = 0; i < n; i++)
        cancel(POLL | i);
    enter();
    double cancelled = cpu_us();
    printf("%d,%.2f,%.2f,%.2f\n", n, (armed - start) / n, (parked - armed) / n,
           (cancelled - parked) / n);
    return 0;
}
