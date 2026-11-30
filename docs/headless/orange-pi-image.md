# Setting up a linXiv board (Orange Pi Zero 3W)

This guide takes you from the source code to a running linXiv node on an
Orange Pi Zero 3W. You build a card image with the node already installed,
write it to a microSD card, and answer a few questions on the board's first
boot. After that the node starts by itself every time the board powers on,
and you manage it from a menu on the board or from a web page on your network.

The image is the board's usual operating system, Armbian (a Debian Linux for
small boards), with linXiv added. It has no desktop. For background on the
board itself, and on why each step below exists, see
[orange-pi.md](orange-pi.md).

## What you need

- **The board, a USB-C power supply and a microSD card** (16 GB or more).
  The board has more than one USB-C port; only the power port lights the LED.
- **A Linux computer with Docker and a card reader.** The build runs in
  Docker. On an Intel or AMD computer it also needs `qemu-user-static`,
  because the image is for an ARM board.
- **One way to answer the setup questions on first boot**, any of:
  - a screen (micro-HDMI) and a USB keyboard. Connect the screen before
    the power (step 3);
  - a 3.3 V USB serial adapter;
  - nothing extra: the board joins your Wi-Fi from a file you put on the
    card, and you answer the questions over SSH from your computer
    (step 4).
- **Your Wi-Fi name and password.** The board has Wi-Fi only, no Ethernet
  port.

## 1. Build the image

From the linXiv repository:

```bash
git submodule update --init --recursive
packaging/orange-pi/build-image.sh
```

The first build compiles the node from source and downloads Armbian, so it
takes a while; later builds reuse both. When it finishes, `dist/orange-pi/`
holds:

| File | What it is |
|---|---|
| `linxiv-orangepizero3w-<version>.img.xz` | the card image |
| `linxiv-orangepizero3w-<version>.img.xz.sha256` | its checksum |
| `linxiv-node-<version>-arm64.tar.gz` | the node alone, for updating a board later |

`<version>` is the linXiv version and the commit it was built from, for
example `0.7.3-g9f876054`. A name ending in `-dirty` was built from a tree
with uncommitted changes.

Check that the image is complete before you write it. A truncated image
writes without errors and then doesn't boot, which looks like a broken board:

```bash
cd dist/orange-pi
sha256sum -c linxiv-orangepizero3w-<version>.img.xz.sha256
```

It must print `OK`.

