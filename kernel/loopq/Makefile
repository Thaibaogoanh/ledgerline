# Build loopq.ko against a kernel tree:
#   make KDIR=/root/kernel/linux-6.12      (the QEMU kernel, see run-qemu.sh)
#   make                                   (the running kernel's headers)
# W=1 turns on the extra warnings kernel maintainers expect patches to pass.
KDIR ?= /lib/modules/$(shell uname -r)/build

all:
	$(MAKE) -C $(KDIR) M=$(CURDIR) W=1 modules

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) clean

.PHONY: all clean
