// SPDX-License-Identifier: GPL-2.0
/*
 * Tests for fsynclat, run as root inside the QEMU guest (run-qemu.sh) on a
 * kernel with BPF and the task_io_stat patches of kernel/syscall/: the
 * counts of the eBPF programs are checked against task_io_stat's syscfs.
 * /mnt is an ext2 file system on a RAM disk. "ALL PASSED" on success.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include <linux/bpf.h>
#include <linux/task_io_stat.h>
#include <linux/userfaultfd.h>

#include "../fsynclat.h"

#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))

static int failures;

#define CHECK(cond, ...)                                              \
	do {                                                          \
		if (!(cond)) {                                        \
			fprintf(stderr, "FAIL %s:%d: %s: ", __func__, \
				__LINE__, #cond);                     \
			fprintf(stderr, __VA_ARGS__);                 \
			fprintf(stderr, " (errno %d %s)\n", errno,    \
				strerror(errno));                     \
			failures++;                                   \
		}                                                     \
	} while (0)

#define U(x) ((unsigned long long)(x))

static uint64_t now_ns(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}

static struct fl *open_or_die(const struct fl_config *cfg)
{
	struct fl *fl = fl_open(cfg);

	if (!fl) {
		fprintf(stderr, "fl_open: %s\n", strerror(errno));
		exit(2);
	}
	return fl;
}

static struct fl_stats stats(struct fl *fl)
{
	struct fl_stats st;

	if (fl_stats(fl, &st) < 0) {
		fprintf(stderr, "fl_stats: %s\n", strerror(errno));
		exit(2);
	}
	return st;
}

/* A file on the RAM disk with a little dirty data, so fsync does work. */
static int data_file(const char *tag)
{
	char path[64];
	int fd;

	snprintf(path, sizeof(path), "/mnt/%s-%d", tag, getpid());
	fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0600);
	if (fd < 0) {
		perror(path);
		_exit(3);
	}
	unlink(path);
	return fd;
}

static void dirty(int fd)
{
	char buf[512];

	memset(buf, 'x', sizeof(buf));
	if (pwrite(fd, buf, sizeof(buf), 0) != sizeof(buf))
		_exit(3);
}

/*
 * A child that waits for go(), runs fn, and exits. finish() waits for it to
 * exit but leaves it a zombie, so task_io_stat can still read its counters.
 */
struct child {
	pid_t pid;
	int go;
};

static struct child spawn(void (*fn)(void *), void *arg)
{
	struct child c;
	int p[2];
	char b;

	if (pipe(p) < 0)
		exit(2);
	c.pid = fork();
	if (c.pid < 0)
		exit(2);
	if (c.pid == 0) {
		close(p[1]);
		if (read(p[0], &b, 1) != 1)
			_exit(4);
		fn(arg);
		_exit(0);
	}
	close(p[0]);
	c.go = p[1];
	return c;
}

static void go(struct child *c)
{
	if (write(c->go, "g", 1) != 1)
		exit(2);
	close(c->go);
}

static void finish(struct child *c)
{
	siginfo_t si;

	if (waitid(P_PID, c->pid, &si, WEXITED | WNOWAIT) < 0 ||
	    si.si_code != CLD_EXITED || si.si_status != 0) {
		fprintf(stderr, "child %d failed (status %d)\n", c->pid, si.si_status);
		exit(2);
	}
}

static void reap(struct child *c)
{
	waitpid(c->pid, NULL, 0);
}

static uint64_t syscfs(pid_t pid)
{
	struct task_io_stat st;

	if (syscall(__NR_task_io_stat, pid, &st, sizeof(st), 0) != sizeof(st)) {
		fprintf(stderr, "task_io_stat: %s\n", strerror(errno));
		exit(2);
	}
	return st.syscfs;
}

/* ---- workloads ---- */

struct mix {
	int fsyncs, fdatasyncs, ebadf, einval;
};

