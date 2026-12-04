# Build the keypad and uinput modules for a kernel that was built without them.
# The image builds them with DKMS (dkms.conf); this is for building by hand:
#   make            (needs only the kernel headers, no root)
#   sudo make install
KDIR ?= /lib/modules/$(shell uname -r)/build
KREL := $(shell cat $(KDIR)/include/config/kernel.release)
MODS := matrix-keymap.ko matrix_keypad.ko uinput.ko

all:
	$(MAKE) -C $(KDIR) M=$(CURDIR) modules

# Installs to /lib/modules/<release>/updates/. depmod has to run by hand: the
# headers package has no System.map, so the kernel's modules_install skips it.
install: all
	$(MAKE) -C $(KDIR) M=$(CURDIR) INSTALL_MOD_DIR=updates modules_install
	depmod -a $(KREL)

uninstall:
	rm -f $(addprefix /lib/modules/$(KREL)/updates/,$(MODS)) /lib/modules/$(KREL)/updates/misc/uinput.ko
	depmod -a $(KREL)

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) clean

.PHONY: all install uninstall clean
