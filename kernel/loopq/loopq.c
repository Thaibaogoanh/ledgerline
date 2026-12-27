// SPDX-License-Identifier: GPL-2.0
/*
 * loopq: a message queue as a character device, /dev/loopq.
 *
 * One queue shared by everyone who opens the device. A write enqueues one
 * message; a read dequeues the oldest one, whole (message boundaries are
 * kept, unlike a pipe). Readers sleep while the queue is empty, writers
 * while it is full, on two wait queues. See loopq.h for the user-space
 * contract and docs/kernel/01-loopq-char-device.md for the why.
 *
 * Locking: one mutex (q.lock) protects the list and every counter. The
 * mutex may sleep, which is allowed here: read/write/ioctl run in process
 * context. q.count is also read without the lock, with READ_ONCE, by the
 * wait conditions and by poll; those reads only decide whether to look
 * again under the lock, never what to dequeue.
 */
#include <linux/capability.h>
#include <linux/fs.h>
#include <linux/list.h>
#include <linux/miscdevice.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/overflow.h>
#include <linux/poll.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <linux/wait.h>

#include "loopq.h"

static unsigned int capacity = 64;
module_param(capacity, uint, 0444);
MODULE_PARM_DESC(capacity, "Most messages the queue holds (1..65536, default 64)");

struct loopq_msg {
	struct list_head node;
	size_t len;
	u8 data[];
};

static struct {
	struct mutex lock;        /* protects every field below */
	struct list_head msgs;    /* oldest first */
	unsigned int count;       /* written under lock, read with READ_ONCE */
	size_t bytes;
	u64 enqueued;
	u64 dequeued;
	wait_queue_head_t readers; /* woken when a message arrives */
	wait_queue_head_t writers; /* woken when room appears */
} q;

static int loopq_open(struct inode *inode, struct file *f)
{
	/* A queue has no position: lseek/pread/pwrite fail with ESPIPE. */
	return nonseekable_open(inode, f);
}

static ssize_t loopq_read(struct file *f, char __user *buf, size_t n, loff_t *ppos)
{
	struct loopq_msg *m;
	size_t len;

	for (;;) {
		if (mutex_lock_interruptible(&q.lock))
			return -ERESTARTSYS;
		if (!list_empty(&q.msgs))
			break;
		mutex_unlock(&q.lock);
		if (f->f_flags & O_NONBLOCK)
			return -EAGAIN;
		/*
		 * Sleep until a writer wakes us and the condition holds. A
		 * signal ends the sleep: -ERESTARTSYS lets the kernel restart
		 * the call (SA_RESTART) or return EINTR to the program.
		 */
		if (wait_event_interruptible(q.readers, READ_ONCE(q.count) > 0))
			return -ERESTARTSYS;
		/* Woken: another reader may have been faster. Look again. */
	}
	m = list_first_entry(&q.msgs, struct loopq_msg, node);
	if (n < m->len) {
		/* Like mq_receive(3): the message is kept for a bigger buffer. */
		mutex_unlock(&q.lock);
		return -EMSGSIZE;
	}
	/*
	 * Copied while holding the mutex, so that a fault on a bad buffer
	 * leaves the message where it was, first in line. A page fault here
	 * may sleep, which a mutex allows (a spinlock would not).
	 */
	if (copy_to_user(buf, m->data, m->len)) {
		mutex_unlock(&q.lock);
		return -EFAULT;
	}
	list_del(&m->node);
	WRITE_ONCE(q.count, q.count - 1);
	q.bytes -= m->len;
	q.dequeued++;
	len = m->len;
	mutex_unlock(&q.lock);

	kfree(m);
	wake_up_interruptible(&q.writers);
	return len;
}

static ssize_t loopq_write(struct file *f, const char __user *buf, size_t n, loff_t *ppos)
{
	struct loopq_msg *m;

	if (n == 0)
		return -EINVAL; /* an empty message would read like end of file */
	if (n > LOOPQ_MAX_MSG)
		return -EMSGSIZE;

	/*
	 * Allocate and copy before taking the lock: both may sleep for long
	 * (memory reclaim, a page fault), and no one else needs to wait for
	 * that. __GFP_ACCOUNT charges the memory to the writer's memory
	 * cgroup, so a container that fills the queue pays for it.
	 */
	m = kmalloc(struct_size(m, data, n), GFP_KERNEL_ACCOUNT);
	if (!m)
		return -ENOMEM;
	if (copy_from_user(m->data, buf, n)) {
		kfree(m);
		return -EFAULT;
	}
	m->len = n;

	for (;;) {
		if (mutex_lock_interruptible(&q.lock)) {
			kfree(m);
			return -ERESTARTSYS;
		}
		if (q.count < capacity)
			break;
		mutex_unlock(&q.lock);
		if (f->f_flags & O_NONBLOCK) {
			kfree(m);
			return -EAGAIN;
		}
		if (wait_event_interruptible(q.writers, READ_ONCE(q.count) < capacity)) {
			kfree(m);
			return -ERESTARTSYS;
		}
	}
	list_add_tail(&m->node, &q.msgs);
	WRITE_ONCE(q.count, q.count + 1);
	q.bytes += n;
	q.enqueued++;
	mutex_unlock(&q.lock);

	wake_up_interruptible(&q.readers);
	return n;
}