static void run_mix(void *arg)
{
	const struct mix *m = arg;
	int fd = data_file("mix"), p[2], i;

	if (pipe(p) < 0)
		_exit(3);
	for (i = 0; i < m->fsyncs; i++) {
		dirty(fd);
		if (fsync(fd) < 0)
			_exit(5);
	}
	for (i = 0; i < m->fdatasyncs; i++) {
		dirty(fd);
		if (fdatasync(fd) < 0)
			_exit(5);
	}
	for (i = 0; i < m->ebadf; i++)
		if (fsync(-1) == 0 || errno != EBADF)
			_exit(6);
	/* A pipe has no fsync: EINVAL, but the fd is valid. */
	for (i = 0; i < m->einval; i++)
		if (fsync(p[0]) == 0 || errno != EINVAL)
			_exit(7);
}

/*
 * Each call counted once, in the right histogram; errors counted; and the
 * total agrees with the kernel's own syscfs counter (task_io_stat, K2),
 * which counts every call with a valid fd.
 */
static void test_counts_match_task_io_stat(void)
{
	struct mix m = { 500, 300, 7, 5 };
	struct child c = spawn(run_mix, &m);
	struct fl_config cfg = { .tgid = c.pid, .min_ns = UINT64_MAX };
	struct fl *fl = open_or_die(&cfg);
	struct fl_stats st;
	int i;

	go(&c);
	finish(&c);
	/* The tracer's own process is filtered out. */
	for (i = 0; i < 10; i++)
		fsync(-1);
	st = stats(fl);
	CHECK(st.calls[FL_FSYNC] == 512, "fsync calls %llu", U(st.calls[FL_FSYNC]));
	CHECK(st.calls[FL_FDATASYNC] == 300, "fdatasync calls %llu", U(st.calls[FL_FDATASYNC]));
	CHECK(st.errors == 12, "errors %llu", U(st.errors));
	CHECK(st.untracked == 0 && st.dropped == 0, "untracked %llu dropped %llu",
	      U(st.untracked), U(st.dropped));
	CHECK(st.ns[FL_FSYNC] > 0 && st.ns[FL_FDATASYNC] > 0, "ns %llu %llu",
	      U(st.ns[FL_FSYNC]), U(st.ns[FL_FDATASYNC]));
	CHECK(syscfs(c.pid) == 805, "syscfs %llu", U(syscfs(c.pid)));
	/* Every call that began has ended: no entry left behind. */
	CHECK(fl_inflight(fl) == 0, "%d calls in flight", fl_inflight(fl));
	CHECK(st.calls[FL_FSYNC] + st.calls[FL_FDATASYNC] - 7 == syscfs(c.pid),
	      "eBPF and task_io_stat disagree");
	reap(&c);
	fl_close(fl);
}

/* Two tracers at once on the same tracepoints, one filtered, one not. */
static void test_filter_and_two_tracers(void)
{
	struct mix a = { 100, 0, 0, 0 }, b = { 0, 200, 0, 0 };
	struct child ca = spawn(run_mix, &a), cb = spawn(run_mix, &b);
	struct fl_config fa = { .tgid = ca.pid, .min_ns = UINT64_MAX };
	struct fl_config all = { .min_ns = UINT64_MAX };
	struct fl *only = open_or_die(&fa), *every = open_or_die(&all);
	struct fl_stats s1, s2;

	go(&ca);
	go(&cb);
	finish(&ca);
	finish(&cb);
	s1 = stats(only);
	s2 = stats(every);
	CHECK(s1.calls[FL_FSYNC] == 100 && s1.calls[FL_FDATASYNC] == 0, "filtered %llu %llu",
	      U(s1.calls[FL_FSYNC]), U(s1.calls[FL_FDATASYNC]));
	/* Nothing else in the guest calls fsync. */
	CHECK(s2.calls[FL_FSYNC] == 100 && s2.calls[FL_FDATASYNC] == 200, "all %llu %llu",
	      U(s2.calls[FL_FSYNC]), U(s2.calls[FL_FDATASYNC]));
	reap(&ca);
	reap(&cb);
	fl_close(only);
	fl_close(every);
}

#define THREADS 8
#define PER_THREAD 400

struct worker {
	int cpu, fd;
	pthread_barrier_t *start;
};

static void *worker(void *arg)
{
	struct worker *w = arg;
	cpu_set_t set;
	int i;

	CPU_ZERO(&set);
	CPU_SET(w->cpu, &set);
	sched_setaffinity(0, sizeof(set), &set);
	pthread_barrier_wait(w->start);
	for (i = 0; i < PER_THREAD; i++) {
		dirty(w->fd);
		if (fdatasync(w->fd) < 0)
			_exit(5);
	}
	return NULL;
}

