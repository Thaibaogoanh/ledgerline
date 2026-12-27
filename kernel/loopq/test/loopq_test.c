// SPDX-License-Identifier: GPL-2.0
/*
 * Tests for /dev/loopq, run inside the QEMU guest as root (see
 * run-qemu.sh). Exit status 0 and "ALL PASSED" on success.
 *
 * The module must be loaded with a small capacity (the guest uses 8) so
 * that "full" is reached quickly.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "../loopq.h"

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

static int open_q(int flags)
{
	int fd = open("/dev/loopq", O_RDWR | flags);

	if (fd < 0) {
		perror("open /dev/loopq");
		exit(2);
	}
	return fd;
}

static struct loopq_stats stats(int fd)
{
	struct loopq_stats st;

	if (ioctl(fd, LOOPQ_IOC_STATS, &st) != 0) {
		perror("LOOPQ_IOC_STATS");
		exit(2);
	}
	return st;
}

static void put(int fd, const char *s)
{
	ssize_t n = write(fd, s, strlen(s));

	CHECK(n == (ssize_t)strlen(s), "write \"%s\" returned %zd", s, n);
}

static void drain(int fd)
{
	char buf[LOOPQ_MAX_MSG];
	int nb = open_q(O_NONBLOCK);

	while (read(nb, buf, sizeof(buf)) > 0)
		;
	close(nb);
	(void)fd;
}

static double now(void)
{
	struct timespec t;

	clock_gettime(CLOCK_MONOTONIC, &t);
	return t.tv_sec + t.tv_nsec / 1e9;
}

/* Messages come out in order, whole, never merged or split. */
static void test_order_and_boundaries(void)
{
	int fd = open_q(0);
	char buf[LOOPQ_MAX_MSG];

	put(fd, "a");
	put(fd, "bb");
	put(fd, "ccc");
	CHECK(read(fd, buf, sizeof(buf)) == 1 && buf[0] == 'a', "first");
	CHECK(read(fd, buf, sizeof(buf)) == 2 && !memcmp(buf, "bb", 2), "second");
	CHECK(read(fd, buf, sizeof(buf)) == 3 && !memcmp(buf, "ccc", 3), "third");
	close(fd);
}

static void test_sizes(void)
{
	int fd = open_q(O_NONBLOCK);
	char big[LOOPQ_MAX_MSG + 1];
	char small[5];

	memset(big, 'x', sizeof(big));
	CHECK(write(fd, big, LOOPQ_MAX_MSG + 1) < 0 && errno == EMSGSIZE, "too big");
	CHECK(write(fd, big, 0) < 0 && errno == EINVAL, "empty message");
	CHECK(write(fd, big, LOOPQ_MAX_MSG) == LOOPQ_MAX_MSG, "largest message");
	/* Too small a buffer: refused, and the message is still first. */
	CHECK(read(fd, small, sizeof(small)) < 0 && errno == EMSGSIZE, "small buffer");
	CHECK(stats(fd).messages == 1, "message kept");
	CHECK(read(fd, big, sizeof(big)) == LOOPQ_MAX_MSG, "read with room");
	close(fd);
}

static void test_nonblocking_empty_and_full(void)
{
	int fd = open_q(O_NONBLOCK);
	char buf[16];
	unsigned int i, cap = stats(fd).capacity;

	CHECK(read(fd, buf, sizeof(buf)) < 0 && errno == EAGAIN, "empty");
	for (i = 0; i < cap; i++)
		put(fd, "m");
	CHECK(write(fd, "m", 1) < 0 && errno == EAGAIN, "full");
	CHECK(stats(fd).messages == cap, "exactly capacity");
	drain(fd);
	close(fd);
}

static void test_no_seek(void)
{
	int fd = open_q(0);

	CHECK(lseek(fd, 0, SEEK_SET) < 0 && errno == ESPIPE, "lseek");
	CHECK(pwrite(fd, "x", 1, 0) < 0 && errno == ESPIPE, "pwrite");
	close(fd);
}

static short revents(int fd)
{
	struct pollfd p = { .fd = fd, .events = POLLIN | POLLOUT };

	CHECK(poll(&p, 1, 0) >= 0, "poll");
	return p.revents;
}

static void test_poll(void)
{
	int fd = open_q(O_NONBLOCK);
	unsigned int i, cap = stats(fd).capacity;

	CHECK(revents(fd) == POLLOUT, "empty: writable only, got %#x", revents(fd));
	put(fd, "m");
	CHECK(revents(fd) == (POLLIN | POLLOUT), "both, got %#x", revents(fd));
	for (i = 1; i < cap; i++)
		put(fd, "m");
	CHECK(revents(fd) == POLLIN, "full: readable only, got %#x", revents(fd));
	drain(fd);
	close(fd);
}

