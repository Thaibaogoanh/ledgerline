// SPDX-License-Identifier: GPL-2.0
/*
 * fsynclat: fsync()/fdatasync() latency from eBPF programs on the syscall
 * tracepoints, loaded with bpf(2) directly. See fsynclat.h and
 * docs/kernel/03-ebpf-fsync-latency.md.
 *
 * Four programs, one per tracepoint:
 *   sys_enter_fsync, sys_enter_fdatasync: if the process passes the filter,
 *     remember (now, fd, op) under the thread's pid_tgid in "start".
 *   sys_exit_fsync, sys_exit_fdatasync: take that entry out, add the
 *     latency to a log2 histogram in the per-CPU "stats" array, and if the
 *     call was slow enough, write an fl_event to the "events" ring buffer.
 *
 * With fl_config.pwrite, two more on sys_enter/exit_pwrite64, and a shared
 * (not per-CPU) "sync" array: fsync/fdatasync calls running, and begun so
 * far, updated with atomic adds by the sync programs. A pwrite is
 * FL_PWRITE_SYNC if a sync was running when it began, or the "begun" count
 * moved before it ended.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <linux/bpf.h>
#include <linux/perf_event.h>

#define ARRAY_SIZE(a) (sizeof(a) / sizeof((a)[0]))

#include "fsynclat.h"

/* ---- A small BPF assembler ------------------------------------------ */

#define INSN(c, d, s, o, i) \
	((struct bpf_insn){ .code = (c), .dst_reg = (d), .src_reg = (s), .off = (o), .imm = (i) })
#define MOV_IMM(d, i)	INSN(BPF_ALU64 | BPF_MOV | BPF_K, d, 0, 0, i)
#define MOV_REG(d, s)	INSN(BPF_ALU64 | BPF_MOV | BPF_X, d, s, 0, 0)
#define ALU_IMM(op, d, i) INSN(BPF_ALU64 | (op) | BPF_K, d, 0, 0, i)
#define ALU_REG(op, d, s) INSN(BPF_ALU64 | (op) | BPF_X, d, s, 0, 0)
#define LDX(sz, d, s, o) INSN(BPF_LDX | (sz) | BPF_MEM, d, s, o, 0)
#define STX(sz, d, s, o) INSN(BPF_STX | (sz) | BPF_MEM, d, s, o, 0)
#define ST(sz, d, o, i)	INSN(BPF_ST | (sz) | BPF_MEM, d, 0, o, i)
#define CALL(f)		INSN(BPF_JMP | BPF_CALL, 0, 0, 0, f)
#define EXIT()		INSN(BPF_JMP | BPF_EXIT, 0, 0, 0, 0)
/* *(u64 *)(d + o) += s, atomically: other CPUs update the same value. */
#define ATOMIC_ADD(d, s, o) INSN(BPF_STX | BPF_DW | BPF_ATOMIC, d, s, o, BPF_ADD)

enum { R0, R1, R2, R3, R4, R5, R6, R7, R8, R9, R10 };

#define MAX_INSNS 512
#define MAX_LABELS 64

struct prog {
	struct bpf_insn insn[MAX_INSNS];
	int n;
	int label[MAX_LABELS];
	int labels;
	struct { int at, label; } fix[MAX_LABELS];
	int fixes;
	int overflow;
};

static void emit(struct prog *p, struct bpf_insn i)
{
	if (p->n >= MAX_INSNS) {
		p->overflow = 1;
		return;
	}
	p->insn[p->n++] = i;
}

static int new_label(struct prog *p)
{
	if (p->labels >= MAX_LABELS) {
		p->overflow = 1;
		return 0;
	}
	p->label[p->labels] = -1;
	return p->labels++;
}

static void here(struct prog *p, int l)
{
	p->label[l] = p->n;
}

/* A jump (its off is filled in by finish()) to label l. */
static void jump(struct prog *p, struct bpf_insn j, int l)
{
	if (p->fixes >= MAX_LABELS) {
		p->overflow = 1;
		return;
	}
	p->fix[p->fixes].at = p->n;
	p->fix[p->fixes++].label = l;
	emit(p, j);
}

#define JMP_IMM(op, d, i) INSN(BPF_JMP | (op) | BPF_K, d, 0, 0, i)
#define JMP_REG(op, d, s) INSN(BPF_JMP | (op) | BPF_X, d, s, 0, 0)
#define JA()		INSN(BPF_JMP | BPF_JA, 0, 0, 0, 0)

/* dst = the address of map fd (the loader turns it into a map pointer). */
static void ld_map(struct prog *p, int dst, int fd)
{
	emit(p, INSN(BPF_LD | BPF_DW | BPF_IMM, dst, BPF_PSEUDO_MAP_FD, 0, fd));
	emit(p, INSN(0, 0, 0, 0, 0));
}