static void run_threads(void *arg)
{
	pthread_t t[THREADS];
	struct worker w[THREADS];
	pthread_barrier_t b;
	long cpus = sysconf(_SC_NPROCESSORS_ONLN);
	int i;

	(void)arg;
	pthread_barrier_init(&b, NULL, THREADS);
	for (i = 0; i < THREADS; i++) {
		w[i] = (struct worker){ .cpu = i % cpus, .fd = data_file("thr"), .start = &b };
		pthread_create(&t[i], NULL, worker, &w[i]);
	}
	for (i = 0; i < THREADS; i++)
		pthread_join(t[i], NULL);
}

/*
 * Threads pinned to every CPU: per-CPU counters summed, per-thread start
 * times kept apart. With room for one call in flight at a time, the others
 * are counted as untracked, never lost.
 */
static void test_threads_on_every_cpu(void)
{
	unsigned int inflight[] = { 0, 1 };
	size_t k;

	for (k = 0; k < 2; k++) {
		int round;

		for (round = 0; round < 20; round++) {
			struct child c = spawn(run_threads, NULL);
			struct fl_config cfg = {
				.tgid = c.pid, .min_ns = UINT64_MAX, .max_inflight = inflight[k],
			};
			struct fl *fl = open_or_die(&cfg);
			struct fl_stats st;

			go(&c);
			finish(&c);
			st = stats(fl);
			CHECK(st.calls[FL_FDATASYNC] + st.untracked == THREADS * PER_THREAD,
			      "max_inflight %u: %llu calls + %llu untracked", inflight[k],
			      U(st.calls[FL_FDATASYNC]), U(st.untracked));
			CHECK(syscfs(c.pid) == THREADS * PER_THREAD, "syscfs %llu",
			      U(syscfs(c.pid)));
			CHECK(fl_inflight(fl) == 0, "%d calls in flight", fl_inflight(fl));
			reap(&c);
			fl_close(fl);
			if (!inflight[k]) {
				CHECK(st.untracked == 0, "untracked %llu", U(st.untracked));
				break;
			}
			/* Concurrency is up to the scheduler: try until some overlap. */
			if (st.untracked)
				break;
			CHECK(round < 19, "no call was ever untracked with max_inflight 1");
		}
	}
}

/* ---- slow events ---- */

struct traced {
	uint64_t user_ns[128];
	int fds[2];
};

static void run_timed(void *arg)
{
	struct traced *t = arg;	/* the child's copy: only for fds */
	int fd = data_file("ev"), fd2 = data_file("ev2"), i;
	int out = t->fds[1];

	prctl(PR_SET_NAME, "flworker");
	for (i = 0; i < 73; i++) {
		uint64_t a = now_ns(), b;

		if (i < 50) {
			dirty(fd);
			/*
			 * Odd calls: junk in the upper half of the register. The
			 * kernel reads an unsigned int; the tracepoint record
			 * has the whole register.
			 */
			if (i % 2)
				syscall(__NR_fsync, (unsigned long)fd | 0xdead000000000000UL);
			else
				fsync(fd);
		} else if (i < 70) {
			dirty(fd2);
			fdatasync(fd2);
		} else {
			fsync(-1);
		}
		b = now_ns();
		t->user_ns[i] = b - a;
	}
	/* Report the fds and the user-space timings to the parent. */
	if (write(out, &fd, sizeof(fd)) != sizeof(fd) ||
	    write(out, &fd2, sizeof(fd2)) != sizeof(fd2) ||
	    write(out, t->user_ns, 73 * sizeof(uint64_t)) != 73 * sizeof(uint64_t))
		_exit(3);
}

struct seen {
	struct fl_event e[256];
	int n;
};

static void collect(const struct fl_event *e, void *arg)
{
	struct seen *s = arg;

	if (s->n < 256)
		s->e[s->n] = *e;
	s->n++;
}

static int bucket(uint64_t ns)
{
	int b = 0;

	while (ns >>= 1)
		b++;
	return b;
}