static __poll_t loopq_poll(struct file *f, poll_table *wait)
{
	__poll_t mask = 0;
	unsigned int count;

	/*
	 * Register on both wait queues first, then look: a message that
	 * arrives in between still wakes the poller, so no event is lost.
	 */
	poll_wait(f, &q.readers, wait);
	poll_wait(f, &q.writers, wait);
	count = READ_ONCE(q.count);
	if (count > 0)
		mask |= EPOLLIN | EPOLLRDNORM;
	if (count < capacity)
		mask |= EPOLLOUT | EPOLLWRNORM;
	return mask;
}

static void loopq_free_all(struct list_head *list)
{
	struct loopq_msg *m, *next;

	list_for_each_entry_safe(m, next, list, node) {
		list_del(&m->node);
		kfree(m);
	}
}

static long loopq_ioctl(struct file *f, unsigned int cmd, unsigned long arg)
{
	/* Zeroed whole: no stale kernel stack bytes reach user space. */
	struct loopq_stats st = {};
	LIST_HEAD(gone);

	switch (cmd) {
	case LOOPQ_IOC_STATS:
		mutex_lock(&q.lock);
		st.messages = q.count;
		st.bytes = q.bytes;
		st.enqueued = q.enqueued;
		st.dequeued = q.dequeued;
		st.capacity = capacity;
		mutex_unlock(&q.lock);
		if (copy_to_user((void __user *)arg, &st, sizeof(st)))
			return -EFAULT;
		return 0;
	case LOOPQ_IOC_PURGE:
		/*
		 * Checked against the caller's credentials, in its user
		 * namespace's view: root inside a container without
		 * CAP_SYS_ADMIN (loopbox's default) is refused.
		 */
		if (!capable(CAP_SYS_ADMIN))
			return -EPERM;
		mutex_lock(&q.lock);
		list_splice_init(&q.msgs, &gone);
		WRITE_ONCE(q.count, 0);
		q.bytes = 0;
		q.enqueued = 0;
		q.dequeued = 0;
		mutex_unlock(&q.lock);
		loopq_free_all(&gone); /* outside the lock: kfree of many */
		wake_up_interruptible(&q.writers);
		return 0;
	default:
		/* "Not a typewriter": the conventional answer to an unknown ioctl. */
		return -ENOTTY;
	}
}

static const struct file_operations loopq_fops = {
	/* Holds a reference on the module while a file is open: no rmmod. */
	.owner = THIS_MODULE,
	.open = loopq_open,
	.read = loopq_read,
	.write = loopq_write,
	.poll = loopq_poll,
	.unlocked_ioctl = loopq_ioctl,
	.compat_ioctl = compat_ptr_ioctl,
};

static struct miscdevice loopq_dev = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = "loopq",
	.fops = &loopq_fops,
	.mode = 0666,
};

static int __init loopq_init(void)
{
	int err;

	if (capacity < 1 || capacity > 65536)
		return -EINVAL;
	mutex_init(&q.lock);
	INIT_LIST_HEAD(&q.msgs);
	init_waitqueue_head(&q.readers);
	init_waitqueue_head(&q.writers);
	/* Last: from here on, /dev/loopq exists and can be opened. */
	err = misc_register(&loopq_dev);
	if (err)
		return err;
	pr_info("loopq: /dev/loopq ready, capacity %u\n", capacity);
	return 0;
}

static void __exit loopq_exit(void)
{
	/* First: no new opens. No file is open (.owner pins the module). */
	misc_deregister(&loopq_dev);
	loopq_free_all(&q.msgs);
	pr_info("loopq: unloaded\n");
}

module_init(loopq_init);
module_exit(loopq_exit);

MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("loopq: a message queue as a character device");
MODULE_AUTHOR("Ledgerline");
