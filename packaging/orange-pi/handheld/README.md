# Handheld keyboard profiles

Two handheld computers are built around the Orange Pi Zero 3W, with a key
matrix wired straight to the board's 40-pin header. With `HANDHELD=<profile>`,
`build-image.sh` makes an image set up for that keyboard from the first boot,
so the setup can be typed on the handheld itself (not yet tried on a
handheld; see Known gaps):

```bash
HANDHELD=bunchiez40 packaging/orange-pi/build-image.sh   # or HANDHELD=handheld60
```

Output: `dist/orange-pi/linxiv-orangepizero3w-<profile>-<version>.img.xz`.
Without `HANDHELD`, the build makes the plain node image, unchanged.

| Profile | Keyboard |
|---|---|
| `bunchiez40` | 40 keys, 4 x 10 matrix; layers and tap-hold in keyd |
| `handheld60` | 60 keys, 5 x 12 matrix; an Fn layer in keyd |

## What the profile adds to the image

| Piece | Where on the board |
|---|---|
| The keypad overlay: pins and base-layer keymap, compiled from `<profile>/<profile>-keypad.dts` | `/boot/overlay-user/<profile>-keypad.dtbo`, listed in `user_overlays=` in `/boot/armbianEnv.txt` |
| TWI0 (I2C on header pins 3 and 5), Armbian's own `i2c0` overlay | `overlays=i2c0` in `/boot/armbianEnv.txt` |
| The `matrix_keypad`, `matrix-keymap` and `uinput` modules, built by DKMS from `kmod/` | source in `/usr/src/linxiv-handheld-keys-1.0`, modules in `/lib/modules/<kernel>/updates/dkms/` |
| `uinput` loaded at boot, for keyd | `/etc/modules-load.d/linxiv-handheld.conf` |
| keyd (Debian's package) with the profile's layers, enabled | `/etc/keyd/<profile>.conf`, `keyd.service` |
| These notes, the overlay source and keyd.conf | `/usr/share/doc/linxiv/handheld/` |

Armbian's vendor kernel (6.6.98-vendor-sun60iw2) is built without three
drivers the keyboard needs: the matrix scanner (`CONFIG_KEYBOARD_MATRIX`), its
keymap helper (`CONFIG_INPUT_MATRIXKMAP`), and `uinput`
(`CONFIG_INPUT_MISC` is off), which keyd needs to send the remapped keys.
The image already carries this kernel's headers, so DKMS builds the three
modules at image build time. When `apt` installs a new kernel and its
headers, the headers package runs DKMS, which rebuilds them for that kernel.
That rebuild has not yet been seen on a board: no newer kernel exists yet.

The base layer should type as soon as the kernel loads the keypad driver,
including at the console; the layers (Fn, nav, sym) once keyd has started.
Neither has been seen on a handheld yet.

Debian renamed keyd's command to `keyd.rvaiya` (a clash with another
package). The unit is still `keyd.service`, and configs live in `/etc/keyd/`.
Where the keyd.conf comments say `keyd monitor` or `keyd reload`, type
`keyd.rvaiya monitor` or `keyd.rvaiya reload`.

The build checks what it can without the hardware: the modules exist for the
image's kernel, and the overlay and `i2c0` together apply to the board's
device tree with `fdtoverlay` (U-Boot drops every overlay if one fails). The
keys themselves can only be tested on a handheld.

## Tested so far

Without a handheld (2026-11-30, images `0.7.3-g6731ba4a-dirty`), for both
profiles and the plain image:

- **The built image:** the `.dtbo` is in `/boot/overlay-user/` and listed in
  `user_overlays=`, with `overlays=i2c0`; `modinfo -k 6.6.98-vendor-sun60iw2`
  finds all three modules under `updates/dkms/` with that kernel's
  vermagic; `dkms status` says `installed`; `keyd` is enabled. The plain
  image has none of these.