static int finish(struct prog *p)
{
	int i;

	for (i = 0; i < p->fixes; i++) {
		int to = p->label[p->fix[i].label];

		if (to < 0)
			p->overflow = 1;
		else
			p->insn[p->fix[i].at].off = to - p->fix[i].at - 1;
	}
	if (p->overflow) {
		errno = E2BIG;
		return -1;
	}
	return 0;
}

/* ---- The programs ---------------------------------------------------- */

/* The config map's value, as the programs read it. */
struct fl_kcfg {
	uint32_t tgid;
	uint32_t pad;
	uint64_t min_ns;
};

/* Stack slots (offsets from r10, the frame pointer). */
#define S_TS	(-24)	/* enter: the value of "start": ts, */
#define S_FDOP	(-16)	/*   then fd | op << 32, */
#define S_SEQ	(-8)	/*   then syncs begun (pwrite; 0 for a sync) */
#define S_KEY	(-32)	/* enter: pid_tgid, key of "start" */
#define X_START	(-16)	/* exit: the entry's ts and fd_op, copied before */
#define X_FDOP	(-24)	/*   the entry is deleted */
#define S_SLOT	(-36)	/* u32 key of "stats" */
#define S_CFG	(-40)	/* u32 key of "config" */
#define S_XKEY	(-8)	/* exit: pid_tgid, key of "start" */
#define X_SEQ	(-48)	/* exit: the entry's syncs begun */

/* "sync" map value: syncs running, syncs begun. */
#define SYNC_RUNNING	0
#define SYNC_BEGUN	8

struct maps {
	int config, start, stats, events, sync;
};

/* r0 = &sync[0], or jump to out (never, for an array). Uses r1-r5. */
static void lookup_sync(struct prog *p, const struct maps *m, int out)
{
	emit(p, ST(BPF_W, R10, S_CFG, 0));
	emit(p, MOV_REG(R2, R10));
	emit(p, ALU_IMM(BPF_ADD, R2, S_CFG));
	ld_map(p, R1, m->sync);
	emit(p, CALL(BPF_FUNC_map_lookup_elem));
	jump(p, JMP_IMM(BPF_JEQ, R0, 0), out);
}

/*
 * stats[slot] += val, on this CPU. slot is a register (slot_reg) or an
 * immediate; val a register (val_reg) or an immediate. Uses r0-r5.
 */
static void add_stat(struct prog *p, const struct maps *m, int slot_reg,
		     int slot, int val_reg, int val)
{
	int skip = new_label(p);

	if (slot_reg)
		emit(p, STX(BPF_W, R10, slot_reg, S_SLOT));
	else
		emit(p, ST(BPF_W, R10, S_SLOT, slot));
	emit(p, MOV_REG(R2, R10));
	emit(p, ALU_IMM(BPF_ADD, R2, S_SLOT));
	ld_map(p, R1, m->stats);
	emit(p, CALL(BPF_FUNC_map_lookup_elem));
	jump(p, JMP_IMM(BPF_JEQ, R0, 0), skip);
	emit(p, LDX(BPF_DW, R1, R0, 0));
	if (val_reg)
		emit(p, ALU_REG(BPF_ADD, R1, val_reg));
	else
		emit(p, ALU_IMM(BPF_ADD, R1, val));
	emit(p, STX(BPF_DW, R0, R1, 0));
	here(p, skip);
}

/* r0 = &config[0], or jump to out if the lookup fails (never, for an array). */
static void lookup_config(struct prog *p, const struct maps *m, int out, int checked)
{
	emit(p, ST(BPF_W, R10, S_CFG, 0));
	emit(p, MOV_REG(R2, R10));
	emit(p, ALU_IMM(BPF_ADD, R2, S_CFG));
	ld_map(p, R1, m->config);
	emit(p, CALL(BPF_FUNC_map_lookup_elem));
	if (checked)
		jump(p, JMP_IMM(BPF_JEQ, R0, 0), out);
}

/* Load a tracepoint field at off of size 4 or 8 into dst, zero-extended. */
static void ld_field(struct prog *p, int dst, int off, int size)
{
	emit(p, LDX(size == 8 ? BPF_DW : BPF_W, dst, R6, off));
}

/*
 * The enter program for op (FL_FSYNC, FL_FDATASYNC or FL_PWRITE). variant 1
 * drops the NULL check of the config lookup (the verifier rejects it);
 * variant 3 reads a stack slot before writing it (rejected, unless the
 * loader has CAP_PERFMON).
 */