static void drain_all(struct fl *fl, struct seen *s)
{
	while (fl_poll(fl, 100, collect, s) > 0)
		;
}

/*
 * min_ns 0 reports every call: each event is the call it should be (pid,
 * tid, fd, call, return value, comm, in order), its latency fits inside the
 * time user space measured around it, and the histogram rebuilt from the
 * events is the kernel's histogram, bucket by bucket.
 */
static void test_every_call_as_an_event(void)
{
	static struct traced t;
	static struct seen s;
	struct fl_config cfg = { .min_ns = 0 };
	struct child c;
	struct fl *fl;
	struct fl_stats st;
	uint64_t hist[FL_OPS][FL_BUCKETS] = { { 0 } }, ns = 0;
	int fd, fd2, i, op, b;

	memset(&s, 0, sizeof(s));
	if (pipe(t.fds) < 0)
		exit(2);
	c = spawn(run_timed, &t);
	cfg.tgid = c.pid;
	fl = open_or_die(&cfg);
	go(&c);
	finish(&c);
	close(t.fds[1]);
	if (read(t.fds[0], &fd, sizeof(fd)) != sizeof(fd) ||
	    read(t.fds[0], &fd2, sizeof(fd2)) != sizeof(fd2) ||
	    read(t.fds[0], t.user_ns, 73 * sizeof(uint64_t)) != 73 * sizeof(uint64_t))
		exit(2);
	close(t.fds[0]);
	drain_all(fl, &s);
	st = stats(fl);
	CHECK(s.n == 73, "%d events", s.n);
	for (i = 0; i < s.n && i < 73; i++) {
		const struct fl_event *e = &s.e[i];
		int want_op = i >= 50 && i < 70 ? FL_FDATASYNC : FL_FSYNC;
		int want_fd = i < 50 ? fd : i < 70 ? fd2 : -1;

		CHECK((pid_t)(e->pid_tgid >> 32) == c.pid && (pid_t)(uint32_t)e->pid_tgid == c.pid,
		      "event %d pid_tgid %llx", i, U(e->pid_tgid));
		CHECK(e->op == (uint32_t)want_op, "event %d op %u", i, e->op);
		CHECK(e->fd == (uint32_t)want_fd, "event %d fd %u want %d", i, e->fd, want_fd);
		CHECK(e->ret == (i < 70 ? 0 : -EBADF), "event %d ret %lld", i, (long long)e->ret);
		CHECK(strcmp(e->comm, "flworker") == 0, "event %d comm %.16s", i, e->comm);
		CHECK(e->lat_ns > 0 && e->lat_ns <= t.user_ns[i],
		      "event %d: %llu ns in the kernel, %llu ns seen by the caller", i,
		      U(e->lat_ns), U(t.user_ns[i]));
		if (e->op < FL_OPS)
			hist[e->op][bucket(e->lat_ns)]++;
		ns += e->lat_ns;
	}
	for (op = 0; op < FL_OPS; op++)
		for (b = 0; b < FL_BUCKETS; b++)
			CHECK(hist[op][b] == st.hist[op][b],
			      "op %d bucket %d: events %llu, map %llu", op, b,
			      U(hist[op][b]), U(st.hist[op][b]));
	CHECK(ns == st.ns[FL_FSYNC] + st.ns[FL_FDATASYNC], "latency sums %llu %llu", U(ns),
	      U(st.ns[FL_FSYNC] + st.ns[FL_FDATASYNC]));
	CHECK(st.errors == 3, "errors %llu", U(st.errors));
	reap(&c);
	fl_close(fl);
}

