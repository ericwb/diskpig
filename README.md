# 🐷 diskpig

A small disk-usage CLI, the sibling of [mempig](https://github.com/ericwb/mempig). It shows how full your disk is and which files are the pigs, or which folders they're hiding in.

```
🐷 diskpig  v0.1.0

  Disk    ████████████████████████████████████████████▌·····  409.9G / 460.4G  89%
          free 50.5G  ·  scanned ~ in 5.8s: 1,256,163 files, 305.7G

  The pigs  (top 5 files, 79.7G)

    #     SIZE      %      AGE                PATH
    1    27.4G   5.9%      now  ████████████  ~/.colima/_lima/colima/diffdisk 🐷🐷🐷
    2    17.4G   3.8%      8mo  ███████▋····  ~/.lmstudio/models/lmstudio-community/gemma-4-31B-it-GGUF/gemma-4-31B-it-Q4_K_M.gguf 🐷🐷
    3    15.6G   3.4%      8mo  ██████▊·····  ~/.lmstudio/models/lmstudio-community/gemma-4-26B-A4B-it-GGUF/gemma-4-26B-A4B-it-Q4_K_M.gguf 🐷🐷
    4    11.3G   2.4%       1y  ████▉·······  ~/.lmstudio/models/lmstudio-community/gpt-oss-20b-GGUF/gpt-oss-20b-MXFP4.gguf 🐷🐷
    5     8.0G   1.7%      7mo  ███▌········  ~/Virtual Machines.localized/Ubuntu 64-bit Arm 24.04.4.vmwarevm/Ubuntu 64-bit Arm 24.04.4-8931dc79.vmem 🐷
```

It's a single native Rust binary for macOS and Linux. The directory walk runs in parallel, so a home directory with a million files takes a few seconds.

## Install

**macOS**, with [Homebrew](https://brew.sh):

```sh
brew install ericwb/tap/diskpig
```

Upgrade later with `brew upgrade diskpig`. (This also works with Homebrew on Linux.)

**Linux** (or macOS without Homebrew): prebuilt binaries for Linux (x86_64, ARM64) and macOS (Intel, Apple Silicon) are attached to each [release](https://github.com/ericwb/diskpig/releases):

```sh
tar -xzf diskpig-*.tar.gz && cp diskpig-*/diskpig ~/.local/bin/
```

The macOS binaries aren't notarized. If Gatekeeper blocks one, run `xattr -d com.apple.quarantine diskpig`.

Or build from source:

```sh
cargo install --path .        # puts diskpig in ~/.cargo/bin
# or build and copy it yourself:
cargo build --release && cp target/release/diskpig ~/.local/bin/
```

## Usage

| Command | What it does |
|---|---|
| `diskpig` | Disk summary and the 10 biggest files in your home directory |
| `diskpig ~/Downloads` | Look somewhere else |
| `sudo diskpig -n 25 /` | The top 25 on the whole system |
| `diskpig -d` | Rank folders instead of files (like `du -d1 \| sort`) |
| `diskpig -d --depth 2 ~/Library` | Rank folders up to two levels down |
| `diskpig -f .iso` | Only count files whose name contains the text (case-insensitive) |
| `diskpig -d -f .mp4` | Which folders hold the most `.mp4` files |
| `diskpig -x /` | Stay on one filesystem; don't descend into other mounts |
| `diskpig --apparent` | Measure file lengths instead of disk space used |

The AGE column shows when each file was last modified, which helps spot old downloads and stale VM images. In `-d` mode it becomes FILES, the number of files under each folder.

Paths are always shown in full, so you can copy them. They are also links: in terminals that support them (Ghostty, iTerm2, WezTerm, kitty), hold Cmd on macOS or Ctrl elsewhere and click a path to open the file, or the folder in Finder.

Pig snouts mark heavy hitters: 🐷 at 0.5% or more of the disk, 🐷🐷 at 2% or more, 🐷🐷🐷 at 5% or more.

Sizes are the disk space a file actually occupies, like `du`, so a sparse 100G VM disk that holds 27G shows as 27G. Hard-linked files are counted once, symlinks are never followed, and a directory reachable by two paths (macOS firmlinks, bind mounts) is scanned once. On Linux, `/proc`, `/sys`, `/dev` and `/run` are skipped.

diskpig skips directories it can't read and tells you how many there were. Run it with `sudo` to include them. On macOS, folders such as Mail and Messages are also protected by privacy controls, so to include them, give your terminal Full Disk Access in System Settings → Privacy & Security. diskpig only reads; it never deletes anything.

Set `NO_COLOR` or pass `--no-color` to turn off colors.

Run `diskpig --help` for the full reference, or `man diskpig` if you installed with Homebrew. The man page is also in [`man/`](man/).
