// SPDX-License-Identifier: GPL-2.0
/*
 * Tests for task_io_stat(2), run inside the QEMU guest as root (see
 * run-qemu.sh) on a kernel with the patches of kernel/syscall/. Built
 * against that kernel's installed UAPI headers. Exit status 0 and "ALL
 * PASSED" on success.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include <linux/task_io_stat.h>

#ifndef __NR_task_io_stat
#error "__NR_task_io_stat missing: build against the patched kernel's headers"
#endif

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

#define ST_SIZE ((long)sizeof(struct task_io_stat))

static long tis(pid_t pid, void *buf, size_t size, unsigned int flags)
{
	return syscall(__NR_task_io_stat, pid, buf, size, flags);
}

static struct task_io_stat get(pid_t pid)
{
	struct task_io_stat st;
	long r = tis(pid, &st, sizeof(st), 0);

	if (r != ST_SIZE) {
		fprintf(stderr, "task_io_stat(%d) = %ld: %s\n", pid, r,
			strerror(errno));
		exit(2);
	}
	return st;
}

static int open_or_die(const char *path, int flags)
{
	int fd = open(path, flags, 0600);

	if (fd < 0) {
		perror(path);
		exit(2);
	}
	return fd;
}

/* Calls of task_io_stat itself are not I/O: deltas are exact. */
static void test_own_counters(void)
{
	int null = open_or_die("/dev/null", O_WRONLY);
	int zero = open_or_die("/dev/zero", O_RDONLY);
	int file = open_or_die("/tmp/own", O_RDWR | O_CREAT | O_TRUNC);
	struct task_io_stat a, b, again;
	char buf[100] = { 0 };
	int i;

	a = get(0);
	for (i = 0; i < 7; i++)
		CHECK(write(null, buf, 100) == 100, "write");
	for (i = 0; i < 5; i++)
		CHECK(read(zero, buf, 10) == 10, "read");
	for (i = 0; i < 3; i++)
		CHECK(fsync(file) == 0, "fsync");
	for (i = 0; i < 2; i++)
		CHECK(fdatasync(file) == 0, "fdatasync");
	/* A bad descriptor is not a call to count; one without fsync is. */
	CHECK(fsync(-1) == -1 && errno == EBADF, "fsync(-1)");
	CHECK(fsync(null) == -1 && errno == EINVAL, "fsync(/dev/null)");
	b = get(0);
	CHECK(b.syscw - a.syscw == 7, "syscw +%llu", (unsigned long long)(b.syscw - a.syscw));
	CHECK(b.wchar - a.wchar == 700, "wchar +%llu", (unsigned long long)(b.wchar - a.wchar));
	CHECK(b.syscr - a.syscr == 5, "syscr +%llu", (unsigned long long)(b.syscr - a.syscr));
	CHECK(b.rchar - a.rchar == 50, "rchar +%llu", (unsigned long long)(b.rchar - a.rchar));
	CHECK(b.syscfs - a.syscfs == 6, "syscfs +%llu", (unsigned long long)(b.syscfs - a.syscfs));

	/* Own PID and 0 are the same process. */
	again = get(getpid());
	CHECK(memcmp(&again, &b, sizeof(b)) == 0, "pid 0 and getpid() differ");
	close(null);
	close(zero);
	close(file);
}

/* One byte to @fd; a failed write would make every count wrong. */
static void put1(int fd)
{
	char c = 0;

	if (write(fd, &c, 1) != 1)
		abort();
}

static pthread_barrier_t barrier;
static int null_fd;
static pid_t thread_tid;

static void *writer(void *arg)
{
	int i;

	if (arg)
		thread_tid = gettid();
	for (i = 0; i < 10; i++)
		put1(null_fd);
	/* /dev/null has no fsync: EINVAL, but a call all the same. */
	fsync(null_fd);
	pthread_barrier_wait(&barrier); /* writes done */
	pthread_barrier_wait(&barrier); /* main has looked */
	return NULL;
}