/* A threshold of 2^k ns reports exactly the calls in buckets k and up. */
static void test_threshold(void)
{
	struct mix m = { 300, 0, 0, 0 };
	int k;

	for (k = 8; k <= 24; k += 4) {
		struct child c = spawn(run_mix, &m);
		struct fl_config cfg = { .tgid = c.pid, .min_ns = 1ULL << k };
		struct fl *fl = open_or_die(&cfg);
		struct seen *s = calloc(1, sizeof(*s));
		struct fl_stats st;
		uint64_t want = 0;
		int b, i;

		go(&c);
		finish(&c);
		drain_all(fl, s);
		st = stats(fl);
		for (b = k; b < FL_BUCKETS; b++)
			want += st.hist[FL_FSYNC][b];
		CHECK((uint64_t)s->n == want, "2^%d ns: %d events, %llu calls that slow", k, s->n,
		      U(want));
		for (i = 0; i < s->n && i < 256; i++)
			CHECK(s->e[i].lat_ns >= 1ULL << k, "event under the threshold: %llu",
			      U(s->e[i].lat_ns));
		free(s);
		reap(&c);
		fl_close(fl);
	}
	{
		struct child c = spawn(run_mix, &m);
		struct fl_config cfg = { .tgid = c.pid, .min_ns = UINT64_MAX };
		struct fl *fl = open_or_die(&cfg);
		struct seen *s = calloc(1, sizeof(*s));

		go(&c);
		finish(&c);
		drain_all(fl, s);
		CHECK(s->n == 0, "%d events with no threshold", s->n);
		free(s);
		reap(&c);
		fl_close(fl);
	}
}

/*
 * A one-page ring buffer nobody reads fills up: each event is either
 * delivered or counted as dropped, and after a read there is room again.
 */
static void test_ring_buffer_full(void)
{
	struct mix m = { 1000, 0, 0, 0 }, m2 = { 10, 0, 0, 0 };
	/* Every process: the second child must use the same buffer. */
	struct fl_config cfg = { .min_ns = 0, .ringbuf_pages = 1 };
	struct fl *fl = open_or_die(&cfg);
	struct child c = spawn(run_mix, &m);
	struct seen *s = calloc(1, sizeof(*s));
	struct fl_stats st;
	long page = sysconf(_SC_PAGESIZE);
	int first;

	go(&c);
	finish(&c);
	reap(&c);
	drain_all(fl, s);
	st = stats(fl);
	first = s->n;
	/* A record is its 8-byte header and the event, 8-byte aligned. */
	CHECK(first == page / (int)(8 + sizeof(struct fl_event)), "%d events in one page", first);
	CHECK(first + st.dropped == 1000, "%d delivered + %llu dropped", first, U(st.dropped));

	/* Drained: the buffer takes events again. */
	c = spawn(run_mix, &m2);
	s->n = 0;
	go(&c);
	finish(&c);
	reap(&c);
	drain_all(fl, s);
	CHECK(s->n == 10, "%d events after a read", s->n);
	CHECK(stats(fl).dropped == st.dropped, "dropped again");
	free(s);
	fl_close(fl);
}

/* ---- programs and the verifier ---- */

static void test_verifier(void)
{
	static char log[1 << 16];
	int fd;

	fd = fl_load_variant(0, log, sizeof(log));
	CHECK(fd >= 0, "the real program: %s", log);
	if (fd >= 0)
		close(fd);

	errno = 0;
	fd = fl_load_variant(1, log, sizeof(log));
	CHECK(fd < 0 && errno == EACCES, "no NULL check: loaded");
	CHECK(strstr(log, "invalid mem access 'map_value_or_null'"), "log:\n%s", log);

	errno = 0;
	fd = fl_load_variant(2, log, sizeof(log));
	/* A leaked reference is EINVAL, not EACCES (check_reference_leak). */
	CHECK(fd < 0 && errno == EINVAL, "ring buffer record never submitted: loaded");
	CHECK(strstr(log, "Unreleased reference"), "log:\n%s", log);

	/*
	 * Reading stack it never wrote: whatever an earlier function left on
	 * the kernel stack. Rejected without CAP_PERFMON; allowed with it,
	 * since such a loader can read kernel memory anyway
	 * (bpf_probe_read_kernel). Tracing programs need CAP_PERFMON.
	 */
	fd = fl_load_variant(3, log, sizeof(log));
	CHECK(fd >= 0, "uninitialised stack as root: %s", log);
	if (fd >= 0)
		close(fd);
}

static int prog_exists(uint32_t id)
{
	union bpf_attr a;
	int fd;

	memset(&a, 0, sizeof(a));
	a.prog_id = id;
	fd = syscall(__NR_bpf, BPF_PROG_GET_FD_BY_ID, &a, sizeof(a));
	if (fd >= 0) {
		close(fd);
		return 1;
	}
	return errno == ENOENT ? 0 : -1;
}

