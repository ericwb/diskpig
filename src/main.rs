//! diskpig - see how full your disk is, and which files are the pigs.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ffi::CString;
use std::io::{self, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;

const PIG: &str = "\u{1F437}";
const VERSION: &str = env!("CARGO_PKG_VERSION");

// ------------------------------------------------------------------ CLI

// NOTES and EXAMPLES appear after `--help` (not `-h`) and in the man page.
const NOTES: &[&str] = &[
    "Sizes are the disk space a file actually takes up (its allocated blocks), \
     so sparse files such as VM and Docker disk images show their real \
     footprint. Pass --apparent to measure file lengths instead.",
    "Pig snouts mark heavy hitters: one at 0.5% or more of the disk, two at 2% \
     or more, three at 5% or more.",
    "Hard-linked files are counted once and symlinks are never followed. A \
     directory reachable by two paths (macOS firmlinks, bind mounts) is \
     scanned once.",
    "\"Used\" disk space is everything that isn't available to you. On macOS \
     that includes the other APFS volumes sharing the container, as Finder \
     shows it; on Linux it includes blocks reserved for root.",
    "Directories diskpig can't read are skipped and counted. Run with sudo to \
     include them. On macOS, protected folders such as Mail and Messages also \
     need Full Disk Access for your terminal.",
    "Paths are links: in terminals that support them, such as Ghostty, \
     iTerm2, WezTerm and kitty, cmd-click (macOS) or ctrl-click opens the \
     file or folder.",
    "Set NO_COLOR or pass --no-color to turn off colors.",
];

const EXAMPLES: &[(&str, &str)] = &[
    ("diskpig", "The 10 biggest files in your home directory"),
    (
        "sudo diskpig -n 25 /",
        "The 25 biggest files on the whole system",
    ),
    (
        "diskpig -d",
        "Which folders in your home directory are biggest",
    ),
    (
        "diskpig -d --depth 2 ~/Library",
        "Biggest folders up to two levels down",
    ),
    (
        "diskpig -f .iso ~/Downloads",
        "Only files with \".iso\" in their name",
    ),
    ("diskpig -x /", "Stay on the root filesystem"),
];

fn after_long_help() -> String {
    let mut out = String::new();
    for note in NOTES {
        let mut line = String::new();
        for word in note.split_whitespace() {
            if !line.is_empty() && line.len() + 1 + word.len() > 79 {
                out += &line;
                out.push('\n');
                line.clear();
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line += word;
        }
        out += &line;
        out += "\n\n";
    }
    out += "Examples:";
    for (cmd, what) in EXAMPLES {
        out += &format!("\n  {cmd:<31} {what}");
    }
    out
}

#[derive(Parser)]
#[command(
    name = "diskpig",
    version,
    about = "Show how full your disk is, and the files hogging it.",
    after_long_help = after_long_help()
)]
struct Cli {
    /// Where to look (default: your home directory)
    #[arg(value_name = "PATH")]
    path: Option<PathBuf>,
    /// How many pigs to show
    #[arg(short, long, default_value_t = 10)]
    num: usize,
    /// Rank directories by total size instead of single files
    #[arg(short, long)]
    dirs: bool,
    /// With --dirs, how many levels below PATH to rank
    #[arg(long, value_name = "N", default_value_t = 1,
          value_parser = clap::value_parser!(u32).range(1..))]
    depth: u32,
    /// Only count files whose name contains this text (case-insensitive)
    #[arg(short, long, value_name = "TEXT")]
    filter: Option<String>,
    /// Stay on PATH's filesystem; don't descend into other mounts
    #[arg(short = 'x', long)]
    one_file_system: bool,
    /// Measure apparent size (file length) instead of disk space used
    #[arg(long)]
    apparent: bool,
    /// Disable colors
    #[arg(long)]
    no_color: bool,
}

// ------------------------------------------------------------------ formatting

static COLOR: AtomicBool = AtomicBool::new(false);
/// Output is a terminal: make paths clickable.
static TTY: AtomicBool = AtomicBool::new(false);