static int enter_prog(struct prog *p, const struct maps *m, int op,
		      int fd_off, int fd_size, int variant)
{
	int out = new_label(p), track = new_label(p);

	emit(p, MOV_REG(R6, R1));
	emit(p, CALL(BPF_FUNC_get_current_pid_tgid));
	emit(p, MOV_REG(R7, R0));
	lookup_config(p, m, out, variant != 1);
	emit(p, LDX(BPF_W, R1, R0, offsetof(struct fl_kcfg, tgid)));
	jump(p, JMP_IMM(BPF_JEQ, R1, 0), track);
	emit(p, MOV_REG(R2, R7));
	emit(p, ALU_IMM(BPF_RSH, R2, 32));
	jump(p, JMP_REG(BPF_JNE, R1, R2), out);
	here(p, track);
	/* r8 = the op to record; S_SEQ = syncs begun so far (pwrite only). */
	emit(p, MOV_IMM(R8, op));
	emit(p, ST(BPF_DW, R10, S_SEQ, 0));
	if (op == FL_PWRITE) {
		int idle = new_label(p);

		lookup_sync(p, m, out);
		emit(p, LDX(BPF_DW, R1, R0, SYNC_BEGUN));
		emit(p, STX(BPF_DW, R10, R1, S_SEQ));
		emit(p, LDX(BPF_DW, R1, R0, SYNC_RUNNING));
		jump(p, JMP_IMM(BPF_JEQ, R1, 0), idle);
		emit(p, MOV_IMM(R8, FL_PWRITE_SYNC));
		here(p, idle);
	}
	emit(p, CALL(BPF_FUNC_ktime_get_ns));
	emit(p, STX(BPF_DW, R10, R0, S_TS));
	ld_field(p, R1, fd_off, fd_size);
	/*
	 * fd in the low 32 bits, op above. The record holds the whole
	 * register: a raw syscall(SYS_fsync, fd | junk << 32) is fsync(fd) to
	 * the kernel (the argument is an unsigned int), so drop the junk.
	 */
	emit(p, ALU_IMM(BPF_LSH, R1, 32));
	emit(p, ALU_IMM(BPF_RSH, R1, 32));
	emit(p, MOV_REG(R2, R8));
	emit(p, ALU_IMM(BPF_LSH, R2, 32));
	emit(p, ALU_REG(BPF_OR, R1, R2));
	emit(p, STX(BPF_DW, R10, R1, S_FDOP));
	if (variant == 3)
		emit(p, LDX(BPF_DW, R7, R10, -48));
	emit(p, STX(BPF_DW, R10, R7, S_KEY));
	ld_map(p, R1, m->start);
	emit(p, MOV_REG(R2, R10));
	emit(p, ALU_IMM(BPF_ADD, R2, S_KEY));
	emit(p, MOV_REG(R3, R10));
	emit(p, ALU_IMM(BPF_ADD, R3, S_TS));
	emit(p, MOV_IMM(R4, BPF_ANY));
	emit(p, CALL(BPF_FUNC_map_update_elem));
	{
		int full = new_label(p);

		jump(p, JMP_IMM(BPF_JNE, R0, 0), full);
		if (op != FL_PWRITE) {
			/*
			 * Tracked: count it as running until its exit finds
			 * the entry. Untracked syncs are not counted at all,
			 * so the count cannot drift.
			 */
			lookup_sync(p, m, out);
			emit(p, MOV_IMM(R1, 1));
			emit(p, ATOMIC_ADD(R0, R1, SYNC_RUNNING));
			emit(p, ATOMIC_ADD(R0, R1, SYNC_BEGUN));
		}
		jump(p, JA(), out);
		here(p, full);
	}
	/* "start" is full: this call is not measured, but it is counted. */
	add_stat(p, m, 0, FL_UNTRACKED, 0, 1);
	here(p, out);
	emit(p, MOV_IMM(R0, 0));
	emit(p, EXIT());
	return finish(p);
}

/*
 * The exit program of a sync (pwrite 0) or of pwrite64 (pwrite 1).
 * variant 2 never submits the record it reserved: the verifier rejects it.
 */
