# linXiv OS for the Orange Pi Zero 3W

A flashable image: stock Armbian (Debian 13 trixie, minimal, vendor 6.6
kernel) with the linXiv headless node built in and administration up front.
No GUI. The board boots straight into a running node you administer from
its login screen or a browser on your network.

This is the Armbian image remastered, not a custom OS. That follows the
linXiv OS research (stay on a general-purpose distro, no bespoke kernel or
Buildroot image on day one). The kernel, bootloader, Wi-Fi first boot and
package updates are all Armbian's.

## Build

On an arm64 Linux host with Docker (an x86 host needs `qemu-user-static`
registered for arm64):

```bash
git submodule update --init --recursive
packaging/orange-pi/build-image.sh
```

Output in `dist/orange-pi/`:

| File | What it is |
|---|---|
| `linxiv-orangepizero3w-<version>.img.xz` | the image to flash |
| `linxiv-node-<version>-arm64.tar.gz` | the node alone; also the update format |

The base image is pinned by URL and SHA-256 in `build-image.sh`. Bump both
together after checking a new Armbian release boots. The few packages added
on top (avahi) come from Debian's archive at build time and are not pinned.

### Handheld keyboard profile

For a handheld whose key matrix is wired to the board's 40-pin header, set
`HANDHELD` to its profile, `bunchiez40` or `handheld60`:

```bash
HANDHELD=bunchiez40 packaging/orange-pi/build-image.sh
```