fn paint(code: &str, s: &str) -> String {
    if COLOR.load(Ordering::Relaxed) {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}
fn bold(s: &str) -> String {
    paint("1", s)
}
fn dim(s: &str) -> String {
    paint("2", s)
}
fn red(s: &str) -> String {
    paint("31", s)
}
fn yellow(s: &str) -> String {
    paint("33", s)
}
fn green(s: &str) -> String {
    paint("32", s)
}
fn pink(s: &str) -> String {
    paint("95", s)
}

fn heat(frac: f64, s: &str) -> String {
    if frac >= 0.9 {
        red(s)
    } else if frac >= 0.75 {
        yellow(s)
    } else {
        green(s)
    }
}

fn human(bytes: u64) -> String {
    let mut n = bytes as f64;
    for unit in ["B", "K", "M", "G", "T", "P"] {
        if n < 1024.0 || unit == "P" {
            return if unit == "B" || unit == "K" {
                format!("{n:.0}{unit}")
            } else {
                format!("{n:.1}{unit}")
            };
        }
        n /= 1024.0;
    }
    unreachable!()
}

/// 1234567 -> "1,234,567"
fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// How long ago a modification time was: "now", "5m", "3h", "12d", "4mo", "2y".
fn age(mtime: i64, now: i64) -> String {
    let secs = now.saturating_sub(mtime);
    match secs {
        ..60 => "now".into(),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => format!("{}h", secs / 3_600),
        86_400..5_184_000 => format!("{}d", secs / 86_400), // up to 60 days
        5_184_000..31_536_000 => format!("{}mo", secs / 2_592_000),
        _ => format!("{}y", secs / 31_536_000),
    }
}

fn bar(frac: f64, width: usize) -> String {
    const PARTIALS: [char; 7] = ['▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let frac = frac.clamp(0.0, 1.0);
    let exact = frac * width as f64;
    let full = exact as usize;
    let mut filled: String = "█".repeat(full);
    let rem = exact - full as f64;
    if full < width && rem >= 1.0 / 7.0 {
        filled.push(PARTIALS[((rem * 7.0) as usize).min(6)]);
    }
    let used = filled.chars().count();
    filled + &dim(&"·".repeat(width - used))
}

fn term_width() -> usize {
    // SAFETY: TIOCGWINSZ only writes into the winsize struct we pass.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            return ws.ws_col as usize;
        }
    }
    std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(100)
}

/// A file name can hold anything, including escape sequences and newlines that
/// would redraw the terminal or fake a row. Show those as "?".
fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Show paths under $HOME as ~/...
fn display_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home {
        if let Ok(rest) = path.strip_prefix(home) {
            return if rest.as_os_str().is_empty() {
                "~".into()
            } else {
                printable(&format!("~/{}", rest.display()))
            };
        }
    }
    printable(&path.display().to_string())
}

/// Wrap text in an OSC 8 hyperlink to a local file, so terminals that
/// support it (Ghostty, iTerm2, WezTerm, kitty, ...) open it on click.
fn link(path: &Path, text: &str) -> String {
    if !TTY.load(Ordering::Relaxed) {
        return text.to_string();
    }
    format!("\x1b]8;;{}\x1b\\{text}\x1b]8;;\x1b\\", file_url(path))
}

/// file:// URL for an absolute path, percent-encoding anything unsafe.
fn file_url(path: &Path) -> String {
    let mut url = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            url.push(b as char);
        } else {
            url += &format!("%{b:02X}");
        }
    }
    url
}

/// Dim the directory part of a path, leaving the last component plain.
fn paint_path(s: &str) -> String {
    match s.rfind('/') {
        Some(i) if i + 1 < s.len() => dim(&s[..=i]) + &s[i + 1..],
        _ => s.to_string(),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .and_then(|h| h.canonicalize().ok())
}

// ------------------------------------------------------------------ disk

struct DiskInfo {
    total: u64,
    avail: u64,
}

#[allow(clippy::useless_conversion)] // field types differ between macOS and Linux
fn disk_info(path: &Path) -> Option<DiskInfo> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs writes into the struct we pass; c is NUL-terminated.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut s) != 0 {
            return None;
        }
        let frag = u64::from(s.f_frsize);
        Some(DiskInfo {
            total: u64::from(s.f_blocks) * frag,
            avail: u64::from(s.f_bavail) * frag,
        })
    }
}

// ------------------------------------------------------------------ scanning

struct ScanOpts {
    /// How many entries to keep.
    top: usize,
    /// Some(depth) ranks directories down to that depth; None ranks files.
    dirs_depth: Option<usize>,
    /// Lowercased name filter.
    filter: Option<String>,
    one_file_system: bool,
    apparent: bool,
}

/// One row of results: a file, or a directory's total in --dirs mode.
#[derive(Debug, Clone, PartialEq)]
struct Hit {
    size: u64,
    /// Files counted (1 for a single file).
    files: u64,
    /// Modification time, for files.
    mtime: Option<i64>,
    path: PathBuf,
}

#[derive(Default)]
struct Scan {
    files: u64,
    dirs: u64,
    bytes: u64,
    unreadable: u64,
    hits: Vec<Hit>,
}

/// What one worker thread collects.
#[derive(Default)]
struct Tally {
    files: u64,
    dirs: u64,
    bytes: u64,
    unreadable: u64,
    /// Min-heap of the biggest files seen: (size, path, mtime).
    top: BinaryHeap<Reverse<(u64, PathBuf, i64)>>,
    /// --dirs mode: directory -> (bytes, files).
    buckets: HashMap<PathBuf, (u64, u64)>,
}