static int exit_prog(struct prog *p, const struct maps *m, int ret_off, int ret_size,
		     int pwrite, int variant)
{
	int out = new_label(p), noerr = new_label(p), got = new_label(p);
	static const int shifts[] = { 32, 16, 8, 4, 2, 1 };
	size_t i;

	emit(p, MOV_REG(R6, R1));
	emit(p, CALL(BPF_FUNC_get_current_pid_tgid));
	emit(p, MOV_REG(R7, R0));
	emit(p, STX(BPF_DW, R10, R7, S_XKEY));
	ld_map(p, R1, m->start);
	emit(p, MOV_REG(R2, R10));
	emit(p, ALU_IMM(BPF_ADD, R2, S_XKEY));
	emit(p, CALL(BPF_FUNC_map_lookup_elem));
	/* No entry: filtered out, untracked, or begun before we attached. */
	jump(p, JMP_IMM(BPF_JEQ, R0, 0), out);
	emit(p, LDX(BPF_DW, R1, R0, 0));
	emit(p, STX(BPF_DW, R10, R1, X_START));
	emit(p, LDX(BPF_DW, R1, R0, 8));
	emit(p, STX(BPF_DW, R10, R1, X_FDOP));
	emit(p, LDX(BPF_DW, R1, R0, 16));
	emit(p, STX(BPF_DW, R10, R1, X_SEQ));
	ld_map(p, R1, m->start);
	emit(p, MOV_REG(R2, R10));
	emit(p, ALU_IMM(BPF_ADD, R2, S_XKEY));
	emit(p, CALL(BPF_FUNC_map_delete_elem));
	if (pwrite) {
		/* A sync began since: this pwrite overlapped it. */
		int same = new_label(p);

		lookup_sync(p, m, same);
		emit(p, LDX(BPF_DW, R1, R0, SYNC_BEGUN));
		emit(p, LDX(BPF_DW, R2, R10, X_SEQ));
		jump(p, JMP_REG(BPF_JEQ, R1, R2), same);
		emit(p, LDX(BPF_DW, R1, R10, X_FDOP));
		emit(p, ALU_IMM(BPF_LSH, R1, 32));	/* keep the fd */
		emit(p, ALU_IMM(BPF_RSH, R1, 32));
		emit(p, MOV_IMM(R2, FL_PWRITE_SYNC));
		emit(p, ALU_IMM(BPF_LSH, R2, 32));
		emit(p, ALU_REG(BPF_OR, R1, R2));
		emit(p, STX(BPF_DW, R10, R1, X_FDOP));
		here(p, same);
	} else {
		int gone = new_label(p);

		lookup_sync(p, m, gone);
		emit(p, MOV_IMM(R1, -1));
		emit(p, ATOMIC_ADD(R0, R1, SYNC_RUNNING));
		here(p, gone);
	}
	emit(p, CALL(BPF_FUNC_ktime_get_ns));
	emit(p, LDX(BPF_DW, R1, R10, X_START));
	emit(p, ALU_REG(BPF_SUB, R0, R1));
	emit(p, MOV_REG(R9, R0));			/* r9 = latency */
	ld_field(p, R8, ret_off, ret_size);		/* r8 = return value (a long) */

	/* r2 = floor(log2(latency)), 0 for 0: binary search, no loop. */
	emit(p, MOV_REG(R1, R9));
	emit(p, MOV_IMM(R2, 0));
	for (i = 0; i < ARRAY_SIZE(shifts); i++) {
		int next = new_label(p);

		emit(p, MOV_REG(R3, R1));
		emit(p, ALU_IMM(BPF_RSH, R3, shifts[i]));
		jump(p, JMP_IMM(BPF_JEQ, R3, 0), next);
		emit(p, MOV_REG(R1, R3));
		emit(p, ALU_IMM(BPF_ADD, R2, shifts[i]));
		here(p, next);
	}
	/* stats[op * FL_BUCKETS + slot] += 1; stats[FL_NS + op] += latency. */
	emit(p, LDX(BPF_DW, R3, R10, X_FDOP));
	emit(p, ALU_IMM(BPF_RSH, R3, 32));
	emit(p, ALU_IMM(BPF_LSH, R3, 6));
	emit(p, ALU_REG(BPF_ADD, R3, R2));
	add_stat(p, m, R3, 0, 0, 1);
	emit(p, LDX(BPF_DW, R3, R10, X_FDOP));
	emit(p, ALU_IMM(BPF_RSH, R3, 32));
	emit(p, ALU_IMM(BPF_ADD, R3, FL_NS));
	add_stat(p, m, R3, 0, R9, 0);
	jump(p, JMP_IMM(BPF_JSGE, R8, 0), noerr);
	add_stat(p, m, 0, FL_ERRORS, 0, 1);
	here(p, noerr);

	/* Slow enough to report? */
	lookup_config(p, m, out, 1);
	emit(p, LDX(BPF_DW, R1, R0, offsetof(struct fl_kcfg, min_ns)));
	jump(p, JMP_REG(BPF_JLT, R9, R1), out);
	ld_map(p, R1, m->events);
	emit(p, MOV_IMM(R2, sizeof(struct fl_event)));
	emit(p, MOV_IMM(R3, 0));
	emit(p, CALL(BPF_FUNC_ringbuf_reserve));
	jump(p, JMP_IMM(BPF_JNE, R0, 0), got);
	add_stat(p, m, 0, FL_DROPPED, 0, 1);
	jump(p, JA(), out);
	here(p, got);
	emit(p, MOV_REG(R6, R0));
	emit(p, STX(BPF_DW, R6, R9, offsetof(struct fl_event, lat_ns)));
	emit(p, STX(BPF_DW, R6, R8, offsetof(struct fl_event, ret)));
	emit(p, STX(BPF_DW, R6, R7, offsetof(struct fl_event, pid_tgid)));
	/* fd and op: the low and high words of fd_op (little-endian). */
	emit(p, LDX(BPF_DW, R1, R10, X_FDOP));
	emit(p, STX(BPF_DW, R6, R1, offsetof(struct fl_event, fd)));
	emit(p, MOV_REG(R1, R6));
	emit(p, ALU_IMM(BPF_ADD, R1, offsetof(struct fl_event, comm)));
	emit(p, MOV_IMM(R2, sizeof(((struct fl_event *)0)->comm)));
	emit(p, CALL(BPF_FUNC_get_current_comm));
	if (variant != 2) {
		emit(p, MOV_REG(R1, R6));
		emit(p, MOV_IMM(R2, 0));
		emit(p, CALL(BPF_FUNC_ringbuf_submit));
	}
	here(p, out);
	emit(p, MOV_IMM(R0, 0));
	emit(p, EXIT());
	return finish(p);
}