/* A blocked reader sleeps (does not spin) and wakes when a message comes. */
static void test_blocking_read_wakes(void)
{
	int fd = open_q(0);
	char buf[16];
	double t0 = now();
	pid_t pid = fork();

	if (pid == 0) {
		usleep(200 * 1000);
		put(fd, "late");
		_exit(0);
	}
	CHECK(read(fd, buf, sizeof(buf)) == 4 && !memcmp(buf, "late", 4), "woken");
	CHECK(now() - t0 >= 0.15, "returned too early: %.3fs", now() - t0);
	waitpid(pid, NULL, 0);
	close(fd);
}

static void test_blocking_write_wakes(void)
{
	int fd = open_q(0);
	unsigned int i, cap = stats(fd).capacity;
	double t0;
	pid_t pid;

	for (i = 0; i < cap; i++)
		put(fd, "m");
	t0 = now();
	pid = fork();
	if (pid == 0) {
		char buf[16];

		usleep(200 * 1000);
		if (read(fd, buf, sizeof(buf)) != 1)
			_exit(1);
		_exit(0);
	}
	CHECK(write(fd, "n", 1) == 1, "blocked write went through");
	CHECK(now() - t0 >= 0.15, "returned too early: %.3fs", now() - t0);
	waitpid(pid, NULL, 0);
	drain(fd);
	close(fd);
}

static void on_alarm(int sig) { (void)sig; }

/* A signal ends the sleep: EINTR without SA_RESTART. */
static void test_signal_interrupts(void)
{
	struct sigaction sa = { .sa_handler = on_alarm }; /* no SA_RESTART */
	int fd = open_q(0);
	char buf[16];

	sigaction(SIGALRM, &sa, NULL);
	alarm(1);
	CHECK(read(fd, buf, sizeof(buf)) < 0 && errno == EINTR, "read EINTR");
	sigaction(SIGALRM, &(struct sigaction){ .sa_handler = SIG_DFL }, NULL);
	close(fd);
}

static void test_stats_and_bad_pointers(void)
{
	int fd = open_q(O_NONBLOCK);
	struct loopq_stats st;
	char buf[16];

	ioctl(fd, LOOPQ_IOC_PURGE); /* root: allowed; start from zero */
	put(fd, "hello");
	put(fd, "hi");
	CHECK(read(fd, buf, sizeof(buf)) == 5, "read");
	st = stats(fd);
	CHECK(st.messages == 1 && st.bytes == 2 && st.enqueued == 2 && st.dequeued == 1,
	      "stats %llu %llu %llu %llu", (unsigned long long)st.messages,
	      (unsigned long long)st.bytes, (unsigned long long)st.enqueued,
	      (unsigned long long)st.dequeued);

	/*
	 * A bad pointer is EFAULT, and changes nothing. "Bad" = a page that
	 * was mapped and then unmapped: copy_to_user/copy_from_user fault
	 * there and the kernel turns the fault into EFAULT, no oops.
	 */
	void *bad = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);

	munmap(bad, 4096);
	CHECK(read(fd, bad, 16) < 0 && errno == EFAULT, "read to bad pointer");
	CHECK(stats(fd).messages == 1, "message kept after EFAULT");
	CHECK(write(fd, bad, 16) < 0 && errno == EFAULT, "write from bad pointer");
	CHECK(stats(fd).messages == 1, "nothing enqueued after EFAULT");
	CHECK(ioctl(fd, LOOPQ_IOC_STATS, bad) < 0 && errno == EFAULT, "stats to bad pointer");
	CHECK(ioctl(fd, _IO('q', 99)) < 0 && errno == ENOTTY, "unknown ioctl");
	drain(fd);
	close(fd);
}

/* Purge needs CAP_SYS_ADMIN: a process without it is refused. */
static void test_purge_needs_cap(void)
{
	int fd = open_q(O_NONBLOCK);
	pid_t pid;
	int status;

	put(fd, "keep");
	pid = fork();
	if (pid == 0) {
		/* nobody: no capabilities left after setuid from root */
		if (setgid(65534) || setuid(65534))
			_exit(3);
		if (ioctl(fd, LOOPQ_IOC_PURGE) == 0)
			_exit(1);
		_exit(errno == EPERM ? 0 : 2);
	}
	waitpid(pid, &status, 0);
	CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0, "child status %d", status);
	CHECK(stats(fd).messages == 1, "still there");
	CHECK(ioctl(fd, LOOPQ_IOC_PURGE) == 0, "root purges");
	CHECK(stats(fd).messages == 0 && stats(fd).enqueued == 0, "purged");
	close(fd);
}

static void test_epoll_from_another_process(void)
{
	int fd = open_q(O_NONBLOCK);
	int ep = epoll_create1(0);
	struct epoll_event ev = { .events = EPOLLIN };
	pid_t pid;

	epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev);
	pid = fork();
	if (pid == 0) {
		usleep(100 * 1000);
		put(fd, "ping");
		_exit(0);
	}
	CHECK(epoll_wait(ep, &ev, 1, 3000) == 1 && (ev.events & EPOLLIN), "epoll woke");
	waitpid(pid, NULL, 0);
	drain(fd);
	close(ep);
	close(fd);
}