struct Queue {
    dirs: Vec<PathBuf>,
    busy: usize,
}

/// A parallel directory walk shared by the worker threads.
struct Walk<'a> {
    root: &'a Path,
    root_dev: u64,
    opts: &'a ScanOpts,
    queue: Mutex<Queue>,
    wake: Condvar,
    seen_dirs: Mutex<HashSet<(u64, u64)>>,
    seen_links: Mutex<HashSet<(u64, u64)>>,
    /// With a filter: hard-linked files already reported under a matching name.
    matched_links: Mutex<HashSet<(u64, u64)>>,
    progress_files: AtomicU64,
    progress_bytes: AtomicU64,
}

/// Kernel filesystems that are not real disk usage and are slow or risky to walk.
fn is_virtual(path: &Path) -> bool {
    let skip: &[&str] = if cfg!(target_os = "linux") {
        &["/proc", "/sys", "/dev", "/run"]
    } else {
        &["/dev"]
    };
    skip.iter().any(|s| path == Path::new(s))
}

/// Listing an iCloud folder that isn't on this Mac would make macOS download
/// it. Turn that off for this thread: such folders then fail with EDEADLK.
#[cfg(target_os = "macos")]
fn leave_icloud_alone() {
    // From <sys/resource.h>; the libc crate doesn't have them.
    const IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES: libc::c_int = 3;
    const IOPOL_SCOPE_THREAD: libc::c_int = 1;
    const IOPOL_MATERIALIZE_DATALESS_FILES_OFF: libc::c_int = 1;
    unsafe extern "C" {
        fn setiopolicy_np(
            iotype: libc::c_int,
            scope: libc::c_int,
            policy: libc::c_int,
        ) -> libc::c_int;
    }
    // SAFETY: sets an I/O policy for the calling thread only. If it fails we
    // scan as before.
    unsafe {
        setiopolicy_np(
            IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES,
            IOPOL_SCOPE_THREAD,
            IOPOL_MATERIALIZE_DATALESS_FILES_OFF,
        );
    }
}

#[cfg(not(target_os = "macos"))]
fn leave_icloud_alone() {}

/// An iCloud folder that isn't downloaded: it takes up no space here, so it
/// isn't one we failed to read.
fn not_downloaded(e: &io::Error) -> bool {
    cfg!(target_os = "macos") && e.raw_os_error() == Some(libc::EDEADLK)
}

