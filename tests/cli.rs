//! End-to-end tests that run the real diskpig binary.

use std::path::PathBuf;
use std::process::Command;

fn diskpig(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_diskpig"))
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("failed to run diskpig")
}

/// A small tree to scan: returns its path, removed on drop.
struct Tree(PathBuf);
impl Tree {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("diskpig-cli-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(p.join("videos")).unwrap();
        std::fs::create_dir_all(p.join("docs")).unwrap();
        std::fs::write(p.join("videos/holiday.mp4"), vec![1u8; 300_000]).unwrap();
        std::fs::write(p.join("docs/notes.txt"), vec![1u8; 5_000]).unwrap();
        Tree(p)
    }
    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}
impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn default_view_shows_disk_and_pigs() {
    let tree = Tree::new("default");
    let out = diskpig(&[tree.path()]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("diskpig"), "{text}");
    assert!(text.contains("Disk"), "{text}");
    assert!(text.contains("The pigs"), "{text}");
    assert!(text.contains("holiday.mp4"), "{text}");
    let mp4 = text.find("holiday.mp4").unwrap();
    let txt = text.find("notes.txt").unwrap();
    assert!(mp4 < txt, "biggest file should come first:\n{text}");
    assert!(
        !text.contains("\x1b["),
        "NO_COLOR should disable ANSI codes"
    );
}

#[test]
fn dirs_view_ranks_folders() {
    let tree = Tree::new("dirs");
    let out = diskpig(&["-d", "--no-color", tree.path()]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("FILES"), "{text}");
    let videos = text.find("videos/").unwrap();
    let docs = text.find("docs/").unwrap();
    assert!(videos < docs, "{text}");
}

#[test]
fn filter_finds_nothing_gracefully() {
    let tree = Tree::new("filter");
    let out = diskpig(&["-f", "no-such-file-zzz", tree.path()]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("No files matched."));
}

#[test]
fn missing_path_fails() {
    let out = diskpig(&["/no/such/place/zzz"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("diskpig: /no/such/place/zzz"));
}

#[test]
fn depth_must_be_positive() {
    let out = diskpig(&["-d", "--depth", "0", "."]);
    assert!(!out.status.success());
}

#[test]
fn version_flag() {
    let out = diskpig(&["--version"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("diskpig "));
}
