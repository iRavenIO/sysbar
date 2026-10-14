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

## Incident popup

When the GPU logs an error, or RAM, swap or memory pressure turns red, a popup
drops down by itself and shows where the RAM and CPU of the bar go. Its rows
add up to the bar: the last line is the total, read the same way as the RAM
and CPU tiles. RAM per row is private memory (RssAnon), the part that counts as
"used" on the bar; RSS would count shared libraries and cached files again in
every process.

Bright rows are apps that may be closed: choose with the arrows or the mouse;
Enter (or a click) twice closes the app: it is asked to quit, and ended by
force after 3 s. Esc dismisses it for 5 minutes. A Claude session (named
after its folder, e.g. `claude: susu`) is closable as one row with everything
it started; the first Enter warns that this stops the agent's work. Dim rows
are kept and cannot be chosen: services (systemd would start them again), the
desktop, "everything else", swap held in RAM by zram, and "kernel & shared
memory" (whatever no process owns: kernel, page tables, shared memory). The
three heaviest closable rows are always listed.

An app is one systemd scope the desktop launched; in a terminal it is named
after what runs inside. Never offered: the desktop itself (Hyprland, the bar,
Xwayland, PipeWire, portals) and services. A terminal app never takes a
Claude session with it: a Claude session closes only from its own row.

It is built not to hang when the system does: it lives in the running sysbar
(nothing is started), draws in software, reads /proc directly, never waits on
another program, keeps its code locked in RAM, and the systemd watchdog
restarts it if its loop stops for 10 s.

`sysbar --apps` prints what the popup shows now (`x` marks what it offers to close). To try it safely on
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