impl Walk<'_> {
    fn size(&self, meta: &std::fs::Metadata) -> u64 {
        if self.opts.apparent {
            meta.len()
        } else {
            meta.blocks() * 512
        }
    }

    fn should_descend(&self, path: &Path, meta: &std::fs::Metadata) -> bool {
        if self.opts.one_file_system && meta.dev() != self.root_dev {
            return false;
        }
        if is_virtual(path) {
            return false;
        }
        self.seen_dirs
            .lock()
            .unwrap()
            .insert((meta.dev(), meta.ino()))
    }

    fn work(&self) -> Tally {
        let mut t = Tally::default();
        loop {
            let next = {
                let mut q = self.queue.lock().unwrap();
                loop {
                    if let Some(d) = q.dirs.pop() {
                        q.busy += 1;
                        break Some(d);
                    }
                    if q.busy == 0 {
                        break None;
                    }
                    q = self.wake.wait(q).unwrap();
                }
            };
            let Some(dir) = next else {
                self.wake.notify_all();
                return t;
            };
            self.visit(&dir, &mut t);
            let mut q = self.queue.lock().unwrap();
            q.busy -= 1;
            if q.busy == 0 && q.dirs.is_empty() {
                self.wake.notify_all();
            }
        }
    }

    fn visit(&self, dir: &Path, t: &mut Tally) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                if !not_downloaded(&e) {
                    t.unreadable += 1;
                }
                return;
            }
        };
        t.dirs += 1;
        let mut subdirs = Vec::new();
        let (mut here_bytes, mut here_files, mut all_bytes, mut all_files) = (0, 0, 0, 0);
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    if !not_downloaded(&e) {
                        t.unreadable += 1;
                    }
                    continue;
                }
            };
            // DirEntry::metadata doesn't follow symlinks.
            let Ok(meta) = entry.metadata() else {
                continue; // vanished mid-scan
            };
            if meta.is_dir() {
                let path = entry.path();
                if self.should_descend(&path, &meta) {
                    subdirs.push(path);
                }
                continue;
            }
            // A hard-linked file counts once, under whichever name comes first.
            let linked = meta.nlink() > 1;
            let id = (meta.dev(), meta.ino());
            let first = !linked || self.seen_links.lock().unwrap().insert(id);
            let size = self.size(&meta);
            if first {
                all_files += 1;
                all_bytes += size;
            }
            if let Some(f) = &self.opts.filter {
                if !entry
                    .file_name()
                    .to_string_lossy()
                    .to_lowercase()
                    .contains(f.as_str())
                {
                    continue;
                }
                // That first name may not be one that matches, so with a
                // filter it is reported under the first name that does.
                if linked && !self.matched_links.lock().unwrap().insert(id) {
                    continue;
                }
            } else if !first {
                continue;
            }
            here_files += 1;
            here_bytes += size;
            if self.opts.dirs_depth.is_none() {
                let qualifies = t.top.len() < self.opts.top
                    || t.top.peek().is_some_and(|Reverse((min, ..))| size > *min);
                if qualifies {
                    if t.top.len() >= self.opts.top {
                        t.top.pop();
                    }
                    t.top.push(Reverse((size, entry.path(), meta.mtime())));
                }
            }
        }
        t.files += all_files;
        t.bytes += all_bytes;
        self.progress_files.fetch_add(all_files, Ordering::Relaxed);
        self.progress_bytes.fetch_add(all_bytes, Ordering::Relaxed);
        if let (Some(depth), true) = (self.opts.dirs_depth, here_files > 0) {
            self.add_to_buckets(dir, depth, here_bytes, here_files, t);
        }
        if !subdirs.is_empty() {
            self.queue.lock().unwrap().dirs.extend(subdirs);
            self.wake.notify_all();
        }
    }

    /// Credit a directory's files to each of its ancestors down to `depth`
    /// levels below the root. Files directly in the root get the root's own row.
    fn add_to_buckets(&self, dir: &Path, depth: usize, bytes: u64, files: u64, t: &mut Tally) {
        let Ok(rel) = dir.strip_prefix(self.root) else {
            return;
        };
        let mut add = |p: PathBuf| {
            let e = t.buckets.entry(p).or_default();
            e.0 += bytes;
            e.1 += files;
        };
        if rel.as_os_str().is_empty() {
            add(self.root.to_path_buf());
            return;
        }
        let mut p = self.root.to_path_buf();
        for c in rel.components().take(depth) {
            p.push(c);
            add(p.clone());
        }
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Walk `root` (a canonical path) and return the biggest files or directories.
fn scan(root: &Path, opts: &ScanOpts, show_progress: bool) -> io::Result<Scan> {
    let meta = std::fs::symlink_metadata(root)?;
    if !meta.is_dir() {
        let size = if opts.apparent {
            meta.len()
        } else {
            meta.blocks() * 512
        };
        return Ok(Scan {
            files: 1,
            bytes: size,
            hits: vec![Hit {
                size,
                files: 1,
                mtime: Some(meta.mtime()),
                path: root.to_path_buf(),
            }],
            ..Scan::default()
        });
    }
    std::fs::read_dir(root)?; // fail loudly if the root itself is unreadable

    let walk = Walk {
        root,
        root_dev: meta.dev(),
        opts,
        queue: Mutex::new(Queue {
            dirs: vec![root.to_path_buf()],
            busy: 0,
        }),
        wake: Condvar::new(),
        seen_dirs: Mutex::new(HashSet::from([(meta.dev(), meta.ino())])),
        seen_links: Mutex::new(HashSet::new()),
        matched_links: Mutex::new(HashSet::new()),
        progress_files: AtomicU64::new(0),
        progress_bytes: AtomicU64::new(0),
    };
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(4, 16);
    let done = AtomicBool::new(false);

    let tallies: Vec<Tally> = std::thread::scope(|s| {
        if show_progress {
            s.spawn(|| {
                let mut err = io::stderr();
                while !done.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    let _ = write!(
                        err,
                        "\r\x1b[2K  {} scanning… {} files, {}",
                        PIG,
                        commas(walk.progress_files.load(Ordering::Relaxed)),
                        human(walk.progress_bytes.load(Ordering::Relaxed))
                    );
                    let _ = err.flush();
                }
                let _ = write!(err, "\r\x1b[2K");
                let _ = err.flush();
            });
        }
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    leave_icloud_alone();
                    walk.work()
                })
            })
            .collect();
        let tallies = workers.into_iter().map(|w| w.join().unwrap()).collect();
        done.store(true, Ordering::Relaxed);
        tallies
    });

    let mut scan = Scan::default();
    let mut buckets: HashMap<PathBuf, (u64, u64)> = HashMap::new();
    for t in tallies {
        scan.files += t.files;
        scan.dirs += t.dirs;
        scan.bytes += t.bytes;
        scan.unreadable += t.unreadable;
        scan.hits
            .extend(t.top.into_iter().map(|Reverse((size, path, mtime))| Hit {
                size,
                files: 1,
                mtime: Some(mtime),
                path,
            }));
        for (path, (bytes, files)) in t.buckets {
            let e = buckets.entry(path).or_default();
            e.0 += bytes;
            e.1 += files;
        }
    }
    if opts.dirs_depth.is_some() {
        scan.hits = buckets
            .into_iter()
            .map(|(path, (size, files))| Hit {
                size,
                files,
                mtime: None,
                path,
            })
            .collect();
    }
    scan.hits
        .sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
    scan.hits.truncate(opts.top);
    Ok(scan)
}