/*
 * Many writers and readers at once, through a queue far smaller than the
 * traffic, so everyone blocks often. Every message must arrive exactly
 * once, and each writer's messages in the order it sent them.
 */
#define WRITERS 4
#define READERS 4
#define PER_WRITER 20000

struct shared {
	uint32_t seen[WRITERS][PER_WRITER];
	uint32_t out_of_order;
	uint32_t garbage;
};

static void test_many_writers_and_readers(void)
{
	struct shared *sh = mmap(NULL, sizeof(*sh), PROT_READ | PROT_WRITE,
				 MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	pid_t pids[WRITERS + READERS];
	int i, w, s, fd = open_q(0);

	CHECK(sh != MAP_FAILED, "mmap");
	for (i = 0; i < READERS; i++) {
		pids[i] = fork();
		if (pids[i] == 0) {
			int last[WRITERS];
			char buf[64];
			ssize_t n;

			for (w = 0; w < WRITERS; w++)
				last[w] = -1;
			while ((n = read(fd, buf, sizeof(buf) - 1)) > 0) {
				buf[n] = 0;
				if (!strcmp(buf, "stop"))
					break;
				if (sscanf(buf, "%d:%d", &w, &s) != 2 || w < 0 || w >= WRITERS ||
				    s < 0 || s >= PER_WRITER) {
					__atomic_add_fetch(&sh->garbage, 1, __ATOMIC_RELAXED);
					continue;
				}
				/* The queue is FIFO: any one reader sees a writer's order. */
				if (s <= last[w])
					__atomic_add_fetch(&sh->out_of_order, 1, __ATOMIC_RELAXED);
				last[w] = s;
				__atomic_add_fetch(&sh->seen[w][s], 1, __ATOMIC_RELAXED);
			}
			_exit(0);
		}
	}
	for (w = 0; w < WRITERS; w++) {
		pids[READERS + w] = fork();
		if (pids[READERS + w] == 0) {
			char buf[64];

			for (s = 0; s < PER_WRITER; s++) {
				int n = snprintf(buf, sizeof(buf), "%d:%d", w, s);

				if (write(fd, buf, n) != n)
					_exit(1);
			}
			_exit(0);
		}
	}
	for (w = 0; w < WRITERS; w++) {
		int status;

		waitpid(pids[READERS + w], &status, 0);
		CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0, "writer %d", w);
	}
	for (i = 0; i < READERS; i++)
		put(fd, "stop");
	for (i = 0; i < READERS; i++)
		waitpid(pids[i], NULL, 0);

	{
		long missing = 0, twice = 0;

		for (w = 0; w < WRITERS; w++)
			for (s = 0; s < PER_WRITER; s++) {
				missing += sh->seen[w][s] == 0;
				twice += sh->seen[w][s] > 1;
			}
		CHECK(missing == 0 && twice == 0, "missing %ld, twice %ld", missing, twice);
	}
	CHECK(sh->out_of_order == 0, "out of order %u", sh->out_of_order);
	CHECK(sh->garbage == 0, "garbage %u", sh->garbage);
	CHECK(stats(fd).messages == 0, "queue empty after");
	munmap(sh, sizeof(*sh));
	close(fd);
}

int main(void)
{
	struct { const char *name; void (*fn)(void); } tests[] = {
		{ "order_and_boundaries", test_order_and_boundaries },
		{ "sizes", test_sizes },
		{ "nonblocking_empty_and_full", test_nonblocking_empty_and_full },
		{ "no_seek", test_no_seek },
		{ "poll", test_poll },
		{ "blocking_read_wakes", test_blocking_read_wakes },
		{ "blocking_write_wakes", test_blocking_write_wakes },
		{ "signal_interrupts", test_signal_interrupts },
		{ "stats_and_bad_pointers", test_stats_and_bad_pointers },
		{ "purge_needs_cap", test_purge_needs_cap },
		{ "epoll_from_another_process", test_epoll_from_another_process },
		{ "many_writers_and_readers", test_many_writers_and_readers },
	};
	unsigned int i;

	setvbuf(stdout, NULL, _IONBF, 0);
	for (i = 0; i < sizeof(tests) / sizeof(tests[0]); i++) {
		int before = failures;
		double t0 = now();

		tests[i].fn();
		printf("%-30s %s  %.2fs\n", tests[i].name,
		       failures == before ? "ok" : "FAILED", now() - t0);
	}
	if (failures) {
		printf("%d FAILURE(S)\n", failures);
		return 1;
	}
	printf("ALL PASSED\n");
	return 0;
}
