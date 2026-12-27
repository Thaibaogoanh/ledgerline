/* SPDX-License-Identifier: GPL-2.0 WITH Linux-syscall-note */
/*
 * loopq: a message queue as a character device, /dev/loopq.
 * User-space API, shared by the module and by programs that use it.
 *
 * - write(fd, buf, n) enqueues one message of n bytes (1..LOOPQ_MAX_MSG).
 * - read(fd, buf, n) dequeues the oldest message, whole. If n is smaller
 *   than that message, it fails with EMSGSIZE and the message stays.
 * - Both block while the queue is empty (read) or full (write), unless
 *   the file is O_NONBLOCK: then they fail with EAGAIN.
 * - poll/epoll: EPOLLIN when a message is waiting, EPOLLOUT when there is
 *   room for one.
 *
 * See docs/kernel/01-loopq-char-device.md.
 */
#ifndef _UAPI_LOOPQ_H
#define _UAPI_LOOPQ_H

#include <linux/ioctl.h>
#include <linux/types.h>

/* Largest message, in bytes. */
#define LOOPQ_MAX_MSG 4096

struct loopq_stats {
	__u64 messages;   /* waiting now */
	__u64 bytes;      /* waiting now */
	__u64 enqueued;   /* since load (or the last purge) */
	__u64 dequeued;
	__u64 capacity;   /* most messages the queue holds (module parameter) */
};

#define LOOPQ_IOC_MAGIC 'q'
/* Copy the counters out. Anyone who can open the device may ask. */
#define LOOPQ_IOC_STATS _IOR(LOOPQ_IOC_MAGIC, 1, struct loopq_stats)
/* Drop every waiting message and reset the counters. Needs CAP_SYS_ADMIN. */
#define LOOPQ_IOC_PURGE _IO(LOOPQ_IOC_MAGIC, 2)

#endif /* _UAPI_LOOPQ_H */