// ------------------------------------------------------------------ rendering

fn render(cli: &Cli, root: &Path, disk: Option<&DiskInfo>, scan: &Scan, took: Duration) -> String {
    let cols = term_width();
    let home = home_dir();
    let home = home.as_deref();
    let mut out = Vec::new();
    out.push(format!(
        "{} {}",
        bold(&format!("{PIG} diskpig")),
        dim(&format!(" v{VERSION}"))
    ));
    out.push(String::new());

    let root_s = display_path(root, home);
    let scanned = format!(
        "scanned {root_s} in {:.1}s: {} files, {}",
        took.as_secs_f64(),
        commas(scan.files),
        human(scan.bytes)
    );
    // Percentages and snouts are relative to the disk, or to what we scanned.
    let whole = match disk {
        Some(d) if d.total > 0 => {
            let used = d.total.saturating_sub(d.avail);
            let frac = used as f64 / d.total as f64;
            let bw = cols.saturating_sub(40).clamp(10, 50);
            out.push(format!(
                "  Disk    {}  {} / {}  {}",
                heat(frac, &bar(frac, bw)),
                bold(&human(used)),
                human(d.total),
                heat(frac, &format!("{:.0}%", frac * 100.0)),
            ));
            out.push(dim(&format!(
                "          free {}  ·  {scanned}",
                human(d.avail)
            )));
            d.total
        }
        _ => {
            out.push(dim(&format!("  {scanned}")));
            scan.bytes
        }
    };
    out.push(String::new());

    let hint = (scan.unreadable > 0).then(|| {
        let extra = if cfg!(target_os = "macos") {
            " (and Full Disk Access)"
        } else {
            ""
        };
        dim(&format!(
            "  {} directories couldn't be read; run with sudo{extra} to include them",
            commas(scan.unreadable)
        ))
    });

    let kind = if cli.dirs { "directories" } else { "files" };
    if scan.hits.is_empty() {
        out.push(format!("  No {kind} matched."));
        if let Some(h) = hint {
            out.push(String::new());
            out.push(h);
        }
        return out.join("\n");
    }

    let shown: u64 = if cli.dirs {
        // Nested rows overlap, so sum only the top level ones.
        scan.hits
            .iter()
            .filter(|h| h.path == root || h.path.parent() == Some(root))
            .map(|h| h.size)
            .sum()
    } else {
        scan.hits.iter().map(|h| h.size).sum()
    };
    let matching = cli
        .filter
        .as_ref()
        .map(|f| format!(" matching {f:?}"))
        .unwrap_or_default();
    out.push(format!(
        "{}{}",
        bold("  The pigs"),
        dim(&format!(
            "  (top {} {kind}{matching}, {})",
            scan.hits.len(),
            human(shown)
        ))
    ));
    out.push(String::new());

    let small_bw = cols.saturating_sub(90).clamp(6, 12);
    let col4 = if cli.dirs { "FILES" } else { "AGE" };
    out.push(dim(&format!(
        "  {:>3}  {:>7}  {:>5}  {col4:>7}  {:small_bw$}  PATH",
        "#", "SIZE", "%", ""
    )));
    let now = now_secs();
    let biggest = scan.hits[0].size.max(1) as f64;
    for (i, h) in scan.hits.iter().enumerate() {
        let pf = if whole > 0 {
            h.size as f64 / whole as f64
        } else {
            0.0
        };
        let col4 = match h.mtime {
            Some(m) if !cli.dirs => age(m, now),
            _ => commas(h.files),
        };
        let snouts = PIG.repeat(if pf >= 0.05 {
            3
        } else if pf >= 0.02 {
            2
        } else if pf >= 0.005 {
            1
        } else {
            0
        });
        let mut p = display_path(&h.path, home);
        if cli.dirs && h.path != root {
            p.push('/');
        }
        if cli.dirs && h.path == root {
            p += " (files directly here)";
        }
        let line = format!(
            "  {:>3}  {}  {:>4.1}%  {col4:>7}  {}  {} {snouts}",
            i + 1,
            bold(&format!("{:>7}", human(h.size))),
            pf * 100.0,
            pink(&bar(h.size as f64 / biggest, small_bw)),
            link(&h.path, &paint_path(&p)),
        );
        out.push(line.trim_end().to_string());
    }
    if let Some(h) = hint {
        out.push(String::new());
        out.push(h);
    }
    out.join("\n")
}

