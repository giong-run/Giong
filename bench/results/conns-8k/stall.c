// stall.c: takes a CPU away from whatever runs on it, the way a hypervisor takes a
// virtual CPU from a guest: a SCHED_FIFO thread pinned to <cpu> spins for <busy_us>
// every <period_us> (the start of each period is jittered by up to a quarter of it, so
// that it does not lock onto the load generator's schedule). Needs root.
//
//   cc -O2 -o stall stall.c && ./stall 3 2000 50000
#define _GNU_SOURCE
#include <sched.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

static long long now_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000000000LL + t.tv_nsec;
}

int main(int argc, char **argv) {
    if (argc < 4) {
        fprintf(stderr, "usage: stall <cpu> <busy_us> <period_us>\n");
        return 2;
    }
    int cpu = atoi(argv[1]);
    long long busy = atoll(argv[2]) * 1000, period = atoll(argv[3]) * 1000;
    cpu_set_t set;
    CPU_ZERO(&set);
    CPU_SET(cpu, &set);
    if (sched_setaffinity(0, sizeof set, &set) != 0) { perror("sched_setaffinity"); return 1; }
    struct sched_param sp = { .sched_priority = 50 };
    if (sched_setscheduler(0, SCHED_FIFO, &sp) != 0) { perror("sched_setscheduler"); return 1; }
    unsigned long long rng = 0x9e3779b97f4a7c15ULL;
    long long next = now_ns();
    for (;;) {
        rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
        next += period * 3 / 4 + (long long)(rng % (unsigned long long)(period / 2));
        struct timespec at = { next / 1000000000LL, next % 1000000000LL };
        clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &at, NULL);
        long long end = now_ns() + busy;
        while (now_ns() < end) { }
    }
}