/* ---- bpf(2), perf_event_open(2), tracefs ----------------------------- */

static long sys_bpf(int cmd, union bpf_attr *attr)
{
	return syscall(__NR_bpf, cmd, attr, sizeof(*attr));
}

static int map_create(enum bpf_map_type type, const char *name, unsigned int key,
		      unsigned int value, unsigned int entries)
{
	union bpf_attr a;

	memset(&a, 0, sizeof(a));
	a.map_type = type;
	a.key_size = key;
	a.value_size = value;
	a.max_entries = entries;
	snprintf(a.map_name, sizeof(a.map_name), "%s", name);
	return sys_bpf(BPF_MAP_CREATE, &a);
}

static int map_update(int fd, const void *key, const void *value)
{
	union bpf_attr a;

	memset(&a, 0, sizeof(a));
	a.map_fd = fd;
	a.key = (uintptr_t)key;
	a.value = (uintptr_t)value;
	a.flags = BPF_ANY;
	return sys_bpf(BPF_MAP_UPDATE_ELEM, &a);
}

static int map_lookup(int fd, const void *key, void *value)
{
	union bpf_attr a;

	memset(&a, 0, sizeof(a));
	a.map_fd = fd;
	a.key = (uintptr_t)key;
	a.value = (uintptr_t)value;
	return sys_bpf(BPF_MAP_LOOKUP_ELEM, &a);
}

static int prog_load(const struct prog *p, char *log, size_t log_size)
{
	union bpf_attr a;

	memset(&a, 0, sizeof(a));
	a.prog_type = BPF_PROG_TYPE_TRACEPOINT;
	a.insns = (uintptr_t)p->insn;
	a.insn_cnt = p->n;
	/* GPL: bpf_get_current_comm and the tracing helpers require it. */
	a.license = (uintptr_t)"GPL";
	if (log && log_size) {
		log[0] = 0;
		a.log_level = 1;
		a.log_buf = (uintptr_t)log;
		a.log_size = log_size;
	}
	return sys_bpf(BPF_PROG_LOAD, &a);
}

/* Load; on failure load again with a log, print it, keep the errno. */
static int prog_load_or_log(const struct prog *p, const char *what)
{
	static char log[1 << 20];
	int fd = prog_load(p, NULL, 0), err;

	if (fd >= 0)
		return fd;
	err = errno;
	if (prog_load(p, log, sizeof(log)) < 0)
		fprintf(stderr, "fsynclat: %s rejected: %s\n%s\n", what, strerror(err), log);
	errno = err;
	return -1;
}

static int read_file(const char *path, char *buf, size_t size)
{
	int fd = open(path, O_RDONLY | O_CLOEXEC);
	ssize_t n, got = 0;

	if (fd < 0)
		return -1;
	while ((size_t)got < size - 1 && (n = read(fd, buf + got, size - 1 - got)) > 0)
		got += n;
	close(fd);
	if (n < 0)
		return -1;
	buf[got] = 0;
	return 0;
}

static const char *const tracefs[] = {
	"/sys/kernel/tracing", "/sys/kernel/debug/tracing",
};

static int event_file(const char *event, const char *file, char *buf, size_t size)
{
	char path[256];
	size_t i;

	for (i = 0; i < ARRAY_SIZE(tracefs); i++) {
		snprintf(path, sizeof(path), "%s/events/syscalls/%s/%s", tracefs[i], event, file);
		if (read_file(path, buf, size) == 0)
			return 0;
	}
	return -1;
}

/*
 * Offset and size of field name in a tracepoint's record, from its format
 * file ("field:unsigned int fd;	offset:16;	size:8;	signed:0;"),
 * instead of trusting a layout that changes between kernels.
 */