The image is then `linxiv-orangepizero3w-<profile>-<version>.img.xz`, with a
device-tree overlay for the keys, keyd for the layers, and the kernel modules
they need, built by DKMS. Without `HANDHELD` the build is unchanged. What the
profile adds, what has been checked, and the licences of its files (GPL, kept
apart from linXiv's Apache-2.0 sources) are in
[handheld/README.md](handheld/README.md).

## Flash and first boot

The step-by-step guide for flashing and setting up a board is
[docs/headless/orange-pi-image.md](../../docs/headless/orange-pi-image.md).
In short: write the image to the card, then set the board up in one of three
ways.

**At the board (keyboard and screen, or the serial adapter).** Connect the
screen before the power, or it may stay blank. Boot it and the console opens
the linXiv setup. It asks for:
- your user name and password (an admin account);
- the root password (the default is the same password);
- the timezone and the device name.

Everything is typed on the board, so the passwords never leave it.

- **Going back:** Esc (or Back) on any step returns to the one before, keeping
  your answers. Leaving the setup takes an explicit "Leave" on the welcome
  screen, and nothing is applied until "Set up" on the summary.
- **Names are converted, not refused.** A name like `QPAL Lab` is offered as
  `qpal-lab`, with the rule it follows: lowercase, spaces (and in a device
  name, underscores) become dashes, accents are dropped. You confirm it or
  change it.
- **When it finishes,** the console logs you in as the new user, with the
  admin menu open. If you leave the setup instead, the console logs out and
  the setup starts again at the next login. Either way, no root shell stays
  open. The setup doesn't cover Wi-Fi yet. Put the board on a
network with "Device > Network and Wi-Fi" in the admin menu, or with a netplan
file on the card.

**Headless, over SSH.** Put a netplan Wi-Fi file in `/etc/netplan/` on the
card (mode 600; the guide has an example), boot, and run
`ssh setup@linxiv.local` with the password `linxiv`. That account runs the
same setup and nothing else: sshd forces the command
(`/etc/ssh/sshd_config.d/20-linxiv-setup.conf`) and sudo allows only that
command (`/etc/sudoers.d/linxiv-setup`). The setup locks the account and
deletes it once its session ends, along with both files. Until then anyone
on the network can use it, so set the board up as soon as it joins.

The board offers the setup on its screen, its serial port and over SSH at
once. The setup's lock is held only while answers are applied, so an idle
console doesn't block SSH; the first to finish wins, and the consoles reset.

**Headless, unattended.** Put an Armbian preset in
`/root/.not_logged_in_yet` on the card, as in orange-pi.md steps 3 and 4.
Armbian's unattended first login then makes the account, and the linXiv setup
stands down and removes the `setup` account. To reuse a working Wi-Fi config
instead of the preset's network keys, copy its netplan file to
`/etc/netplan/` (mode 600) and set `PRESET_NET_CHANGE_DEFAULTS=0`.

Either way:

- **root can't log in over SSH** (`/etc/ssh/sshd_config.d/10-linxiv.conf`).
  Armbian allows it by default with a known first-boot password, which
  would hand anyone on the network a root shell on a board that was already
  on Wi-Fi. The `setup` login has a known password too, but it can only run
  the setup and is gone once the board has an account. Log in as your own
  user and use sudo.
- **Optional `/boot/linxiv.env`** on the card seeds the node on first boot.
  Only these keys are read, and the file is deleted afterwards:
  `LINXIV_P2P_RELAY_URL`, `LINXIV_P2P_RELAY_TOKEN`, `LINXIV_HTTP_ADDR`,
  `LINXIV_PDF_RATE_BPS`.
- **The hostname is `linxiv`** unless the setup changes it, so the board
  answers as `linxiv.local`.

On first boot `linxiv-firstboot` generates this board's API token and p2p
key-store passphrase into `/etc/linxiv/node.env`. The image itself holds no
secrets, so every card flashed from it gets its own. **Back that file up**:
losing the passphrase resets the node's identity and its Node Address.

## Administration

Everything the web admin page does, the admin menu does too, so a node can be
run entirely from its own console. Ways in:

1. **Log in** (`ssh you@linxiv.local`, or at the board). The login banner
   shows the node's health, version, relay and admin page address, then the
   `linxiv-admin` menu opens (it asks for your sudo password). "Exit to the
   shell" leaves it. `touch ~/.hushlinxiv` stops it opening.
2. **`linxiv-admin <command>`**: every menu entry as a command, so it
   scripts over SSH, for example `ssh linxiv.local sudo linxiv-admin backup`.
   `linxiv-admin help` lists them all.
3. **`help`** at the shell lists the main linXiv commands above bash's
   own built-ins; `help linxiv` lists every one.
4. **The web admin page** at `http://linxiv.local:8000/admin`, advertised
   over mDNS. It asks for the API token: `sudo linxiv-admin token`.

| Menu | What's in it |
|---|---|
| Node | status and health; admin page address and API token; Node Address; node log; restart |
| Remote Query members | list, add, change role, rename, set actor ids, remove; relay access log; PDF transfer log; library changes by actor |
| Settings | every setting the admin page has (relay, workers, caps, feed URL, mailtos, API keys); write-only secrets are typed, never shown; relay changes reconnect without a restart |
| Database | back up now; import a `.db` file, merging what's missing or replacing the library (150 MB limit, the same as the admin page) |
| Users | list, add (optionally as admin), change a password, make an admin or not, remove; passwords are typed on the board |
| Updates | install a bundle; roll back (optionally restoring the database); installed releases |
| Device | network and Wi-Fi (`armbian-config`); device name; timezone; reboot |

The last admin can't be removed or demoted, and nobody can remove the account
they're logged in as.

**The admin page is plain HTTP on your LAN.** The node listens on
`0.0.0.0:8000` with no TLS, so the bearer token, which is the only thing
protecting the library, crosses your network unencrypted every time the page
makes a request. Anyone who can capture your Wi-Fi traffic can take it. That
is fine on a home network you trust and not fine anywhere else. To keep the
node on loopback and reach the page over an SSH tunnel instead
(`ssh -N -L 8000:127.0.0.1:8000 you@linxiv.local`, then
`http://127.0.0.1:8000/admin`), add `LINXIV_HTTP_ADDR=127.0.0.1:8000` to
`/etc/linxiv/node.env` and run `sudo linxiv-admin restart`.

## Updating

```bash
scp dist/orange-pi/linxiv-node-<version>-arm64.tar.gz you@linxiv.local:
ssh you@linxiv.local sudo linxiv-admin update linxiv-node-<version>-arm64.tar.gz
```

The update runs as its own systemd unit (`linxiv-update`), so a dropped SSH
session or Ctrl-C doesn't stop it halfway. Its output still streams to your
terminal, and `linxiv-admin logs` shows it afterwards. Each update:

1. checks the bundle (one `linxiv-node-<version>/` directory, plain files
   only, an arm64 binary, enough free space);
2. snapshots the database through the running node, or, if the node is down,
   stops it and copies the files;
3. unpacks the bundle into `/opt/linxiv/releases/<version>`;
4. points `/opt/linxiv/current` at it and restarts the node;
5. waits up to five minutes for `/api/status` to answer.

If the new build never answers, the update undoes itself. The binary goes
back to the previous release, and the database is restored from the
snapshot, because the new build may already have migrated the schema. A
restart loop can't fix a bad update that boots, but this can. If the restore
itself fails (a full card, say), the node is left stopped rather than started
on a database it might not understand, and the message says what to run.

The health check pauses while an update, rollback or restore runs. The
running release, the previous one and one more are kept on the card, along
with the three newest pre-update snapshots. Armbian's own packages update
through `apt` as usual.

## What runs on the board

| Piece | Where |
|---|---|
| node | `linxiv.service`, user `linxiv`, data in `/var/lib/linxiv`, 1500 MB memory cap, sandboxed |
| secrets | `/etc/linxiv/node.env` (`0640 root:linxiv`), made on first boot |
| health check | `linxiv-health.timer`: every 30 s, probes `/api/papers?limit=1` and restarts a running but unresponsive node after 3 failed probes |
| hardware watchdog | `RuntimeWatchdogSec=15s` (sunxi-wdt maximum is 16 s), so the board reboots if systemd itself hangs |
| mDNS | avahi: `linxiv.local`, plus `_http._tcp` pointing at `/admin` |
| admin | `/usr/local/bin/linxiv-admin` with `/usr/local/lib/linxiv/admin-{node,device}.sh`; banner `/etc/update-motd.d/45-linxiv`; login hook and first-login setup `/etc/profile.d/zz-linxiv-admin.sh` (marker `/etc/linxiv-setup-pending`); `help` via `/usr/local/lib/linxiv/bash-help.sh` from `/etc/bash.bashrc` |
| headless setup | account `setup` (system uid, password `linxiv`) until the setup finishes; `/etc/ssh/sshd_config.d/20-linxiv-setup.conf`, `/etc/sudoers.d/linxiv-setup` |

Armbian already keeps logs in RAM (`armbian-ramlog`) and swap in zram, so the
card sees few writes beyond the library itself.

`linxiv-cli` ships in `/opt/linxiv/current/bin/` but is not on `PATH`. The
library is single-writer, so don't point it at `/var/lib/linxiv` while the
node is running.

## Tested so far

The built image was booted under `systemd-nspawn` on an arm64 host. That
exercised first boot, the sandboxed node, avahi, the login banner and menu,
every `linxiv-admin` command, the health check restarting a frozen node, a
good update, a bad update rolling itself back, and a manual rollback. The
first-login setup was driven through a terminal: validation, a mismatched
password, cancelling (logs out, setup kept for next time), the stand-down
when a preset already made a user, and the result (groups, both passwords
checked against their hashes, timezone, hostname, avahi, autologin removed).
So were user management and its guard rails, members, the logs, settings
(including a hidden secret prompt), database import, and `help`.

On a real Zero 3W (2026-11-28) the first build booted and joined Wi-Fi
unattended, using the netplan file copied from an earlier Armbian card and a
preset with `PRESET_NET_CHANGE_DEFAULTS=0`. Its admin page loaded from
another machine at `linxiv.local`. The hardware watchdog refused that
build's 30 s (sunxi-wdt tops out at 16 s); at 15 s it arms, as
"Watchdog running with a hardware timeout of 16s". The vendor kernel has no
`/sys/class/watchdog/*/state`, so that journal line is the check.

The headless SSH setup was tested the same way (2026-11-29): a login as
`setup` with password `linxiv`; the full setup over SSH; the `setup`
account locked at once, refused on the next try, and deleted once its
session ended; the new user logging in by password to the admin menu. So
was a setup left open on the console while another finished over SSH. It
then refused to apply ("already completed"), without holding up the
others. The Wi-Fi example in the guide was checked with `netplan generate`.
The container has no Wi-Fi adapter, so joining a network was not tested.

The screen was tried on the same board (2026-11-30, image
`0.7.3-g9f876054-dirty`). Connected before the power, it came up on HDMI.
Connected after the power, on the boot before, it showed nothing. The image
itself has what the screen needs, read from the built image rather than
assumed: the vendor kernel has the HDMI driver and the framebuffer console
built in (`CONFIG_AW_DRM_HDMI_TX`, `CONFIG_AW_DRM_HDMI20`,
`CONFIG_DRM_FBDEV_EMULATION`, `CONFIG_FRAMEBUFFER_CONSOLE`, all `=y`); the
board's device tree has `hdmi0`, the display engine and both TV timing
controllers at `status = "okay"`; `armbianEnv.txt` has `console=both`, which
boots with `console=tty1` last, so the screen is the main console; and
`getty@tty1` is enabled. The remaster changes none of these.

The same day, with a Wi-Fi file put on the card as in the guide
(`/etc/netplan/30-wifi.yaml`, mode 600), the board joined the network on
its first boot and answered at `linxiv.local` with its SSH port open.

Still to try on hardware: the whole first-login setup typed at the board's
own console (HDMI and keyboard, or the serial adapter), and
`ssh setup@linxiv.local` on a board that got its Wi-Fi from the file on the
card. Each half of that headless route has worked, but not yet in one run.
