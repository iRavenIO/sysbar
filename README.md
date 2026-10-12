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