/* The counters of a process are those of all its threads, live or gone. */
static void test_threads_are_summed(void)
{
	struct task_io_stat before, live, by_tid, after;
	pthread_t t[4];
	int i;

	null_fd = open_or_die("/dev/null", O_WRONLY);
	pthread_barrier_init(&barrier, NULL, 5);
	before = get(0);
	for (i = 0; i < 4; i++)
		pthread_create(&t[i], NULL, writer, i == 0 ? (void *)1 : NULL);
	pthread_barrier_wait(&barrier);
	live = get(0);
	by_tid = get(thread_tid);
	CHECK(live.syscw - before.syscw == 40, "live threads: syscw +%llu",
	      (unsigned long long)(live.syscw - before.syscw));
	CHECK(live.syscfs - before.syscfs == 4, "live threads: syscfs +%llu",
	      (unsigned long long)(live.syscfs - before.syscfs));
	CHECK(memcmp(&live, &by_tid, sizeof(live)) == 0,
	      "a thread ID gives its process's counters");
	pthread_barrier_wait(&barrier);
	for (i = 0; i < 4; i++)
		pthread_join(t[i], NULL);
	after = get(0);
	CHECK(after.syscw - before.syscw == 40, "exited threads: syscw +%llu",
	      (unsigned long long)(after.syscw - before.syscw));
	CHECK(after.syscfs - before.syscfs == 4, "exited threads: syscfs +%llu",
	      (unsigned long long)(after.syscfs - before.syscfs));
	pthread_barrier_destroy(&barrier);
	close(null_fd);
}

static pid_t reaped_pid(void)
{
	pid_t pid = fork();

	if (pid == 0)
		_exit(0);
	waitpid(pid, NULL, 0);
	return pid;
}

static void test_errors(void)
{
	long page = sysconf(_SC_PAGESIZE);
	struct task_io_stat st;
	char *p;

	errno = 0;
	CHECK(tis(0, &st, sizeof(st), 1) == -1 && errno == EINVAL, "flags 1");
	CHECK(tis(0, &st, sizeof(st), 0x80000000u) == -1 && errno == EINVAL, "flags high bit");
	CHECK(tis(-1, &st, sizeof(st), 0) == -1 && errno == EINVAL, "pid -1");
	CHECK(tis(INT_MIN, &st, sizeof(st), 0) == -1 && errno == EINVAL, "pid INT_MIN");
	CHECK(tis(0, &st, 0, 0) == -1 && errno == EINVAL, "size 0");
	CHECK(tis(0, &st, TASK_IO_STAT_SIZE_VER0 - 1, 0) == -1 && errno == EINVAL, "size 63");
	CHECK(tis(0, NULL, page + 1, 0) == -1 && errno == E2BIG, "size page + 1");
	CHECK(tis(0, NULL, SIZE_MAX, 0) == -1 && errno == E2BIG, "size SIZE_MAX");
	CHECK(tis(0, NULL, sizeof(st), 0) == -1 && errno == EFAULT, "NULL buffer");
	CHECK(tis(0, (void *)1, sizeof(st), 0) == -1 && errno == EFAULT, "bad pointer");
	/* Arguments are checked before the lookup. */
	CHECK(tis(reaped_pid(), &st, 1, 0) == -1 && errno == EINVAL, "size before pid");
	CHECK(tis(reaped_pid(), &st, sizeof(st), 0) == -1 && errno == ESRCH, "reaped pid");
	CHECK(tis(4194304 + 1, &st, sizeof(st), 0) == -1 && errno == ESRCH, "pid above PID_MAX_LIMIT");

	/* A buffer that runs into an unmapped page, or a read-only one. */
	p = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	if (p == MAP_FAILED) {
		perror("mmap");
		exit(2);
	}
	mprotect(p + page, page, PROT_NONE);
	CHECK(tis(0, p + page - 32, sizeof(st), 0) == -1 && errno == EFAULT, "struct across PROT_NONE");
	CHECK(tis(0, p + page - 64, sizeof(st), 0) == ST_SIZE, "struct ending at the page end");
	/* The zeroed tail must fault too, not just the struct. */
	CHECK(tis(0, p + page - 64, 128, 0) == -1 && errno == EFAULT, "tail across PROT_NONE");
	/* The largest size: a whole page. */
	CHECK(tis(0, p, page, 0) == ST_SIZE, "size = page");
	mprotect(p, page, PROT_READ);
	CHECK(tis(0, p, sizeof(st), 0) == -1 && errno == EFAULT, "read-only buffer");
	munmap(p, 2 * page);
}