- **First boot under `systemd-nspawn`,** as in the [main README](../README.md#tested-so-far):
  first boot, the node, avahi and ssh came up, and the whole setup over
  `ssh setup@…` (password `linxiv`) went through, with the new user able to
  log in and the setup login refused afterwards. Same result for the plain
  image. keyd fails there, as expected: the container has no
  `/dev/uinput`. The only other failed unit, `systemd-remount-fs`, fails
  on the plain image too.
- **QEMU:** the vendor kernel under `qemu-system-aarch64 -M virt` prints
  nothing (it has no PL011 or virtio drivers), so the image's own kernel
  can't be booted there. As a stand-in, the image's userspace was booted
  with Debian's generic arm64 kernel over virtio: `uinput` loaded from
  `modules-load.d`, and keyd started, parsed the profile's config without
  errors and created its virtual keyboard. That checks keyd and its config,
  not the vendor kernel or the DKMS modules.

## Known gaps

- **Both profiles:** the board's device tree gives pin PE0 to the camera
  interface (`vind@5800800`, `csi_mclk0`) at `status = "okay"`, and both
  keyboards use PE0 as a column. On the board, check with
  `sudo evtest` that the column-5 (bunchiez40) or column-6 (handheld60)
  keys arrive, and `dmesg | grep -i -e keypad -e vin` for a pin conflict.
- **handheld60:** its overlay also has a lid switch (Hall sensor on PL3,
  `gpio-keys`). The kernel has no `gpio-keys` driver (`CONFIG_KEYBOARD_GPIO`
  is off) and this profile doesn't build one, so the lid does nothing. The
  overlay's `r_pio` label and PL bank number are not yet checked on hardware.
  The label exists in the board's device tree, so the overlay applies.
- **No `keyd check`** in Debian's keyd 2.5.0, so the build doesn't check the
  keyd.conf syntax; keyd reads it when it starts, and logs errors to
  `journalctl -u keyd`.
- **The OLED** layer display (`oled_layer.py` in bunchiez40) is not included.

## Where these files came from

Copied from the bunchiez40 project (its `pi/` and `handheld60/pi/`
directories), so the image builds without that checkout, and from the Linux
kernel. The `.dts` and `keyd.conf` files, and the three kernel `.c`/`.h`
files, are unmodified; their comments' paths (`pi/README.md`, `../pi/...`)
refer to the bunchiez40 tree.

| File | From | Licence |
|---|---|---|
| `bunchiez40/bunchiez40-keypad.dts`, `bunchiez40/keyd.conf` | bunchiez40 `pi/` (commit 73a64e1) | GPL-3.0 |
| `handheld60/handheld60-keypad.dts`, `handheld60/keyd.conf` | bunchiez40 `handheld60/pi/` (commit 6662e60) | GPL-3.0 |
| `kmod/matrix_keypad.c` | Linux v6.12 `drivers/input/keyboard/matrix_keypad.c` (via bunchiez40 `pi/matrix_keypad/`) | GPL-2.0-only |
| `kmod/matrix-keymap.c` | Linux v6.6.98 `drivers/input/matrix-keymap.c` (same) | GPL-2.0-only |
| `kmod/misc/uinput.c` | Linux v6.6.98 `drivers/input/misc/uinput.c` | GPL-2.0-or-later |
| `kmod/input-compat.h` | Linux v6.6.98 `drivers/input/input-compat.h` | GPL-2.0-only |
| `kmod/Kbuild`, `kmod/Makefile` | bunchiez40 `pi/matrix_keypad/`, with `uinput` added | GPL-3.0 |
| `kmod/dkms.conf`, this README | written for linXiv | Apache-2.0, as linXiv |

Kernel sources: <https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git>.
The 6.12 `matrix_keypad.c` is used because it reads the row pins through the
`gpiod` API, which applies the overlay's pull-down flag; the 6.6 file drops
it (bunchiez40 `pi/matrix_keypad/README.md` has the detail).

## Licences

linXiv itself is Apache-2.0. The files above keep their own licences:
GPL-3.0 for the bunchiez40 files (`COPYING.GPL-3.0`), GPL-2.0 for the kernel
files (`kmod/COPYING`). They are kept in this directory, apart from linXiv's
sources, and nothing in linXiv links against them: `remaster.sh` only
compiles them into the image. The image already ships GPL software
(Armbian's kernel and userland), and it carries the source of these files
too: the driver source in `/usr/src`, the overlay and keyd.conf in
`/usr/share/doc/linxiv/handheld/`.

Open question for the project owner: linXiv's `CONTRIBUTING.md` says
contributions are Apache-2.0, and these files are GPL. Keeping them here as
a separate aggregate is this directory's assumption, not a settled decision.
