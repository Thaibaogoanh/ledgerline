/* SPDX-License-Identifier: GPL-2.0 */
/*
 * fsynclat: fsync() and fdatasync() latency, measured in the kernel by
 * eBPF programs on the syscall tracepoints; optionally pwrite64() too, split
 * by whether an fsync or fdatasync was running at the same time. No libbpf, no clang: the
 * programs are written as BPF instructions in fsynclat.c and loaded with
 * the bpf(2) system call. See docs/kernel/03-ebpf-fsync-latency.md.
 */
#ifndef FSYNCLAT_H
#define FSYNCLAT_H

#include <stdint.h>
#include <stddef.h>

/*
 * FL_PWRITE: a pwrite64 during which no traced fsync/fdatasync ran.
 * FL_PWRITE_SYNC: one was already running when it began, or one began
 * before it ended. Only with fl_config.pwrite.
 */
enum fl_op { FL_FSYNC, FL_FDATASYNC, FL_PWRITE, FL_PWRITE_SYNC, FL_OPS };

/* Latency buckets: bucket k holds [2^k, 2^(k+1)) ns; bucket 0 also 0. */
#define FL_BUCKETS 64

/* Slots of the per-CPU "stats" map. */
enum {
	FL_HIST = 0,				/* FL_OPS * FL_BUCKETS counts */
	FL_NS = FL_OPS * FL_BUCKETS,		/* FL_OPS sums of latency */
	FL_ERRORS = FL_NS + FL_OPS,		/* calls that returned < 0 */
	FL_DROPPED = FL_ERRORS + 1,		/* slow events, ring buffer full */
	FL_UNTRACKED = FL_DROPPED + 1,		/* calls the "start" map had no room for */
	FL_SLOTS = FL_UNTRACKED + 1,
};

/* One slow call, as the exit program writes it to the ring buffer. */
struct fl_event {
	uint64_t lat_ns;
	int64_t ret;
	uint64_t pid_tgid;	/* tgid << 32 | tid */
	uint32_t fd;
	uint32_t op;		/* enum fl_op */
	char comm[16];
};

struct fl_config {
	uint32_t tgid;		/* only this process; 0 = every process */
	uint64_t min_ns;	/* report calls at least this slow; UINT64_MAX = none */
	uint32_t ringbuf_pages;	/* ring buffer size, a power of 2 (0 = 64) */
	uint32_t max_inflight;	/* calls tracked at once (0 = 10240) */
	uint32_t pwrite;	/* also trace pwrite64 (two more programs) */
};

struct fl_stats {
	uint64_t hist[FL_OPS][FL_BUCKETS];
	uint64_t calls[FL_OPS];
	uint64_t ns[FL_OPS];
	uint64_t errors, dropped, untracked;
};

struct fl;

/*
 * Create the maps, load the four programs (the verifier's log goes to
 * stderr on failure) and attach them. NULL and errno on failure.
 */
struct fl *fl_open(const struct fl_config *cfg);
/* Sum the per-CPU counters. 0, or -1 and errno. */
int fl_stats(struct fl *fl, struct fl_stats *out);
/*
 * Wait up to timeout_ms for slow events and pass each to fn. Returns the
 * number of events, or -1 and errno.
 */
int fl_poll(struct fl *fl, int timeout_ms,
	    void (*fn)(const struct fl_event *, void *), void *arg);
/* Detach and unload: closing the last file descriptor frees everything. */
void fl_close(struct fl *fl);

/* Calls begun and not yet ended (entries of "start"), or -1 and errno. */
int fl_inflight(struct fl *fl);

/*
 * With fl_config.pwrite: the fsync/fdatasync calls running now and begun
 * so far, as the programs count them to classify pwrites. 0, or -1 and errno.
 */
int fl_syncs(struct fl *fl, uint64_t *running, uint64_t *begun);

/* IDs of the loaded programs (for tests): fills ids, returns the count. */
int fl_prog_ids(struct fl *fl, uint32_t *ids, int max);

/*
 * Load a program for the tests of the verifier: 0 = the enter program as
 * fl_open loads it; 1 = without the NULL check of a map lookup; 2 = the exit
 * program, never submitting the ring buffer record it reserved; 3 = reading
 * a stack slot it never wrote. Returns the program fd or -1 and errno, with
 * the verifier's log in log.
 */
int fl_load_variant(int variant, char *log, size_t log_size);

#endif
