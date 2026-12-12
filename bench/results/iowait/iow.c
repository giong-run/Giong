// An idle thread waiting in io_uring_enter with one request pending (as an idle Gióng worker does:
// its wake-up read and multishot accept are always pending). Prints how the kernel accounted the
// CPU it is pinned to while it slept: idle or iowait. Usage: iow <0|1 = pass IORING_ENTER_NO_IOWAIT> <cpu>
#define _GNU_SOURCE
#include <linux/io_uring.h>
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>
#ifndef IORING_ENTER_NO_IOWAIT
#define IORING_ENTER_NO_IOWAIT (1U << 7)
#endif
static void stat(int cpu, unsigned long long *idle, unsigned long long *iow) {
    FILE *f = fopen("/proc/stat", "r"); char line[512], name[32]; snprintf(name, sizeof name, "cpu%d ", cpu);
    while (fgets(line, sizeof line, f)) if (!strncmp(line, name, strlen(name))) {
        unsigned long long u, n, s; sscanf(line + strlen(name), "%llu %llu %llu %llu %llu", &u, &n, &s, idle, iow); }
    fclose(f);
}
int main(int argc, char **argv) {
    int no_iowait = atoi(argv[1]), cpu = atoi(argv[2]);
    cpu_set_t set; CPU_ZERO(&set); CPU_SET(cpu, &set); sched_setaffinity(0, sizeof set, &set);
    struct io_uring_params p = {0};
    p.flags = IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN;
    int fd = syscall(SYS_io_uring_setup, 8, &p);
    if (fd < 0) { perror("setup"); return 1; }
    char *sq = mmap(0, p.sq_off.array + p.sq_entries * 4, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE, fd, IORING_OFF_SQ_RING);
    struct io_uring_sqe *sqes = mmap(0, p.sq_entries * sizeof *sqes, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_POPULATE, fd, IORING_OFF_SQES);
    int pfd[2]; if (pipe(pfd)) return 1;
    static char buf[8];
    struct io_uring_sqe *s = &sqes[0]; memset(s, 0, sizeof *s);
    s->opcode = IORING_OP_READ; s->fd = pfd[0]; s->addr = (unsigned long)buf; s->len = 8; s->user_data = 1;
    ((unsigned *)(sq + p.sq_off.array))[0] = 0; *(unsigned *)(sq + p.sq_off.tail) = 1;
    unsigned long long i0, w0, i1, w1; stat(cpu, &i0, &w0);
    struct __kernel_timespec ts = {.tv_sec = 3};
    struct io_uring_getevents_arg arg = {.ts = (unsigned long)&ts};
    unsigned flags = IORING_ENTER_GETEVENTS | IORING_ENTER_EXT_ARG | (no_iowait ? IORING_ENTER_NO_IOWAIT : 0);
    long r = syscall(SYS_io_uring_enter, fd, 1, 1, flags, &arg, sizeof arg);
    stat(cpu, &i1, &w1);
    printf("no_iowait_flag=%d enter=%ld feature_no_iowait=%d  cpu%d over 3 s: idle +%llu ticks, iowait +%llu ticks\n",
           no_iowait, r, !!(p.features & (1U << 17)), cpu, i1 - i0, w1 - w0);
    return 0;
}