static int field_of(const char *event, const char *name, int *off, int *size)
{
	char buf[4096], *line, *save;

	if (event_file(event, "format", buf, sizeof(buf)) < 0)
		return -1;
	for (line = strtok_r(buf, "\n", &save); line; line = strtok_r(NULL, "\n", &save)) {
		char *f = strstr(line, "field:"), *semi = f ? strchr(f, ';') : NULL, *id;
		size_t n = strlen(name);

		if (!semi)
			continue;
		id = semi - n;
		if (id <= f || memcmp(id, name, n) || (id[-1] != ' ' && id[-1] != '*'))
			continue;
		/* A space in a scanf format matches any run of whitespace. */
		if (sscanf(semi, "; offset:%d; size:%d;", off, size) == 2)
			return (*size == 4 || *size == 8) ? 0 : (errno = ENOTSUP, -1);
	}
	errno = ENOENT;
	return -1;
}

static int attach(int prog, const char *event)
{
	struct perf_event_attr a;
	char buf[32];
	int fd;

	if (event_file(event, "id", buf, sizeof(buf)) < 0)
		return -1;
	memset(&a, 0, sizeof(a));
	a.type = PERF_TYPE_TRACEPOINT;
	a.size = sizeof(a);
	a.config = strtoull(buf, NULL, 10);
	a.sample_period = 1;
	/*
	 * pid -1, cpu 0 as libbpf does: the program is attached to the
	 * tracepoint itself, and runs on every CPU that hits it.
	 */
	fd = syscall(__NR_perf_event_open, &a, -1, 0, -1, PERF_FLAG_FD_CLOEXEC);
	if (fd < 0)
		return -1;
	if (ioctl(fd, PERF_EVENT_IOC_SET_BPF, prog) < 0 ||
	    ioctl(fd, PERF_EVENT_IOC_ENABLE, 0) < 0) {
		int err = errno;

		close(fd);
		errno = err;
		return -1;
	}
	return fd;
}

static int possible_cpus(void)
{
	char buf[128], *s = buf;
	int n = 0;

	if (read_file("/sys/devices/system/cpu/possible", buf, sizeof(buf)) < 0)
		return -1;
	/* "0-3", "0,2-5", "0". */
	while (*s && *s != '\n') {
		char *end;
		long a = strtol(s, &end, 10), b = a;

		if (*end == '-')
			b = strtol(end + 1, &end, 10);
		n = b + 1 > n ? b + 1 : n;
		s = *end == ',' ? end + 1 : end;
	}
	return n;
}

/* ---- The library ----------------------------------------------------- */

#define MAX_PROGS 6

struct fl {
	struct maps m;
	int prog[MAX_PROGS], perf[MAX_PROGS];
	int nprog;
	int epoll;
	int cpus;
	size_t rb_size, page;
	void *cons, *prod;	/* consumer page; producer page + data twice */
};

/* Enter programs at even indexes, the matching exit right after. */
static const char *const events[MAX_PROGS] = {
	"sys_enter_fsync", "sys_exit_fsync", "sys_enter_fdatasync", "sys_exit_fdatasync",
	"sys_enter_pwrite64", "sys_exit_pwrite64",
};

static int make_maps(struct maps *m, const struct fl_config *cfg, size_t rb_size)
{
	unsigned int inflight = cfg && cfg->max_inflight ? cfg->max_inflight : 10240;

	m->config = map_create(BPF_MAP_TYPE_ARRAY, "fl_config", 4, sizeof(struct fl_kcfg), 1);
	m->start = map_create(BPF_MAP_TYPE_HASH, "fl_start", 8, 24, inflight);
	m->sync = map_create(BPF_MAP_TYPE_ARRAY, "fl_sync", 4, 16, 1);
	m->stats = map_create(BPF_MAP_TYPE_PERCPU_ARRAY, "fl_stats", 4, 8, FL_SLOTS);
	m->events = rb_size ? map_create(BPF_MAP_TYPE_RINGBUF, "fl_events", 0, 0, rb_size) : -1;
	if (m->config < 0 || m->start < 0 || m->stats < 0 || m->sync < 0 ||
	    (rb_size && m->events < 0))
		return -1;
	return 0;
}

static void close_maps(struct maps *m)
{
	int *fds[] = { &m->config, &m->start, &m->stats, &m->events, &m->sync };
	size_t i;

	for (i = 0; i < ARRAY_SIZE(fds); i++) {
		if (*fds[i] >= 0)
			close(*fds[i]);
		*fds[i] = -1;
	}
}

void fl_close(struct fl *fl)
{
	int i;

	if (!fl)
		return;
	for (i = 0; i < MAX_PROGS; i++) {
		if (fl->perf[i] >= 0)
			close(fl->perf[i]);
		if (fl->prog[i] >= 0)
			close(fl->prog[i]);
	}
	if (fl->cons)
		munmap(fl->cons, fl->page);
	if (fl->prod)
		munmap(fl->prod, fl->page + 2 * fl->rb_size);
	if (fl->epoll >= 0)
		close(fl->epoll);
	close_maps(&fl->m);
	free(fl);
}

