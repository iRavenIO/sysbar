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

Colours for background, labels and warnings come from the current Omarchy theme.