**For a handheld with a built-in keyboard** (the bunchiez40 or handheld60
handheld, whose keys are wired to the board's pin header), build with its
profile instead, so the keyboard is set up on the card:

```bash
HANDHELD=bunchiez40 packaging/orange-pi/build-image.sh   # or HANDHELD=handheld60
```

The image's name then has the profile in it, for example
`linxiv-orangepizero3w-bunchiez40-<version>.img.xz`; check and write it the
same way. The keyboard hasn't been tried on a handheld yet: see
[packaging/orange-pi/handheld/README.md](../../packaging/orange-pi/handheld/README.md)
for what the profile adds and what is still to check.

## 2. Write the image to the card

Put the card in the reader and find its device name. **A wrong name here
erases the wrong disk**, so check the size and the `TRAN` column:

```bash
lsblk -o NAME,SIZE,TYPE,TRAN,MODEL
```

The card is the `usb` disk with your card's size, for example `sda`. Your
computer's own drive is usually `nvme0n1`; never write to that. Then, with
your card's name in place of `sdX`:

```bash
xz -dc linxiv-orangepizero3w-<version>.img.xz | sudo dd of=/dev/sdX bs=4M conv=fsync status=progress
sync && udisksctl power-off -b /dev/sdX
```

This erases everything on the card. `of=/dev/sdX` is the whole card, not a
partition such as `sdX1`, because the image brings its own partitions. Take
the card out once the reader's light goes off.

## 3. Set up at the board

Connect a screen and keyboard, or the serial adapter, then put the card in
the board and plug in power.

**Plug the screen in before the power.** The board looks for a screen when
it starts. On the board tested, a screen connected after the power stayed
blank, and the same screen connected first worked.

**On the serial adapter**, the board's console is its first serial port
(`ttyS0`) at **115200 baud**. Connect the adapter's ground, TX and RX to the
board's ground, RX and TX (TX goes to RX each way), then open it on your
computer, for example:

```bash
picocom -b 115200 /dev/ttyUSB0      # or: screen /dev/ttyUSB0 115200
```

The first boot takes a few minutes, because the board also grows the image
to fill the card. Then the console shows **Welcome to your linXiv node**.
The setup screens are described [below](#the-setup-screens). With a screen
and keyboard, passwords are typed on the board itself and never pass through
another computer. Over the serial adapter they're typed on your computer,
which sends them straight down the cable.

When it finishes, you're logged in as your new user and the admin menu opens.
It asks for your password first, because it runs as an administrator.

### Join Wi-Fi

The setup doesn't ask about Wi-Fi yet. In the admin menu, choose **Device**,
then **Network and Wi-Fi**. That opens Armbian's network tool; pick your
network and type its password. (Or put a Wi-Fi file on the card before the
first boot, as in step 4.) Once the board is on Wi-Fi, from any computer on
the same network, check it answers and log in to it over the network (SSH):

```bash
ping linxiv.local          # or the device name you chose
ssh yourname@linxiv.local
```

Continue at step 5.

## 4. Or: set up headless, over SSH

With nothing connected to the board, it needs your Wi-Fi details on the card
before its first boot. It then joins your network, and you answer the same
setup questions over SSH from your computer.

### Put your Wi-Fi on the card

Save this as `wifi.yaml`, with your network's name and password and your
country's two-letter code:

```yaml
network:
  version: 2
  renderer: networkd
  wifis:
    wlan0:
      dhcp4: true
      dhcp6: true
      regulatory-domain: US
      access-points:
        "your network name":
          password: "your wifi password"
```

- **Keep the quotes** around the name and the password. If either contains
  `"` or `\`, put a `\` before it, for example `"my \"home\" wifi"`.
- **The country code** decides which Wi-Fi channels the board may use. With
  the wrong one it may not see a 5 GHz network your country allows. 2.4 GHz
  networks are the safer choice for a first boot.
- **`wlan0`** is the name of the board's Wi-Fi adapter. Netplan needs the
  exact name here; it refuses a pattern such as `wl*` for Wi-Fi on this
  board's network setup. On a running board, `ip -br link` lists the names.

This is a [netplan](https://netplan.readthedocs.io/) file, the format the
board's network settings use. A netplan file from another Armbian board that
already joins your Wi-Fi (in its `/etc/netplan/`) works as well.

Copy it onto the card. Its partition is Linux's ext4, so this needs a Linux
computer. Use the card's name from step 2 with `1` added (`sda1`):

```bash
udisksctl mount -b /dev/sdX1
R=/run/media/$USER/armbi_root
sudo install -m 600 -o root -g root wifi.yaml $R/etc/netplan/30-wifi.yaml
sync && udisksctl unmount -b /dev/sdX1 && udisksctl power-off -b /dev/sdX
```

`-m 600` means only root can read the file, because it holds your Wi-Fi
password; netplan also warns about a file anyone can read.

### Boot and log in to the setup

Put the card in the board and plug in power. Give it about 5 minutes: the
first boot grows the image to fill the card. Then, from a computer on the
same network:

```bash
ssh setup@linxiv.local
```

The password is **`linxiv`**. This login does one thing, the setup: it has no
shell and can't run any other command. The same screens as at the board
appear (see [below](#the-setup-screens)). When you choose "Set up", the
`setup` login is removed and you're told to log in as yourself:

```bash
ssh yourname@linxiv.local
```

**Set the board up as soon as it's on your network.** Until you do, anyone
on the same network who knows this guide could log in as `setup` and set it
up first. If that ever happens, write the card again.

If `ssh` says the host key changed, it's because an earlier board (or
earlier card) answered as `linxiv.local`. Remove the old key with
`ssh-keygen -R linxiv.local` and try again.

### Or: an Armbian preset

Armbian's own first-boot file (a "preset") can make your account and join
Wi-Fi with nobody typing anything, not even over SSH. The linXiv setup then
sees the account exists, stays out of the way, and removes the `setup`
login. Write the preset and copy it onto the card as described in
[orange-pi.md](orange-pi.md), steps 3 and 4, then `ssh yourname@linxiv.local`
(the image announces that name on your network, so the address scan in
orange-pi.md step 5 isn't needed). The preset's passwords pass through your
computer and sit on the card until the first boot deletes the file.

### The setup screens

Whether at the board or over SSH, the setup asks, one screen at a time, for:

1. your keyboard layout (screen and keyboard only);
2. your user name, and a password typed twice. This account runs the board
   and can use `sudo`;
3. the root password: the same one, or a different one;
4. your timezone, for example `America/Chicago`;
5. the device name. The board answers on your network as `<name>.local`.
   The default is `linxiv`.

- **Esc or Back** returns to the screen before, keeping what you typed.
- **Names are converted, not refused.** If you type `QPAL Lab` as the device
  name, the setup offers `qpal-lab` and says why: names are lowercase, and
  spaces become dashes. Choose "Use it", or "Change it" to edit what you
  typed.
- **Nothing changes until "Set up"** on the last screen, which lists your
  answers.
- **To leave without finishing**, press Esc on the first screen and choose
  "Leave". The session ends, and the setup starts again at the next login.
- **Only one setup counts.** The board offers the setup on its screen, its
  serial port and over SSH at once. The first to reach "Set up" wins; the
  others then say the board is already set up.

## 5. Use the node

Logging in as your user, over SSH or at the board, shows a short status
screen and opens the admin menu:

| Menu | What it does |
|---|---|
| Node | health, the admin page address and its token, the Node Address, the log, restart |
| Remote Query members | who may query this node over the relay, and their roles |
| Settings | everything the web admin page can set |
| Database | back up now; import a `.db` file |
| Users | the board's own accounts: add, change a password, make an admin, remove |
| Updates | install a new node version; go back to the previous one |
| Device | Wi-Fi, device name, timezone, reboot |

"Exit to the shell" leaves the menu. Every entry is also a command, so it
works over SSH: `linxiv-admin help` lists them, and `help` at the shell shows
the main ones.

**The web admin page** is at `http://linxiv.local:8000/admin` (or your device
name). It asks for the node's token, which this prints:

```bash
sudo linxiv-admin token
```

The page has no encryption (HTTP, not HTTPS), so the token crosses your
Wi-Fi in the clear each time the page loads. That is fine on a home network
you trust. On any other network, see
[the packaging README](../../packaging/orange-pi/README.md#administration)
for reaching the page through SSH instead.

**Back up `/etc/linxiv/node.env`.** The first boot writes this board's token
and key passphrase there. Losing the passphrase gives the node a new identity
and a new Node Address, so anyone who reaches your node by that address
loses it.

```bash
ssh yourname@linxiv.local sudo cat /etc/linxiv/node.env > linxiv-node.env
chmod 600 linxiv-node.env
```

## 6. Update the node later

Build again (step 1), then copy the node file to the board and install it:

```bash
scp dist/orange-pi/linxiv-node-<version>-arm64.tar.gz yourname@linxiv.local:
ssh yourname@linxiv.local sudo linxiv-admin update linxiv-node-<version>-arm64.tar.gz
```

The update copies the database first. If the new version doesn't start
within five minutes, the board goes back to the old version and the copy of
the database by itself. There's no need to write a new card.

## If something goes wrong

- **The board never appears on the network.** It has no Wi-Fi settings, or
  they're wrong: check `wifi.yaml` for the name, password and quotes. Or
  connect a screen and keyboard (or the serial adapter), log in, and use
  **Device > Network and Wi-Fi**.
- **The screen stays blank.** Unplug the power, connect the screen, then
  plug the power back in: the screen has to be there when the board starts.
  Check the cable is in the micro-HDMI port and the power LED is lit. If
  it's still blank, set the board up over SSH (step 4), log in and ask the
  board what it sees:

  ```bash
  cat /sys/class/drm/card*-HDMI-A-*/status     # "connected": the screen was found
  cat /sys/class/drm/card*-HDMI-A-*/modes      # empty: the screen didn't report its sizes
  cat /proc/fb                                 # empty: nothing to draw the console on
  sudo dmesg | grep -iE 'hdmi|drm|edid'        # errors from the display driver
  ```

  "disconnected" points at the cable, the adapter or the screen. "connected"
  with a blank screen points at the board's software; include the last
  command's output when you report it.
- **`ssh setup@linxiv.local` says "Permission denied"** with the password
  `linxiv`: the board is already set up (on another console, or by a
  preset), and the setup login is gone. Log in as the user that was made.
- **`linxiv.local` doesn't resolve** on your computer. Your computer needs
  mDNS: on Linux that's avahi (`nss-mdns`). Find the board's address in your
  router's list of devices and use that instead.
- **The menu or setup won't open**, or the node won't start. Log in and run
  `sudo linxiv-admin status`, then `sudo linxiv-admin logs`.

More detail on everything above, including how the image is built and what
runs on the board, is in
[the packaging README](../../packaging/orange-pi/README.md).