struct fl *fl_open(const struct fl_config *cfg)
{
	struct fl_kcfg k = { 0 };
	struct epoll_event ev = { .events = EPOLLIN };
	struct fl *fl = calloc(1, sizeof(*fl));
	unsigned int pages = cfg && cfg->ringbuf_pages ? cfg->ringbuf_pages : 64;
	uint32_t zero = 0;
	int i, err;

	if (!fl)
		return NULL;
	for (i = 0; i < MAX_PROGS; i++) {
		fl->prog[i] = -1;
		fl->perf[i] = -1;
	}
	fl->nprog = cfg && cfg->pwrite ? 6 : 4;
	fl->m = (struct maps){ -1, -1, -1, -1, -1 };
	fl->epoll = -1;
	fl->page = sysconf(_SC_PAGESIZE);
	if (pages & (pages - 1)) {
		errno = EINVAL;
		goto fail;
	}
	fl->rb_size = (size_t)pages * fl->page;
	fl->cpus = possible_cpus();
	if (fl->cpus <= 0 || make_maps(&fl->m, cfg, fl->rb_size) < 0)
		goto fail;
	k.tgid = cfg ? cfg->tgid : 0;
	k.min_ns = cfg ? cfg->min_ns : UINT64_MAX;
	if (map_update(fl->m.config, &zero, &k) < 0)
		goto fail;

	for (i = 0; i < fl->nprog; i++) {
		static const int op_of[MAX_PROGS / 2] = { FL_FSYNC, FL_FDATASYNC, FL_PWRITE };
		struct prog *p = calloc(1, sizeof(*p));
		int off, size, r, enter = i % 2 == 0, op = op_of[i / 2];

		if (!p)
			goto fail;
		if (enter)
			r = field_of(events[i], "fd", &off, &size);
		else
			r = field_of(events[i], "ret", &off, &size);
		/* The return value of a system call is a long. */
		if (r == 0 && !enter && size != 8)
			r = (errno = ENOTSUP, -1);
		if (r == 0)
			r = enter ? enter_prog(p, &fl->m, op, off, size, 0)
				  : exit_prog(p, &fl->m, off, size, op == FL_PWRITE, 0);
		if (r == 0)
			fl->prog[i] = prog_load_or_log(p, events[i]);
		free(p);
		if (r < 0 || fl->prog[i] < 0)
			goto fail;
	}
	/*
	 * Exit programs first: an enter without its exit would leak an entry
	 * (and, for a sync, count it as running for ever).
	 */
	for (i = 1; i < fl->nprog; i += 2) {
		fl->perf[i] = attach(fl->prog[i], events[i]);
		if (fl->perf[i] < 0)
			goto fail;
	}
	for (i = 0; i < fl->nprog; i += 2) {
		fl->perf[i] = attach(fl->prog[i], events[i]);
		if (fl->perf[i] < 0)
			goto fail;
	}

	fl->cons = mmap(NULL, fl->page, PROT_READ | PROT_WRITE, MAP_SHARED, fl->m.events, 0);
	if (fl->cons == MAP_FAILED) {
		fl->cons = NULL;
		goto fail;
	}
	/* The data area is mapped twice in a row: a record never wraps. */
	fl->prod = mmap(NULL, fl->page + 2 * fl->rb_size, PROT_READ, MAP_SHARED,
			fl->m.events, fl->page);
	if (fl->prod == MAP_FAILED) {
		fl->prod = NULL;
		goto fail;
	}
	fl->epoll = epoll_create1(EPOLL_CLOEXEC);
	if (fl->epoll < 0 || epoll_ctl(fl->epoll, EPOLL_CTL_ADD, fl->m.events, &ev) < 0)
		goto fail;
	return fl;
fail:
	err = errno;
	fl_close(fl);
	errno = err;
	return NULL;
}

int fl_stats(struct fl *fl, struct fl_stats *out)
{
	uint64_t *v = calloc(fl->cpus, sizeof(uint64_t));
	uint32_t slot;
	int op;

	if (!v)
		return -1;
	memset(out, 0, sizeof(*out));
	for (slot = 0; slot < FL_SLOTS; slot++) {
		uint64_t sum = 0;
		int c;

		if (map_lookup(fl->m.stats, &slot, v) < 0) {
			free(v);
			return -1;
		}
		for (c = 0; c < fl->cpus; c++)
			sum += v[c];
		if (slot < FL_NS)
			out->hist[slot / FL_BUCKETS][slot % FL_BUCKETS] = sum;
		else if (slot < FL_ERRORS)
			out->ns[slot - FL_NS] = sum;
		else if (slot == FL_ERRORS)
			out->errors = sum;
		else if (slot == FL_DROPPED)
			out->dropped = sum;
		else
			out->untracked = sum;
	}
	free(v);
	for (op = 0; op < FL_OPS; op++) {
		int b;

		for (b = 0; b < FL_BUCKETS; b++)
			out->calls[op] += out->hist[op][b];
	}
	return 0;
}