// ------------------------------------------------------------------ main

fn main() {
    let cli = Cli::parse();
    TTY.store(io::stdout().is_terminal(), Ordering::Relaxed);
    COLOR.store(
        io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() && !cli.no_color,
        Ordering::Relaxed,
    );

    let target = cli
        .path
        .clone()
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    let root = match target.canonicalize() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("diskpig: {}: {e}", target.display());
            std::process::exit(1);
        }
    };
    let opts = ScanOpts {
        top: cli.num,
        dirs_depth: cli.dirs.then_some(cli.depth as usize),
        filter: cli.filter.as_ref().map(|f| f.to_lowercase()),
        one_file_system: cli.one_file_system,
        apparent: cli.apparent,
    };

    let start = Instant::now();
    let scan = match scan(&root, &opts, io::stderr().is_terminal()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("diskpig: {}: {e}", root.display());
            std::process::exit(1);
        }
    };
    let took = start.elapsed();
    let disk = disk_info(&root);
    println!("{}", render(&cli, &root, disk.as_ref(), &scan, took));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    /// Tests that flip the global COLOR flag must not run concurrently.
    static COLOR_LOCK: Mutex<()> = Mutex::new(());

    /// A fresh, canonical scratch directory, removed on drop.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("diskpig-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Scratch(p.canonicalize().unwrap())
        }
        fn file(&self, rel: &str, len: usize) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, vec![b'x'; len]).unwrap();
            p
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn opts(top: usize) -> ScanOpts {
        ScanOpts {
            top,
            dirs_depth: None,
            filter: None,
            one_file_system: false,
            apparent: true,
        }
    }

    fn names(scan: &Scan, root: &Path) -> Vec<String> {
        scan.hits
            .iter()
            .map(|h| h.path.strip_prefix(root).unwrap().display().to_string())
            .collect()
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human(0), "0B");
        assert_eq!(human(1023), "1023B");
        assert_eq!(human(1024), "1K");
        assert_eq!(human(1536 * 1024), "1.5M");
        assert_eq!(human(500 * 1024u64.pow(3)), "500.0G");
        assert_eq!(human(2 * 1024u64.pow(4)), "2.0T");
    }

    #[test]
    fn commas_group_thousands() {
        assert_eq!(commas(0), "0");
        assert_eq!(commas(999), "999");
        assert_eq!(commas(1000), "1,000");
        assert_eq!(commas(1234567), "1,234,567");
    }

    #[test]
    fn ages() {
        assert_eq!(age(1000, 1030), "now");
        assert_eq!(age(1000, 2000), "16m");
        assert_eq!(age(0, 300), "5m");
        assert_eq!(age(0, 3 * 3600), "3h");
        assert_eq!(age(0, 12 * 86400), "12d");
        assert_eq!(age(0, 120 * 86400), "4mo");
        assert_eq!(age(0, 800 * 86400), "2y");
        assert_eq!(age(100, 0), "now"); // future mtimes
    }

    #[test]
    fn bar_has_fixed_width() {
        let _guard = COLOR_LOCK.lock().unwrap();
        COLOR.store(false, Ordering::Relaxed);
        for frac in [0.0, 0.01, 0.33, 0.5, 0.999, 1.0, 1.5, -1.0] {
            assert_eq!(bar(frac, 20).chars().count(), 20, "frac {frac}");
        }
        assert_eq!(bar(1.0, 4), "████");
        assert_eq!(bar(0.5, 4), "██··");
    }

    #[test]
    fn file_urls_are_encoded() {
        assert_eq!(
            file_url(Path::new("/Users/pig/Virtual Machines/a#1.vmem")),
            "file:///Users/pig/Virtual%20Machines/a%231.vmem"
        );
        assert_eq!(
            file_url(Path::new("/tmp/caf\u{e9}")),
            "file:///tmp/caf%C3%A9"
        );
    }

    #[test]
    fn home_is_tilde() {
        let home = Path::new("/Users/pig");
        assert_eq!(display_path(Path::new("/Users/pig"), Some(home)), "~");
        assert_eq!(
            display_path(Path::new("/Users/pig/a/b"), Some(home)),
            "~/a/b"
        );
        assert_eq!(
            display_path(Path::new("/Users/piglet"), Some(home)),
            "/Users/piglet"
        );
        assert_eq!(display_path(Path::new("/tmp"), None), "/tmp");
    }

    #[test]
    fn control_characters_are_replaced() {
        assert_eq!(printable("firefox"), "firefox");
        assert_eq!(printable("Café 🐷"), "Café 🐷");
        assert_eq!(
            printable("zz\x1b[31mEVIL\r\nfake row\x07\u{9b}"),
            "zz?[31mEVIL??fake row??"
        );
    }

    #[test]
    fn paths_are_shown_without_control_characters() {
        let home = Path::new("/Users/pig");
        assert_eq!(
            display_path(Path::new("/Users/pig/a\nb\x1b[31m.bin"), Some(home)),
            "~/a?b?[31m.bin"
        );
        assert_eq!(display_path(Path::new("/tmp/a\rb"), None), "/tmp/a?b");
        // The link still points at the real file.
        assert_eq!(file_url(Path::new("/tmp/a\nb")), "file:///tmp/a%0Ab");
    }

    #[test]
    fn finds_biggest_files() {
        let s = Scratch::new("files");
        s.file("small.txt", 10);
        s.file("a/medium.bin", 1000);
        s.file("a/b/c/huge.iso", 5000);
        s.file("d/big.mp4", 3000);
        let scan = scan(&s.0, &opts(3), false).unwrap();
        assert_eq!(
            names(&scan, &s.0),
            ["a/b/c/huge.iso", "d/big.mp4", "a/medium.bin"]
        );
        assert_eq!(scan.files, 4);
        assert_eq!(scan.bytes, 9010);
        assert_eq!(scan.hits[0].size, 5000);
        assert!(scan.hits[0].mtime.is_some());
    }

    #[test]
    fn filter_is_case_insensitive() {
        let s = Scratch::new("filter");
        s.file("Movie.MP4", 100);
        s.file("x/clip.mp4", 50);
        s.file("x/huge.iso", 9999);
        let o = ScanOpts {
            filter: Some(".mp4".into()),
            ..opts(10)
        };
        let scan = scan(&s.0, &o, false).unwrap();
        assert_eq!(names(&scan, &s.0), ["Movie.MP4", "x/clip.mp4"]);
        assert_eq!(scan.files, 3, "unfiltered files still count as scanned");
    }

    #[test]
    fn ranks_directories_by_depth() {
        let s = Scratch::new("dirs");
        s.file("loose", 1);
        s.file("a/x", 100);
        s.file("a/deep/y", 400);
        s.file("b/z", 300);
        let o = ScanOpts {
            dirs_depth: Some(1),
            ..opts(10)
        };
        let scan1 = scan(&s.0, &o, false).unwrap();
        assert_eq!(names(&scan1, &s.0), ["a", "b", ""]);
        assert_eq!(
            scan1
                .hits
                .iter()
                .map(|h| (h.size, h.files))
                .collect::<Vec<_>>(),
            [(500, 2), (300, 1), (1, 1)]
        );

        let o = ScanOpts {
            dirs_depth: Some(2),
            ..opts(10)
        };
        let scan2 = scan(&s.0, &o, false).unwrap();
        assert_eq!(names(&scan2, &s.0), ["a", "a/deep", "b", ""]);
    }

    #[test]
    fn hardlinks_once_and_symlinks_not_followed() {
        let s = Scratch::new("links");
        let big = s.file("big", 4000);
        fs::hard_link(&big, s.0.join("big-again")).unwrap();
        let outside = Scratch::new("links-outside");
        outside.file("elsewhere", 8000);
        std::os::unix::fs::symlink(&outside.0, s.0.join("link-to-dir")).unwrap();
        std::os::unix::fs::symlink(&big, s.0.join("link-to-file")).unwrap();
        let scan = scan(&s.0, &opts(10), false).unwrap();
        assert_eq!(scan.hits[0].size, 4000);
        let total: u64 = scan.hits.iter().map(|h| h.size).sum();
        assert!(total < 5000, "hardlink counted twice or symlink followed");
        assert!(!names(&scan, &s.0).iter().any(|n| n.contains("elsewhere")));
    }

    #[test]
    fn filter_finds_hardlinks_by_any_name() {
        let s = Scratch::new("linkfilter");
        // Whichever name the directory lists first, each file has one that
        // matches and one that doesn't.
        for i in 0..20 {
            let log = s.file(&format!("f{i}.log"), 1000 + i);
            fs::hard_link(&log, s.0.join(format!("g{i}.txt"))).unwrap();
            fs::hard_link(&log, s.0.join(format!("h{i}.txt"))).unwrap();
        }
        for filter in [".txt", ".log"] {
            let mut o = opts(100);
            o.filter = Some(filter.into());
            let scan = scan(&s.0, &o, false).unwrap();
            assert_eq!(scan.files, 20, "{filter}");
            assert_eq!(scan.hits.len(), 20, "{filter}");
            assert!(names(&scan, &s.0).iter().all(|n| n.ends_with(filter)));

            o.dirs_depth = Some(1);
            let dirs = super::scan(&s.0, &o, false).unwrap();
            assert_eq!((dirs.hits[0].files, dirs.hits[0].size), (20, 20_190));
        }
    }

    #[test]
    fn sparse_files_use_allocated_size() {
        let s = Scratch::new("sparse");
        let f = fs::File::create(s.0.join("disk.img")).unwrap();
        f.set_len(256 * 1024 * 1024).unwrap();
        let apparent = scan(&s.0, &opts(1), false).unwrap();
        assert_eq!(apparent.hits[0].size, 256 * 1024 * 1024);
        let allocated = scan(
            &s.0,
            &ScanOpts {
                apparent: false,
                ..opts(1)
            },
            false,
        )
        .unwrap();
        assert!(
            allocated.hits[0].size < 1024 * 1024,
            "sparse file not sparse"
        );
    }

    #[test]
    fn single_file_root() {
        let s = Scratch::new("single");
        let f = s.file("only.bin", 123);
        let scan = scan(&f, &opts(10), false).unwrap();
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].size, 123);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn worker_threads_do_not_download_icloud_folders() {
        unsafe extern "C" {
            fn getiopolicy_np(iotype: libc::c_int, scope: libc::c_int) -> libc::c_int;
        }
        // On a thread of its own: the policy is per thread.
        let (before, after) = std::thread::spawn(|| {
            // SAFETY: reads this thread's I/O policy (type 3, thread scope).
            let before = unsafe { getiopolicy_np(3, 1) };
            leave_icloud_alone();
            (before, unsafe { getiopolicy_np(3, 1) })
        })
        .join()
        .unwrap();
        assert_ne!(before, 1, "materialisation was already off");
        assert_eq!(after, 1, "materialisation should be off");
        assert!(not_downloaded(&io::Error::from_raw_os_error(libc::EDEADLK)));
        assert!(!not_downloaded(&io::Error::from_raw_os_error(libc::EACCES)));
    }

    #[test]
    fn disk_info_is_sane() {
        let d = disk_info(Path::new("/")).unwrap();
        assert!(d.total > 0);
        assert!(d.avail <= d.total);
    }

    /// The pages in man/, generated from the CLI definition. Returns
    /// (file name, contents).
    fn man_pages() -> Vec<(String, String)> {
        use clap::CommandFactory;
        use clap_mangen::Man;
        use roff::{Roff, bold, roman};

        fn render(f: impl Fn(&mut Vec<u8>) -> io::Result<()>) -> String {
            let mut buf = Vec::new();
            f(&mut buf).unwrap();
            String::from_utf8(buf).unwrap()
        }

        // Leave the version out so version bumps don't require regenerating.
        let mut cmd = Cli::command().version(None);
        cmd.build();

        // clap_mangen would put after_long_help under a generic EXTRA heading;
        // render NOTES and EXAMPLES as proper sections instead.
        let man = Man::new(cmd);
        let mut main = String::new();
        main += &render(|w| man.render_title(w));
        main += &render(|w| man.render_name_section(w));
        main += &render(|w| man.render_synopsis_section(w));
        main += &render(|w| man.render_description_section(w));
        main += &render(|w| man.render_options_section(w));
        let mut roff = Roff::new();
        roff.control("SH", ["NOTES"]);
        for note in NOTES {
            roff.control("PP", []).text([roman(*note)]);
        }
        roff.control("SH", ["EXAMPLES"]);
        for (example, what) in EXAMPLES {
            roff.control("TP", [])
                .text([bold(*example)])
                .text([roman(*what)]);
        }
        main += &roff.render();
        vec![(man.get_filename(), main)]
    }

    /// Fails if man/ is stale; regenerate with
    /// `DISKPIG_UPDATE_MAN=1 cargo test man_pages` and commit the result.
    #[test]
    fn man_pages_are_up_to_date() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("man");
        let pages = man_pages();
        if std::env::var_os("DISKPIG_UPDATE_MAN").is_some() {
            fs::create_dir_all(&dir).unwrap();
            for entry in fs::read_dir(&dir).unwrap() {
                fs::remove_file(entry.unwrap().path()).unwrap();
            }
            for (name, page) in &pages {
                fs::write(dir.join(name), page).unwrap();
            }
        }
        let mut committed: Vec<String> = fs::read_dir(&dir)
            .map(|d| {
                d.map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        committed.sort();
        let mut expected: Vec<String> = pages.iter().map(|(n, _)| n.clone()).collect();
        expected.sort();
        let hint = "run `DISKPIG_UPDATE_MAN=1 cargo test man_pages` and commit man/";
        assert_eq!(committed, expected, "man/ has the wrong files; {hint}");
        for (name, page) in &pages {
            let on_disk = fs::read_to_string(dir.join(name)).unwrap();
            assert!(on_disk == *page, "man/{name} is out of date; {hint}");
        }
    }
}