/* A bigger struct than the kernel's gets zeroes past it; a smaller one
 * than the first version is refused (test_errors). */
static void test_sizes(void)
{
	unsigned char big[128];
	struct task_io_stat st;
	unsigned char odd[72];
	int i, tail_zero = 1;

	memset(big, 0xaa, sizeof(big));
	CHECK(tis(0, big, sizeof(big), 0) == ST_SIZE, "size 128 returns the kernel's size");
	st = get(0);
	CHECK(memcmp(big, &st, sizeof(st)) == 0, "first 64 bytes");
	for (i = (int)sizeof(st); i < (int)sizeof(big); i++)
		tail_zero &= big[i] == 0;
	CHECK(tail_zero, "tail past the kernel's struct is zeroed");

	memset(odd, 0xaa, sizeof(odd));
	CHECK(tis(0, odd, sizeof(odd), 0) == ST_SIZE, "size 72");
	tail_zero = 1;
	for (i = (int)sizeof(st); i < (int)sizeof(odd); i++)
		tail_zero &= odd[i] == 0;
	CHECK(tail_zero, "size 72: tail zeroed");
}

static void *five_writes(void *arg)
{
	int i;

	for (i = 0; i < 5; i++)
		put1(*(int *)arg);
	return NULL;
}

/* "rchar: 1\nwchar: ..." -> the value after "name: ". */
static unsigned long long proc_field(const char *text, const char *name)
{
	const char *p = strstr(text, name);

	return p ? strtoull(p + strlen(name) + 2, NULL, 10) : ~0ull;
}

/* A zombie keeps its counters until it is reaped, then is ESRCH. */
static void test_zombie(void)
{
	int null = open_or_die("/dev/null", O_WRONLY);
	int file = open_or_die("/tmp/zombie", O_RDWR | O_CREAT | O_TRUNC);
	struct task_io_stat st;
	char path[64], text[512];
	siginfo_t si;
	pid_t pid;
	int fd;
	ssize_t n;

	pid = fork();
	if (pid == 0) {
		pthread_t t[2];

		/* A fresh process starts at zero: everything here counts. */
		pthread_create(&t[0], NULL, five_writes, &null);
		pthread_create(&t[1], NULL, five_writes, &null);
		pthread_join(t[0], NULL);
		pthread_join(t[1], NULL);
		put1(null);
		fsync(file);
		fsync(file);
		_exit(0);
	}
	CHECK(waitid(P_PID, pid, &si, WEXITED | WNOWAIT) == 0, "waitid");
	st = get(pid);
	CHECK(st.syscw == 11, "zombie syscw %llu", (unsigned long long)st.syscw);
	CHECK(st.wchar == 11, "zombie wchar %llu", (unsigned long long)st.wchar);
	CHECK(st.syscfs == 2, "zombie syscfs %llu", (unsigned long long)st.syscfs);
	CHECK(st.syscr == 0 && st.rchar == 0, "zombie read nothing");

	/* The same numbers as /proc/<pid>/io. */
	snprintf(path, sizeof(path), "/proc/%d/io", pid);
	fd = open_or_die(path, O_RDONLY);
	n = read(fd, text, sizeof(text) - 1);
	close(fd);
	CHECK(n > 0, "read %s", path);
	text[n > 0 ? n : 0] = 0;
	CHECK(proc_field(text, "rchar") == st.rchar, "rchar vs proc");
	CHECK(proc_field(text, "wchar") == st.wchar, "wchar vs proc");
	CHECK(proc_field(text, "syscr") == st.syscr, "syscr vs proc");
	CHECK(proc_field(text, "syscw") == st.syscw, "syscw vs proc");
	CHECK(proc_field(text, "read_bytes") == st.read_bytes, "read_bytes vs proc");
	CHECK(proc_field(text, "\nwrite_bytes") == st.write_bytes, "write_bytes vs proc");
	CHECK(proc_field(text, "cancelled_write_bytes") == st.cancelled_write_bytes,
	      "cancelled_write_bytes vs proc");

	waitpid(pid, NULL, 0);
	CHECK(tis(pid, &st, sizeof(st), 0) == -1 && errno == ESRCH, "reaped zombie");
	close(null);
	close(file);
}