/*
 * Consume every committed record. The producer publishes a record by
 * clearing BUSY in its 8-byte header (release); we read the header with
 * acquire, and hand back the space by storing consumer_pos (release).
 */
static int drain(struct fl *fl, void (*fn)(const struct fl_event *, void *), void *arg)
{
	unsigned long *cons_pos = fl->cons;
	unsigned long *prod_pos = fl->prod;
	char *data = (char *)fl->prod + fl->page;
	unsigned long cons = *cons_pos, prod, mask = fl->rb_size - 1;
	int n = 0;

	prod = __atomic_load_n(prod_pos, __ATOMIC_ACQUIRE);
	while (cons < prod) {
		uint32_t *hdr = (uint32_t *)(data + (cons & mask));
		uint32_t len = __atomic_load_n(hdr, __ATOMIC_ACQUIRE);

		if (len & BPF_RINGBUF_BUSY_BIT)
			break;
		if (!(len & BPF_RINGBUF_DISCARD_BIT)) {
			struct fl_event e;

			memcpy(&e, (char *)hdr + BPF_RINGBUF_HDR_SZ, sizeof(e));
			if (fn)
				fn(&e, arg);
			n++;
		}
		len &= ~BPF_RINGBUF_DISCARD_BIT;
		cons += (len + BPF_RINGBUF_HDR_SZ + 7) & ~7UL;
		__atomic_store_n(cons_pos, cons, __ATOMIC_RELEASE);
	}
	return n;
}

int fl_poll(struct fl *fl, int timeout_ms,
	    void (*fn)(const struct fl_event *, void *), void *arg)
{
	struct epoll_event ev;
	int n = drain(fl, fn, arg);

	if (n || !timeout_ms)
		return n;
	if (epoll_wait(fl->epoll, &ev, 1, timeout_ms) < 0)
		return errno == EINTR ? 0 : -1;
	return drain(fl, fn, arg);
}

int fl_inflight(struct fl *fl)
{
	uint64_t key, next;
	union bpf_attr a;
	int n = 0;

	memset(&a, 0, sizeof(a));
	a.map_fd = fl->m.start;
	a.key = 0;	/* NULL: the first key */
	a.next_key = (uintptr_t)&next;
	while (sys_bpf(BPF_MAP_GET_NEXT_KEY, &a) == 0) {
		n++;
		key = next;
		a.key = (uintptr_t)&key;
	}
	return errno == ENOENT ? n : -1;
}

int fl_prog_ids(struct fl *fl, uint32_t *ids, int max)
{
	int i, n = 0;

	for (i = 0; i < fl->nprog && n < max; i++) {
		struct bpf_prog_info info;
		union bpf_attr a;

		memset(&info, 0, sizeof(info));
		memset(&a, 0, sizeof(a));
		a.info.bpf_fd = fl->prog[i];
		a.info.info_len = sizeof(info);
		a.info.info = (uintptr_t)&info;
		if (sys_bpf(BPF_OBJ_GET_INFO_BY_FD, &a) < 0)
			return -1;
		ids[n++] = info.id;
	}
	return n;
}

int fl_syncs(struct fl *fl, uint64_t *running, uint64_t *begun)
{
	uint64_t v[2];
	uint32_t zero = 0;

	if (map_lookup(fl->m.sync, &zero, v) < 0)
		return -1;
	*running = v[0];
	*begun = v[1];
	return 0;
}

int fl_load_variant(int variant, char *log, size_t log_size)
{
	struct maps m = { -1, -1, -1, -1, -1 };
	struct prog *p = calloc(1, sizeof(*p));
	int off, size, fd = -1, err;

	if (!p)
		return -1;
	if (make_maps(&m, NULL, sysconf(_SC_PAGESIZE)) == 0) {
		int r;

		if (variant == 2)
			r = field_of("sys_exit_fsync", "ret", &off, &size) ||
			    exit_prog(p, &m, off, size, 0, variant);
		else
			r = field_of("sys_enter_fsync", "fd", &off, &size) ||
			    enter_prog(p, &m, FL_FSYNC, off, size, variant);
		if (!r)
			fd = prog_load(p, log, log_size);
	}
	err = errno;
	/* A loaded program holds its own references to the maps. */
	close_maps(&m);
	free(p);
	errno = err;
	return fd;
}