/* ---- pwrite64 (fl_config.pwrite) ---- */

/*
 * One thread: pwrite and fsync/fdatasync in turn, so no pwrite can overlap
 * a sync. Every pwrite lands in FL_PWRITE, the sync counts return to 0
 * running, and the syncs keep their own histograms as before.
 */
static void test_pwrite_alone_is_not_during_a_sync(void)
{
	struct mix m = { .fsyncs = 50, .fdatasyncs = 30, .ebadf = 0, .einval = 0 };
	struct child c = spawn(run_mix, &m);
	struct fl_config cfg = { .tgid = c.pid, .min_ns = UINT64_MAX, .pwrite = 1 };
	struct fl *fl = open_or_die(&cfg);
	struct fl_config plain = { .tgid = c.pid, .min_ns = UINT64_MAX };
	struct fl *fl0 = open_or_die(&plain);
	uint64_t running = 9, begun = 9;
	struct fl_stats st, st0;
	uint32_t ids[8];

	CHECK(fl_prog_ids(fl, ids, 8) == 6, "%d programs", fl_prog_ids(fl, ids, 8));
	go(&c);
	finish(&c);
	st = stats(fl);
	st0 = stats(fl0);
	/* run_mix dirties the file with one pwrite before each sync. */
	CHECK(st.calls[FL_PWRITE] == 80, "pwrite %llu", U(st.calls[FL_PWRITE]));
	CHECK(st.calls[FL_PWRITE_SYNC] == 0, "pwrite during sync %llu",
	      U(st.calls[FL_PWRITE_SYNC]));
	CHECK(st.calls[FL_FSYNC] == 50 && st.calls[FL_FDATASYNC] == 30, "syncs %llu %llu",
	      U(st.calls[FL_FSYNC]), U(st.calls[FL_FDATASYNC]));
	CHECK(st.ns[FL_PWRITE] > 0, "pwrite ns %llu", U(st.ns[FL_PWRITE]));
	CHECK(fl_syncs(fl, &running, &begun) == 0 && running == 0 && begun == 80,
	      "running %llu begun %llu", U(running), U(begun));
	CHECK(fl_inflight(fl) == 0, "%d calls in flight", fl_inflight(fl));
	/* A tracer without pwrite sees the same syncs and no pwrite. */
	CHECK(st0.calls[FL_FSYNC] == 50 && st0.calls[FL_FDATASYNC] == 30 &&
	      st0.calls[FL_PWRITE] == 0 && st0.calls[FL_PWRITE_SYNC] == 0,
	      "plain %llu %llu %llu %llu", U(st0.calls[FL_FSYNC]), U(st0.calls[FL_FDATASYNC]),
	      U(st0.calls[FL_PWRITE]), U(st0.calls[FL_PWRITE_SYNC]));
	reap(&c);
	fl_close(fl0);
	fl_close(fl);
}

#define PWRITES 3000

struct overlap {
	int stop;
	long syncs;
};

static void *sync_loop(void *arg)
{
	struct overlap *o = arg;
	int fd = data_file("sync");
	char buf[64 * 1024];

	memset(buf, 's', sizeof(buf));
	/* write(), not pwrite: only the other thread's pwrites are counted. */
	while (!__atomic_load_n(&o->stop, __ATOMIC_RELAXED)) {
		if (lseek(fd, 0, SEEK_SET) < 0 || write(fd, buf, sizeof(buf)) != sizeof(buf) ||
		    fdatasync(fd) < 0)
			_exit(5);
		o->syncs++;
	}
	return NULL;
}

static void run_overlap(void *arg)
{
	struct overlap o = { 0, 0 };
	int fd = data_file("pw"), i;
	char buf[8192];
	pthread_t t;

	(void)arg;
	memset(buf, 'p', sizeof(buf));
	pthread_create(&t, NULL, sync_loop, &o);
	for (i = 0; i < PWRITES; i++)
		if (pwrite(fd, buf, sizeof(buf), (off_t)(i % 64) * sizeof(buf)) != sizeof(buf))
			_exit(3);
	__atomic_store_n(&o.stop, 1, __ATOMIC_RELAXED);
	pthread_join(t, NULL);
}

