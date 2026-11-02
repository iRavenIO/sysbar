# sysbar

A thin system monitor row under the Omarchy bar (Hyprland, wlr-layer-shell).

Nine tiles, each with a two minute line chart, sampled every 2 s:
CPU, RAM, SWAP, MEM PSI (memory pressure), IO (share of time everything waited
on disk or file IO), LOAD, NET (down and up), DISK free, and GPU.

GPU counts `virtio_gpu ... ERROR` lines in the kernel log (`/dev/kmsg`). On this
VM those errors come a few minutes before the desktop freezes, so the tile turns
red and flashes, and `say` (susu) warns once every 10 minutes at most.

Drawing is done in software into shared memory, never on the GPU. It uses about
7 MB of memory and well under 0.1% CPU.

## Process list and incident popup

Super Alt Delete (`sysbar --show`) opens the process list: everything running,
as a tree, heaviest first. The same list drops down by itself when the GPU
logs an error, or RAM, swap or memory pressure turns red.

- Top level: one row per app (all its windows together, e.g. "foot (4
  running)"), Claude Code (every session), your services, the desktop, and
  the system (root and other users). Inside are the instances (a window, a
  session, a service), inside those the processes.
- The rows add up to the bar: RAM per row is private memory (RssAnon), the
  part that counts as "used" on the bar (RSS would count shared libraries and
  cached files again in every process). "swap in RAM (zram)" and "kernel &
  shared memory" are rows too, and the last line is the total, read the same
  way as the RAM and CPU tiles.
- Keys: arrows move, Right opens a group (again: go in), Left folds it (again:
  go to its group), Page Up/Down, Home/End, the mouse wheel. A click selects,
  a click on the selected row opens or folds it.
- Enter twice closes the selected row: a process, an instance, or a whole
  group with everything in it. Processes are asked to quit and ended by force
  after 3 s; a service is stopped (`systemctl stop`), so it does not come
  straight back. Closing a Claude session warns that it ends the session.
  Esc closes the list (after an incident: for 5 minutes).
- Dim rows are locked, and Enter on one says why: the desktop core (Hyprland,
  the bar, PipeWire, portals, dbus, sysbar itself), what `contrib/core.txt`
  names, and a terminal with a Claude session running inside it (closing it
  would end Claude by accident). A group closes only when all of it may.
- Root and other users' processes and system services close through the
  `sysbar-close` helper; until it is installed they stay locked:

      sudo sh contrib/install-close.sh

  It needs no password, so it guards itself: never PID 1 or a kernel thread,
  never what `core.txt` names (systemd, journald, udevd, logind, dbus, sshd,
  NetworkManager, tailscaled, sddm, ...), a PID only while its start time
  still matches, and every close is logged (`journalctl -t sysbar-close`).

It is built not to hang when the system does: it lives in the running sysbar
(nothing is started), draws in software, reads /proc directly, never waits on
another program, keeps its code locked in RAM, and the systemd watchdog
restarts it if its loop stops for 10 s.

`sysbar --apps` prints the list (`--all` with every group open; `x` marks what may be closed). To try it safely on
dummies: `SYSBAR_TEST_ONLY=name SYSBAR_TEST_POPUP="text" sysbar` offers only
scopes whose name contains `name`.

## Free up memory and disk

Super Alt C (`sysbar --free`), or Tab in the process list, shows what can be
freed, how much, and what freeing it costs. Enter twice, or two clicks,
frees the selected row; Tab goes back to the process list; dim rows are
locked and Enter on one says why.

- **Free RAM now** does it all in one go: writes dirty pages, drops the
  clean file cache, compacts zram and free memory, then brings swap back
  into RAM if all of it fits with 1G to spare (with zram that takes more RAM
  than it gives back, so it is skipped otherwise, and the row says so).
- **Clean everything safe** empties, in one go, all that comes back by
  itself: build and download caches (go-build, uv, pip, chromium, yay,
  tracker3, next-swc, node-gyp, bun, gopls, npm, ...), crash dumps, the
  journal down to 100M and old pacman package versions, then runs `fstrim`
  to hand the space back to the Mac's disk image.
- Below a line, what only you should decide on, biggest first, each on its
  own: downloaded models (huggingface), the Go module cache, the kx index,
  the trash, and any `~/.cache` folder over 20M that sysbar does not know.
- The disk is measured on a worker thread when the list opens; rows appear
  as they are measured. `sysbar --freeable` prints the list, with what the
  two big rows do.
- Caches in your home are emptied by sysbar itself, as you: only a folder
  right inside `~/.cache` or one of the few above, never following a link,
  never entering another filesystem.
- What needs root (Free RAM now, crash dumps, the journal, packages, fstrim)
  asks for your password in the popup when you press it, and runs the
  built-in `contrib/sysbar-clean` through `sudo -S -k`. The password goes
  to sudo only and is wiped from memory right after. The script takes one
  action name from a fixed list (`free-ram`, `journal`, `coredumps`,
  `pacman`, `fstrim`), never a path, and logs every run
  (`journalctl -t sysbar-clean`). To skip the password, install a root-owned
  copy that runs without one:

      sudo sh contrib/install-clean.sh

- Freeing runs on a worker thread with normal scheduling, nice 10 and the
  lowest disk priority, so the row, the popup and the desktop stay quick.
  One thing at a time; the foot line says how much was freed, and sysbar's
  log (`journalctl --user -u sysbar`) keeps what was freed.

## Keys

sysbar binds its own keys through Hyprland's control socket (Lua `eval`), and
again after every config reload: Super Alt Delete and Super Alt Backspace
(process list), Super Alt C (Free up). A key that is already bound, in
`bindings.lua` say, is left as it is. Nothing is written to a config file;
`hyprctl binds` shows them. `SYSBAR_KEYS=none` turns this off.

## Build and install

    cargo build --release
    install -m755 target/release/sysbar ~/.local/bin/sysbar
    cp contrib/sysbar.service ~/.config/systemd/user/
    systemctl --user daemon-reload
    systemctl --user enable --now sysbar

`sysbar --once` prints one sample and exits.

## Settings

- `SYSBAR_FONT`: font file (default: `fc-match monospace`)
- `SYSBAR_GPU_PATTERN`: kernel log text marking a GPU error (default `virtio_gpu`)
- `SYSBAR_KEYS=none`: do not bind keys

Colours for background, labels and warnings come from the current Omarchy theme.