/* A child that becomes @uid and waits to be killed; @dumpable as given. */
static pid_t target(uid_t uid, int dumpable)
{
	int p[2];
	pid_t pid;
	char c;

	if (pipe(p)) {
		perror("pipe");
		exit(2);
	}
	pid = fork();
	if (pid == 0) {
		close(p[0]);
		if (setgid(uid) || setuid(uid))
			_exit(3);
		/* setuid() leaves a process non-dumpable: set it as wanted. */
		prctl(PR_SET_DUMPABLE, dumpable);
		put1(p[1]);
		for (;;)
			pause();
	}
	close(p[1]);
	if (read(p[0], &c, 1) != 1) {
		fprintf(stderr, "target %u did not start\n", uid);
		exit(2);
	}
	close(p[0]);
	return pid;
}

static int errno_of(pid_t pid)
{
	struct task_io_stat st;

	errno = 0;
	return tis(pid, &st, sizeof(st), 0) == ST_SIZE ? 0 : errno;
}

/*
 * The check of /proc/<pid>/io: same user and dumpable, or CAP_SYS_PTRACE.
 * It is a READ check, not ATTACH: with Yama at ptrace_scope 1 a process may
 * not attach to a sibling of its own user, but may still read its counters.
 */
static void test_permissions(void)
{
	pid_t same = target(1000, 1);
	pid_t other = target(1001, 1);
	pid_t undumpable = target(1000, 0);
	char scope[8] = "";
	pid_t observer;
	int status, fd;

	fd = open_or_die("/proc/sys/kernel/yama/ptrace_scope", O_RDONLY);
	CHECK(read(fd, scope, sizeof(scope) - 1) > 0 && scope[0] == '1',
	      "Yama ptrace_scope is 1, not %s", scope);
	close(fd);

	observer = fork();
	if (observer == 0) {
		pid_t child;

		if (setgid(1000) || setuid(1000))
			_exit(100);
		prctl(PR_SET_DUMPABLE, 1);
		failures = 0;
		/* not its parent: Yama would refuse ATTACH here */
		CHECK(errno_of(same) == 0, "same user");
		CHECK(errno_of(0) == 0, "self");
		CHECK(errno_of(1) == EPERM, "root's init");
		CHECK(errno_of(other) == EPERM, "another user");
		CHECK(errno_of(undumpable) == EPERM, "same user, not dumpable");
		child = fork();
		if (child == 0) {
			pause();
			_exit(0);
		}
		CHECK(errno_of(child) == 0, "own child");
		kill(child, SIGKILL);
		waitpid(child, NULL, 0);
		_exit(failures);
	}
	waitpid(observer, &status, 0);
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
	      "unprivileged checks: status %d", status);
	if (WIFEXITED(status) && WEXITSTATUS(status) < 100)
		failures += WEXITSTATUS(status);
	/* root has CAP_SYS_PTRACE */
	CHECK(errno_of(undumpable) == 0, "root reads a non-dumpable process");
	CHECK(errno_of(other) == 0, "root reads another user");
	kill(same, SIGKILL);
	kill(other, SIGKILL);
	kill(undumpable, SIGKILL);
	waitpid(same, NULL, 0);
	waitpid(other, NULL, 0);
	waitpid(undumpable, NULL, 0);
}

/* A fresh process that runs @fn and stays a zombie: its counters. */
static struct task_io_stat zombie_stat(void (*fn)(void), pid_t *pid)
{
	siginfo_t si;

	*pid = fork();
	if (*pid == 0) {
		fn();
		_exit(0);
	}
	CHECK(waitid(P_PID, *pid, &si, WEXITED | WNOWAIT) == 0, "waitid");
	CHECK(si.si_code == CLD_EXITED && si.si_status == 0, "child status");
	return get(*pid);
}

#define MIB (1024 * 1024)
static char chunk[64 * 1024];

static void write_mib(void)
{
	int fd = open_or_die("/mnt/storage", O_WRONLY | O_CREAT | O_TRUNC);
	int i;

	for (i = 0; i < MIB / (int)sizeof(chunk); i++)
		if (write(fd, chunk, sizeof(chunk)) != sizeof(chunk))
			_exit(3);
	if (fsync(fd))
		_exit(4);
	close(fd);
}