/*
 * One thread pwrites while another fdatasyncs in a loop: every pwrite is
 * counted once, in one of the two histograms, and some of them overlap a
 * sync (up to the scheduler: try a few times). The running count returns
 * to 0, and the syncs begun agree with the kernel's syscfs.
 */
static void test_pwrite_during_a_sync(void)
{
	int round;

	for (round = 0; round < 10; round++) {
		struct child c = spawn(run_overlap, NULL);
		struct fl_config cfg = { .tgid = c.pid, .min_ns = UINT64_MAX, .pwrite = 1 };
		struct fl *fl = open_or_die(&cfg);
		uint64_t running = 9, begun = 0;
		struct fl_stats st;

		go(&c);
		finish(&c);
		st = stats(fl);
		CHECK(st.calls[FL_PWRITE] + st.calls[FL_PWRITE_SYNC] == PWRITES,
		      "pwrite %llu + %llu", U(st.calls[FL_PWRITE]), U(st.calls[FL_PWRITE_SYNC]));
		CHECK(fl_syncs(fl, &running, &begun) == 0 && running == 0, "running %llu",
		      U(running));
		CHECK(begun == st.calls[FL_FDATASYNC] && begun == syscfs(c.pid),
		      "begun %llu, fdatasync %llu, syscfs %llu", U(begun),
		      U(st.calls[FL_FDATASYNC]), U(syscfs(c.pid)));
		CHECK(st.errors == 0 && st.untracked == 0, "errors %llu untracked %llu",
		      U(st.errors), U(st.untracked));
		reap(&c);
		fl_close(fl);
		if (failures || st.calls[FL_PWRITE_SYNC])
			return;
	}
	CHECK(0, "no pwrite overlapped an fdatasync in 10 rounds");
}

struct held {
	int fd;
	char *page;
};

static void *held_pwrite(void *arg)
{
	struct held *h = arg;

	if (pwrite(h->fd, h->page, 4096, 0) != 4096)
		_exit(3);
	return NULL;
}

/*
 * A pwrite held inside the kernel: its source page is registered with
 * userfaultfd, so copying from it blocks until we supply the page. While
 * it waits, a whole fsync runs (begins and ends). The pwrite must count as
 * during a sync although no sync was running when it began or ended:
 * that is the "begun" half of the rule, and only it can see this case.
 */
