# Running a node on an Orange Pi Zero 3W

> **Status:** this covers getting a headless Armbian board onto Wi-Fi and
> reachable over SSH. For a board with linXiv already installed, build the
> image in [packaging/orange-pi](../../packaging/orange-pi/README.md) and flash
> that instead of the stock image (it replaces step 1). Flash it as in step 2.
> Its own first boot then offers a setup at the board's console, so steps 3
> to 6 become optional (they're the headless route); skip step 7, because
> that image already answers as `linxiv.local`.

The Zero 3W is a small Wi-Fi-only board: Allwinner A733 (2x Cortex-A76 +
6x Cortex-A55, arm64), up to 16 GB LPDDR5, microSD, no Ethernet port. There is
no mainline Linux support for the A733, so everything here uses Armbian's build
of the vendor 6.6 kernel.

This guide explains *why* each step exists as well as what to type, because on
a headless Wi-Fi-only board most mistakes are invisible: the board just never
shows up on the network.

## What you need

- **The board and a USB-C power supply.** The board has more than one USB-C
  port; only the power port lights the LED. If nothing lights up, try the other
  port before suspecting the board.
- **A microSD card** (16 GB or more) and a USB card reader.
- **A Linux computer** on the same Wi-Fi network. The commands below are for
  Fedora; any distro with `xz`, `dd` and `udisksctl` works.
- **Optional: a 3.3 V USB-to-UART serial adapter.** It's the only way to see
  boot messages when the board doesn't reach the network. Cheap, and worth
  owning before you need it.

## 1. Download and verify the image

Armbian publishes a prebuilt image for this board
(<https://www.armbian.com/orange-pi-zero-3w/>). Use **Debian 13 (trixie),
minimal**: no desktop, smallest footprint.

```bash
mkdir -p ~/Downloads/armbian-zero3w && cd ~/Downloads/armbian-zero3w
curl -fL -o armbian.img.xz https://dl.armbian.com/orangepizero3w/Trixie_vendor_minimal
curl -fL -o armbian.img.xz.sha https://dl.armbian.com/orangepizero3w/Trixie_vendor_minimal.sha
cat armbian.img.xz.sha     # note the expected hash
sha256sum armbian.img.xz   # must print the same hash
```

The checksum proves the download is complete and unmodified. A truncated image
flashes without errors and then fails to boot, which is hard to tell apart from
a hardware problem.

## 2. Flash the card

Insert the card and find its device name. **This is the step where a typo
destroys data**, so check the size and `TRAN` column:

```bash
lsblk -o NAME,SIZE,TYPE,TRAN,MODEL
```

The card is the `usb` disk matching your card's size (for example `sda`). Your
system drive is usually `nvme0n1`; never write to that. Then:

```bash
xz -dc armbian.img.xz | sudo dd of=/dev/sdX bs=4M conv=fsync status=progress
```

- `xz -dc` decompresses to the pipe, so the ~1.8 GB raw image never touches
  your disk.
- `dd of=/dev/sdX` writes raw bytes to the **whole device** (not a partition
  like `sdX1`): the image brings its own partition table and bootloader.
- `bs=4M` writes in 4 MB blocks; the default 512 bytes is painfully slow.
- `conv=fsync` makes `dd` wait until the data is physically on the card before
  it reports success.

The card now has one ext4 partition labelled `armbi_root`.

## 3. Preconfigure Wi-Fi and your account

### How Armbian's first boot works

There's no monitor and no Ethernet, so the board has to configure itself.
Armbian does that with a preset file:

1. On first boot, Armbian auto-logs-in as root on the console (`tty1` and the
   serial port), even with nothing attached.
2. That login runs `/etc/profile.d/armbian-check-first-login.sh`, which starts
   `/usr/lib/armbian/armbian-firstlogin` if `/root/.not_logged_in_yet` exists.
3. `armbian-firstlogin` *sources* that file as bash. Every variable it finds
   answers a question that would otherwise be asked interactively. It writes the
   Wi-Fi config to `/etc/netplan/`, sets the root password, creates your user,
   installs your SSH key, sets the timezone, disables the root autologin, and
   finally deletes the preset file.

**Every question must be answered.** One unset variable and the script waits
for keyboard input on a console nobody is watching. Wi-Fi and the user may
already be set up by then, but the timezone isn't applied and the preset file
(with your passwords in it) is never deleted.

### The preset file

Save this as `not_logged_in_yet` and fill in the placeholders:

```bash
# Sourced as bash: keep values with spaces or symbols in 'single quotes'.

# Network: Wi-Fi only (the Zero 3W has no Ethernet port)
PRESET_NET_CHANGE_DEFAULTS=1
PRESET_NET_ETHERNET_ENABLED=0
PRESET_NET_WIFI_ENABLED=1
PRESET_NET_WIFI_SSID='your network name'
PRESET_NET_WIFI_KEY='your wifi password'
PRESET_NET_WIFI_COUNTRYCODE=US
PRESET_NET_USE_STATIC=0
PRESET_CONNECT_WIRELESS=n

# Accounts
PRESET_ROOT_PASSWORD='a root password'
PRESET_USER_NAME=yourname
PRESET_USER_PASSWORD='a user password'
PRESET_DEFAULT_REALNAME='Your Name'
PRESET_USER_SHELL=bash
# curl fetches this URL; file:// reads the key copied onto the card in step 4
PRESET_USER_KEY='file:///root/preset-ssh.pub'

# Locale
PRESET_LOCALE=en_US.UTF-8
PRESET_TIMEZONE=America/Chicago
# no PRESET_ prefix, but required: unset, the script stops and asks
# "Set user language based on your location?"
SET_LANG_BASED_ON_LOCATION=n
```

Notes:

- **Quoting.** The file is bash code. A password containing `'` breaks the
  quoting, and the Wi-Fi password is also pasted into a YAML string, so `"` and
  `\` break that. Avoid those three characters, or escape them carefully.
- **Country code** decides which Wi-Fi channels are legal. Get it wrong and the
  board may refuse to join a 5 GHz network on a channel your country allows.
- **2.4 vs 5 GHz.** The board's AIC8800D80 chip does both. 2.4 GHz has better
  range and fewer channel rules, so it's the safer choice for a first boot.
- **Weak passwords** only print a warning; they aren't rejected. Change them
  before the node is reachable from outside your home network.

Check it before copying:

```bash
bash -n not_logged_in_yet && echo syntax-ok
```

`bash -n` parses without running. `armbian-firstlogin` runs the same check and
skips the network preset if it fails, so the board never joins Wi-Fi.

## 4. Copy the preset onto the card

The file has to be at `/root/.not_logged_in_yet` on the card, owned by root.
`/root` is only writable by root, hence `sudo`:

```bash
udisksctl mount -b /dev/sdX1
R=/run/media/$USER/armbi_root
sudo install -m 600 -o root -g root not_logged_in_yet $R/root/.not_logged_in_yet
sudo install -m 644 -o root -g root ~/.ssh/id_ed25519.pub $R/root/preset-ssh.pub
sudo ls -la $R/root/
sync && udisksctl unmount -b /dev/sdX1 && udisksctl power-off -b /dev/sdX
```

- `install` copies a file and sets owner and permissions in one step. `600`
  means only root can read the file with your passwords in it.
- The public key is safe to copy anywhere; that's what public means. Never copy
  the private key (the file *without* `.pub`).
- `sync`, unmount and power-off make sure every write reached the card before
  you pull it. The reader's light going out is the power-off.

## 5. Boot and find the board

Put the card in the board and plug power into the power port. The LED comes on
with power and starts blinking about a minute later. That blink is most
likely the kernel's heartbeat LED, meaning Linux is running.

Give it about 5 minutes: the first boot also grows the filesystem to fill the
card.

The stock image has no mDNS (`<hostname>.local`), so find its address by
scanning for something answering SSH with a Debian 13 banner. Replace the
subnet with yours (`ip -4 addr` shows it):

```bash
for i in $(seq 1 254); do (ping -c1 -W1 192.168.1.$i >/dev/null 2>&1 &); done; sleep 3
for ip in $(ip neigh | awk '/REACHABLE|STALE|DELAY/{print $1}'); do
  b=$(timeout 2 bash -c "exec 3<>/dev/tcp/$ip/22; IFS= read -r l <&3; echo \$l" 2>/dev/null)
  [ -n "$b" ] && echo "$ip $b"
done
```

Look for `OpenSSH_... Debian-...deb13`, then:

```bash
ssh yourname@<that-ip>
```

Your key logs you in with no password.

## 6. Check the first boot finished

```bash
ls /etc/systemd/system/getty@.service.d/   # should be empty or missing
ps -eo tty,cmd | grep [f]irstlogin          # should print nothing
timedatectl | grep 'Time zone'              # should show your timezone
```

If `armbian-firstlogin` is still running, it's waiting on a question your
preset didn't answer. Check that it's idle rather than busy (no child
processes):

```bash
ps -o pid,cmd --ppid $(pgrep -f armbian-firstlogin)
```

Then read `/usr/lib/armbian/armbian-firstlogin` after the last step that
worked, find the `read` it's waiting on, and finish the remaining steps by
hand. At minimum, set the timezone and delete the preset file, so the passwords
don't stay on disk and the setup doesn't rerun on the next root login:

```bash
sudo timedatectl set-timezone America/Chicago
sudo rm -f /root/.not_logged_in_yet /root/preset-ssh.pub
sudo pkill -KILL -t ttyS0    # end the stuck root session; a login prompt returns
```

Then add the missing variable to your preset file for next time.

Reboot once (`sudo reboot`) and confirm the board rejoins Wi-Fi by itself. On a
headless node, that's the test that matters.

## 7. Give it a name

So you don't have to hunt for the IP after every DHCP change, install avahi.
It answers `<hostname>.local` lookups on your local network:

```bash
sudo hostnamectl set-hostname orange-pi-one
sudo sed -i 's/\borangepizero3w\b/orange-pi-one/g' /etc/hosts
sudo apt update && sudo apt install -y avahi-daemon
sudo systemctl restart avahi-daemon
```

Check `/etc/hosts` has a `127.0.1.1 orange-pi-one` line; add it if not.
`restart` (not `enable --now`) matters if avahi was already running: it reads
the hostname only at startup.

On your computer, add a shortcut to `~/.ssh/config`:

```
Host orange-pi-one
    HostName orange-pi-one.local
    User yourname
```

Now `ssh orange-pi-one` works from anywhere on your home network. Outside it,
the node is reached over iroh instead.

## What the vendor kernel supports

Checked on Armbian 26.8.1, kernel `6.6.98-vendor-sun60iw2`:

| Check | Command | Result | Why it matters |
|---|---|---|---|
| Memory cgroup | `grep memory /sys/fs/cgroup/cgroup.controllers` | present (cgroup v2) | systemd's `MemoryMax=` can cap the node |
| Hardware watchdog | `ls /dev/watchdog0` | present, `sunxi-wdt`, 16 s maximum timeout | systemd can reboot a hung board; `RuntimeWatchdogSec` must be 16 s or less |
| RAM | `free -h` | 5.7 GiB on the 6 GB board | |
| Wi-Fi | `ip -br addr show wlan0` | AIC8800D80, 2.4 and 5 GHz | |
| Kernel arguments | `/boot/armbianEnv.txt` (`extraargs=`) | | where you'd add boot options |