static void read_mib(void)
{
	int fd = open_or_die("/mnt/storage", O_RDONLY);
	int i;

	for (i = 0; i < MIB / (int)sizeof(chunk); i++)
		if (read(fd, chunk, sizeof(chunk)) != sizeof(chunk))
			_exit(3);
	close(fd);
}

/*
 * read_bytes and write_bytes count block I/O, not read() and write(): 1 MiB
 * written to ext2 on a RAM disk, then read back with the page cache
 * dropped. Metadata I/O may add a little, so the other side is only bounded.
 */
static void test_storage_bytes(void)
{
	struct task_io_stat st;
	pid_t pid;
	int fd;

	memset(chunk, 'x', sizeof(chunk));
	st = zombie_stat(write_mib, &pid);
	CHECK(st.write_bytes >= MIB, "writer: write_bytes %llu",
	      (unsigned long long)st.write_bytes);
	CHECK(st.read_bytes < MIB, "writer: read_bytes %llu",
	      (unsigned long long)st.read_bytes);
	waitpid(pid, NULL, 0);

	sync();
	fd = open_or_die("/proc/sys/vm/drop_caches", O_WRONLY);
	CHECK(write(fd, "3", 1) == 1, "drop_caches");
	close(fd);

	st = zombie_stat(read_mib, &pid);
	CHECK(st.read_bytes >= MIB, "reader: read_bytes %llu",
	      (unsigned long long)st.read_bytes);
	CHECK(st.write_bytes < MIB, "reader: write_bytes %llu",
	      (unsigned long long)st.write_bytes);
	CHECK(st.rchar == MIB, "reader: rchar %llu", (unsigned long long)st.rchar);
	waitpid(pid, NULL, 0);
	unlink("/mnt/storage");
}

static void *one_write(void *arg)
{

	put1(*(int *)arg);
	return NULL;
}

static double now(void)
{
	struct timespec ts;

	clock_gettime(CLOCK_MONOTONIC, &ts);
	return ts.tv_sec + ts.tv_nsec / 1e9;
}

/*
 * A process whose threads keep exiting: each exit moves the thread's
 * counters to the process under stats_lock. A reader must never see a
 * count go down (a thread missed) or jump past the writes made.
 */