static void run_held(void *arg)
{
	long psize = sysconf(_SC_PAGESIZE);
	int uffd = syscall(__NR_userfaultfd, O_CLOEXEC), other = data_file("held-sync");
	struct uffdio_api api = { .api = UFFD_API };
	struct held h = { .fd = data_file("held") };
	struct uffdio_register reg;
	struct uffdio_copy copy;
	struct uffd_msg msg;
	struct pollfd pfd;
	char *src;
	pthread_t t;

	(void)arg;
	if (uffd < 0 || ioctl(uffd, UFFDIO_API, &api) < 0)
		_exit(20);
	h.page = mmap(NULL, psize, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	src = malloc(psize);
	if (h.page == MAP_FAILED || !src)
		_exit(21);
	memset(src, 'u', psize);
	reg = (struct uffdio_register){
		.range = { .start = (uintptr_t)h.page, .len = psize },
		.mode = UFFDIO_REGISTER_MODE_MISSING,
	};
	if (ioctl(uffd, UFFDIO_REGISTER, &reg) < 0)
		_exit(22);
	pthread_create(&t, NULL, held_pwrite, &h);
	/* The fault arrives once the pwrite is inside the kernel. */
	pfd = (struct pollfd){ .fd = uffd, .events = POLLIN };
	if (poll(&pfd, 1, 10000) != 1 || read(uffd, &msg, sizeof(msg)) != sizeof(msg) ||
	    msg.event != UFFD_EVENT_PAGEFAULT)
		_exit(23);
	/* write(), not pwrite: dirty the other file, sync it, all while held. */
	if (write(other, src, 512) != 512 || fsync(other) < 0)
		_exit(24);
	copy = (struct uffdio_copy){
		.dst = (uintptr_t)h.page, .src = (uintptr_t)src, .len = psize,
	};
	if (ioctl(uffd, UFFDIO_COPY, &copy) < 0)
		_exit(25);
	pthread_join(t, NULL);
	/* And one pwrite with no sync anywhere near it. */
	if (pwrite(h.fd, src, 4096, 0) != 4096)
		_exit(26);
}

static void test_a_sync_begun_during_a_pwrite(void)
{
	struct child c = spawn(run_held, NULL);
	struct fl_config cfg = { .tgid = c.pid, .min_ns = UINT64_MAX, .pwrite = 1 };
	struct fl *fl = open_or_die(&cfg);
	uint64_t running = 9, begun = 0;
	struct fl_stats st;

	go(&c);
	finish(&c);
	st = stats(fl);
	CHECK(st.calls[FL_PWRITE_SYNC] == 1 && st.calls[FL_PWRITE] == 1,
	      "during %llu, alone %llu", U(st.calls[FL_PWRITE_SYNC]), U(st.calls[FL_PWRITE]));
	CHECK(st.calls[FL_FSYNC] == 1, "fsync %llu", U(st.calls[FL_FSYNC]));
	CHECK(fl_syncs(fl, &running, &begun) == 0 && running == 0 && begun == 1,
	      "running %llu begun %llu", U(running), U(begun));
	reap(&c);
	fl_close(fl);
}

/* Closing the tracer's file descriptors unloads its four programs. */
static void test_unloaded_on_close(void)
{
	struct fl_config cfg = { .min_ns = UINT64_MAX };
	struct fl *fl = open_or_die(&cfg);
	uint32_t ids[4];
	int n = fl_prog_ids(fl, ids, 4), i, left = 0, tries;

	CHECK(n == 4, "%d programs", n);
	for (i = 0; i < n; i++)
		CHECK(prog_exists(ids[i]) == 1, "program %u not loaded", ids[i]);
	fl_close(fl);
	/* Programs are freed after an RCU grace period. */
	for (tries = 0; tries < 100; tries++) {
		left = 0;
		for (i = 0; i < n; i++)
			left += prog_exists(ids[i]) != 0;
		if (!left)
			break;
		usleep(20000);
	}
	CHECK(left == 0, "%d programs still loaded after close", left);
}

/* Without CAP_BPF and CAP_PERFMON nothing can be loaded or attached. */
static void test_unprivileged(void)
{
	pid_t pid = fork();
	int status;

	if (pid == 0) {
		struct fl_config cfg = { .min_ns = UINT64_MAX };
		struct fl *fl;

		if (setgid(65534) < 0 || setuid(65534) < 0)
			_exit(10);
		fl = fl_open(&cfg);
		_exit(fl ? 11 : errno == EPERM ? 0 : 12);
	}
	waitpid(pid, &status, 0);
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0, "unprivileged fl_open: exit %d",
	      WEXITSTATUS(status));
}

int main(void)
{
	struct { const char *name; void (*fn)(void); } tests[] = {
		{ "counts_match_task_io_stat", test_counts_match_task_io_stat },
		{ "filter_and_two_tracers", test_filter_and_two_tracers },
		{ "threads_on_every_cpu", test_threads_on_every_cpu },
		{ "every_call_as_an_event", test_every_call_as_an_event },
		{ "threshold", test_threshold },
		{ "ring_buffer_full", test_ring_buffer_full },
		{ "verifier", test_verifier },
		{ "pwrite_alone_is_not_during_a_sync", test_pwrite_alone_is_not_during_a_sync },
		{ "pwrite_during_a_sync", test_pwrite_during_a_sync },
		{ "a_sync_begun_during_a_pwrite", test_a_sync_begun_during_a_pwrite },
		{ "unloaded_on_close", test_unloaded_on_close },
		{ "unprivileged", test_unprivileged },
	};
	size_t i;

	setvbuf(stdout, NULL, _IONBF, 0);
	if (geteuid() != 0) {
		fprintf(stderr, "run as root (in the QEMU guest)\n");
		return 2;
	}
	for (i = 0; i < ARRAY_SIZE(tests); i++) {
		int before = failures;

		tests[i].fn();
		printf("%s %s\n", failures == before ? "ok  " : "FAIL", tests[i].name);
	}
	if (failures) {
		printf("%d FAILED\n", failures);
		return 1;
	}
	printf("ALL PASSED\n");
	return 0;
}