static void test_counts_while_threads_exit(void)
{
	int *made = mmap(NULL, sizeof(int), PROT_READ | PROT_WRITE,
			 MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	int null = open_or_die("/dev/null", O_WRONLY);
	unsigned long long last = 0, reads = 0, bad = 0;
	struct task_io_stat st;
	siginfo_t si;
	pid_t pid;

	*made = 0;
	pid = fork();
	if (pid == 0) {
		double end = now() + 2;
		pthread_t t;

		while (now() < end) {
			pthread_create(&t, NULL, one_write, &null);
			pthread_join(t, NULL);
			__atomic_add_fetch(made, 1, __ATOMIC_SEQ_CST);
		}
		_exit(0);
	}
	for (;;) {
		int done = waitid(P_PID, pid, &si, WEXITED | WNOWAIT | WNOHANG) == 0 &&
			   si.si_pid == pid;
		int bound;

		st = get(pid);
		/* Read after the call: at most one thread is between its
		 * write and the increment of *made. */
		bound = __atomic_load_n(made, __ATOMIC_SEQ_CST) + 1;
		reads++;
		if (st.syscw < last || st.syscw > (unsigned long long)bound)
			bad++;
		last = st.syscw;
		if (done)
			break;
	}
	CHECK(bad == 0, "%llu of %llu reads out of order", bad, reads);
	CHECK(st.syscw == (unsigned long long)*made, "final syscw %llu, %d threads",
	      (unsigned long long)st.syscw, *made);
	CHECK(*made > 100 && reads > 100, "made %d, read %llu", *made, reads);
	waitpid(pid, NULL, 0);
	close(null);
	munmap(made, sizeof(int));
}

/* Readers racing processes that exit with threads still running. */
#define SLOTS 64
static pid_t *slots;
static volatile int stop;
static unsigned long long calls[4], unexpected[4];

static void *reader(void *arg)
{
	long i = (long)arg;
	unsigned int k = 0;
	struct task_io_stat st;

	while (!stop) {
		pid_t pid = __atomic_load_n(&slots[k++ % SLOTS], __ATOMIC_RELAXED);
		long r;

		if (!pid)
			continue;
		r = tis(pid, &st, sizeof(st), 0);
		calls[i]++;
		if (r != ST_SIZE && !(r == -1 && errno == ESRCH))
			unexpected[i]++;
	}
	return NULL;
}

static void *spin_write(void *arg)
{

	for (;;)
		put1(*(int *)arg);
	return NULL;
}

static void test_racing_exits(void)
{
	unsigned long long total = 0, bad = 0;
	pthread_t r[4];
	pid_t spawner;
	long i;

	slots = mmap(NULL, SLOTS * sizeof(pid_t), PROT_READ | PROT_WRITE,
		     MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	memset(slots, 0, SLOTS * sizeof(pid_t));
	spawner = fork();
	if (spawner == 0) {
		int null = open_or_die("/dev/null", O_WRONLY);
		double end = now() + 3;
		unsigned int k = 0;

		while (now() < end) {
			pid_t pid = fork();

			if (pid == 0) {
				pthread_t t;
				int j;

				for (j = 0; j < 3; j++)
					pthread_create(&t, NULL, spin_write, &null);
				usleep(1000);
				exit(0); /* threads still writing */
			}
			slots[k++ % SLOTS] = pid;
			waitpid(pid, NULL, 0);
		}
		_exit(0);
	}
	for (i = 0; i < 4; i++)
		pthread_create(&r[i], NULL, reader, (void *)i);
	waitpid(spawner, NULL, 0);
	stop = 1;
	for (i = 0; i < 4; i++) {
		pthread_join(r[i], NULL);
		total += calls[i];
		bad += unexpected[i];
	}
	CHECK(bad == 0, "%llu unexpected results", bad);
	CHECK(total > 1000, "only %llu calls", total);
	munmap(slots, SLOTS * sizeof(pid_t));
}

/*
 * Not a check: the cost of one task_io_stat() call against reading and
 * parsing /proc/<pid>/io, printed for docs/kernel/02. On this debug kernel
 * (KASAN) both are several times slower than on a production one; the
 * ratio is what to read.
 */
static void test_cost_against_proc(void)
{
	const int n = 20000;
	struct task_io_stat st;
	unsigned long long sum = 0;
	char path[64], text[512];
	double t0, t1, t2;
	int i;

	snprintf(path, sizeof(path), "/proc/%d/io", getpid());
	t0 = now();
	for (i = 0; i < n; i++) {
		st = get(0);
		sum += st.syscw;
	}
	t1 = now();
	for (i = 0; i < n; i++) {
		int fd = open_or_die(path, O_RDONLY);
		ssize_t len = read(fd, text, sizeof(text) - 1);

		close(fd);
		text[len > 0 ? len : 0] = 0;
		sum += proc_field(text, "syscw");
	}
	t2 = now();
	printf("cost: task_io_stat %.2f us, /proc/<pid>/io %.2f us per read (%.1fx)%s\n",
	       (t1 - t0) / n * 1e6, (t2 - t1) / n * 1e6, (t2 - t1) / (t1 - t0),
	       sum ? "" : " ");
}

int main(void)
{
	struct { const char *name; void (*fn)(void); } tests[] = {
		{ "own_counters", test_own_counters },
		{ "threads_are_summed", test_threads_are_summed },
		{ "errors", test_errors },
		{ "sizes", test_sizes },
		{ "zombie", test_zombie },
		{ "permissions", test_permissions },
		{ "storage_bytes", test_storage_bytes },
		{ "counts_while_threads_exit", test_counts_while_threads_exit },
		{ "racing_exits", test_racing_exits },
		{ "cost_against_proc", test_cost_against_proc },
	};
	size_t i;

	setvbuf(stdout, NULL, _IONBF, 0);
	if (geteuid() != 0) {
		fprintf(stderr, "run as root (in the QEMU guest)\n");
		return 2;
	}
	for (i = 0; i < sizeof(tests) / sizeof(tests[0]); i++) {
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
