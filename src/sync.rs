//! Folder synchronisation: compare a local and a remote tree, let the user
//! decide on conflicts, then turn the decisions into a list of operations
//! that the network worker executes.
//!
//! Paths inside a [`Tree`] are relative to its root and use `/` on every
//! platform.

use std::collections::{BTreeMap, BTreeSet, HashSet};

pub use crate::config::{Resolve, SyncDir};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub mtime: i64,
}

#[derive(Default, Debug, Clone)]
pub struct Tree {
    pub files: BTreeMap<String, Stat>,
    pub dirs: BTreeSet<String>,
}

impl Tree {
    fn has(&self, rel: &str) -> bool {
        self.files.contains_key(rel) || self.dirs.contains(rel)
    }
}

#[derive(Debug, Clone)]
pub struct Scan {
    pub local_root: String,
    pub remote_root: String,
    pub local: Tree,
    pub remote: Tree,
    /// Links and special files that were left out.
    pub skipped: usize,
}

/// Modification times closer than this count as equal (FAT stores 2 s steps).
const SLACK: i64 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Upload,
    Download,
    /// The file exists on both sides with different size or date.
    Conflict,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub rel: String,
    pub kind: Kind,
    pub local: Option<Stat>,
    pub remote: Option<Stat>,
    pub include: bool,
    pub resolve: Resolve,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    MkdirLocal(String),
    MkdirRemote(String),
    Upload { rel: String, size: u64 },
    Download { rel: String, size: u64 },
    RenameLocal { from: String, to: String },
    RenameRemote { from: String, to: String },
}

impl Op {
    pub fn size(&self) -> u64 {
        match self {
            Op::Upload { size, .. } | Op::Download { size, .. } => *size,
            _ => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Winner {
    Local,
    Remote,
}

impl Resolve {
    pub const ALL: [Resolve; 4] = [Resolve::Newer, Resolve::Larger, Resolve::KeepBoth, Resolve::Skip];

    pub fn label(self) -> &'static str {
        match self {
            Resolve::Newer => "Replace with later file",
            Resolve::Larger => "Replace with larger file",
            Resolve::KeepBoth => "Keep both (make a copy)",
            Resolve::Skip => "Skip",
        }
    }
}

impl SyncDir {
    pub const ALL: [SyncDir; 3] = [SyncDir::Both, SyncDir::Upload, SyncDir::Download];

    pub fn label(self) -> &'static str {
        match self {
            SyncDir::Both => "Both ways",
            SyncDir::Upload => "Local to remote only",
            SyncDir::Download => "Remote to local only",
        }
    }
}

fn parent(rel: &str) -> Option<&str> {
    rel.rfind('/').map(|i| &rel[..i])
}

fn ancestors(rel: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(parent(rel), |p| parent(p))
}

/// Paths that are a file on one side and a folder on the other. They and
/// everything below them are left alone.
fn clashes(scan: &Scan) -> HashSet<String> {
    let (l, r) = (&scan.local, &scan.remote);
    l.files
        .keys()
        .filter(|k| r.dirs.contains(*k))
        .chain(r.files.keys().filter(|k| l.dirs.contains(*k)))
        .cloned()
        .collect()
}

fn blocked(rel: &str, clash: &HashSet<String>) -> bool {
    clash.contains(rel) || ancestors(rel).any(|a| clash.contains(a))
}

/// Lists every file that needs attention, sorted by path. Also returns the
/// number of file/folder name clashes that were left out.
pub fn compare(scan: &Scan, dir: SyncDir, rule: Resolve) -> (Vec<Item>, usize) {
    let clash = clashes(scan);
    let mut items = Vec::new();
    let item = |rel: &String, kind, local, remote| Item { rel: rel.clone(), kind, local, remote, include: true, resolve: rule };
    for (rel, l) in &scan.local.files {
        if blocked(rel, &clash) {
            continue;
        }
        match scan.remote.files.get(rel) {
            None if dir != SyncDir::Download => items.push(item(rel, Kind::Upload, Some(*l), None)),
            None => {}
            Some(r) if r.size == l.size && (r.mtime - l.mtime).abs() <= SLACK => {}
            Some(r) => items.push(item(rel, Kind::Conflict, Some(*l), Some(*r))),
        }
    }
    if dir != SyncDir::Upload {
        for (rel, r) in &scan.remote.files {
            if !scan.local.files.contains_key(rel) && !blocked(rel, &clash) {
                items.push(item(rel, Kind::Download, None, Some(*r)));
            }
        }
    }
    items.sort_by(|a, b| a.rel.cmp(&b.rel));
    (items, clash.len())
}

/// Which side's version wins a conflict, or None when nothing is copied.
pub fn winner(item: &Item, dir: SyncDir) -> Option<Winner> {
    let (Some(l), Some(r)) = (item.local, item.remote) else {
        return match item.kind {
            Kind::Upload => Some(Winner::Local),
            Kind::Download => Some(Winner::Remote),
            Kind::Conflict => None,
        };
    };
    let newer = || match l.mtime - r.mtime {
        d if d > SLACK => Some(Winner::Local),
        d if d < -SLACK => Some(Winner::Remote),
        _ => None,
    };
    let w = match item.resolve {
        Resolve::Skip => None,
        Resolve::Newer => newer(),
        Resolve::Larger => match l.size.cmp(&r.size) {
            std::cmp::Ordering::Greater => Some(Winner::Local),
            std::cmp::Ordering::Less => Some(Winner::Remote),
            std::cmp::Ordering::Equal => None,
        },
        Resolve::KeepBoth => match dir {
            SyncDir::Upload => Some(Winner::Local),
            SyncDir::Download => Some(Winner::Remote),
            SyncDir::Both => Some(newer().unwrap_or(Winner::Local)),
        },
    }?;
    // A one-way sync never changes the source side.
    match (dir, w) {
        (SyncDir::Upload, Winner::Remote) | (SyncDir::Download, Winner::Local) => None,
        _ => Some(w),
    }
}

/// Short description of what will happen to an item.
pub fn outcome(item: &Item, dir: SyncDir) -> &'static str {
    if !item.include {
        return "Skip";
    }
    match (item.kind, item.resolve, winner(item, dir)) {
        (_, _, None) => "Skip",
        (Kind::Conflict, Resolve::KeepBoth, Some(Winner::Local)) => "Upload, keep copy",
        (Kind::Conflict, Resolve::KeepBoth, Some(Winner::Remote)) => "Download, keep copy",
        (_, _, Some(Winner::Local)) => "Upload ➡",
        (_, _, Some(Winner::Remote)) => "⬅ Download",
    }
}

/// `dir/name.ext` -> `dir/name (copy).ext`, then `(copy 2)`, … until `taken` is false.
pub fn copy_name(rel: &str, taken: impl Fn(&str) -> bool) -> String {
    let (dir, name) = match rel.rfind('/') {
        Some(i) => (&rel[..=i], &rel[i + 1..]),
        None => ("", rel),
    };
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (1..)
        .map(|n| if n == 1 { format!("{dir}{stem} (copy){ext}") } else { format!("{dir}{stem} (copy {n}){ext}") })
        .find(|c| !taken(c))
        .expect("unbounded")
}

/// Turns the reviewed items into operations, folders first.
pub fn plan(scan: &Scan, items: &[Item], dir: SyncDir) -> Vec<Op> {
    let clash = clashes(scan);
    let mut ops = Vec::new();
    let mut files = Vec::new();
    let mut taken: HashSet<String> = HashSet::new();
    // Folders that will receive files, per side.
    let (mut need_remote, mut need_local) = (HashSet::new(), HashSet::new());

    for it in items.iter().filter(|i| i.include) {
        let Some(w) = winner(it, dir) else { continue };
        let rel = it.rel.clone();
        let (l, r) = (it.local.map_or(0, |s| s.size), it.remote.map_or(0, |s| s.size));
        match w {
            Winner::Local => need_remote.extend(ancestors(&rel).map(str::to_string)),
            Winner::Remote => need_local.extend(ancestors(&rel).map(str::to_string)),
        }
        if it.kind == Kind::Conflict && it.resolve == Resolve::KeepBoth {
            let copy = copy_name(&rel, |c| scan.local.has(c) || scan.remote.has(c) || taken.contains(c));
            taken.insert(copy.clone());
            match w {
                Winner::Local => {
                    files.push(Op::RenameRemote { from: rel.clone(), to: copy.clone() });
                    files.push(Op::Upload { rel, size: l });
                    if dir == SyncDir::Both {
                        files.push(Op::Download { rel: copy, size: r });
                    }
                }
                Winner::Remote => {
                    files.push(Op::RenameLocal { from: rel.clone(), to: copy.clone() });
                    files.push(Op::Download { rel, size: r });
                    if dir == SyncDir::Both {
                        files.push(Op::Upload { rel: copy, size: l });
                    }
                }
            }
        } else {
            files.push(match w {
                Winner::Local => Op::Upload { rel, size: l },
                Winner::Remote => Op::Download { rel, size: r },
            });
        }
    }

    // Folders missing on the other side: create the ones that will get files,
    // plus empty ones (so empty folders are synchronised too).
    let has_files = |t: &Tree| -> HashSet<String> { t.files.keys().flat_map(|k| ancestors(k).map(str::to_string)).collect() };
    if dir != SyncDir::Download {
        let full = has_files(&scan.local);
        for d in &scan.local.dirs {
            if !scan.remote.has(d) && !blocked(d, &clash) && (need_remote.contains(d) || !full.contains(d)) {
                ops.push(Op::MkdirRemote(d.clone()));
            }
        }
    }
    if dir != SyncDir::Upload {
        let full = has_files(&scan.remote);
        for d in &scan.remote.dirs {
            if !scan.local.has(d) && !blocked(d, &clash) && (need_local.contains(d) || !full.contains(d)) {
                ops.push(Op::MkdirLocal(d.clone()));
            }
        }
    }
    // BTreeSet order puts "a" before "a/b", so parents are created first.
    ops.extend(files);
    ops
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(size: u64, mtime: i64) -> Stat {
        Stat { size, mtime }
    }

    fn scan(local: &[(&str, Stat)], ldirs: &[&str], remote: &[(&str, Stat)], rdirs: &[&str]) -> Scan {
        let tree = |f: &[(&str, Stat)], d: &[&str]| Tree {
            files: f.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            dirs: d.iter().map(|s| s.to_string()).collect(),
        };
        Scan { local_root: "/l".into(), remote_root: "/r".into(), local: tree(local, ldirs), remote: tree(remote, rdirs), skipped: 0 }
    }

    #[test]
    fn one_sided_and_identical() {
        let s = scan(
            &[("a.txt", st(1, 100)), ("same", st(5, 100)), ("sub/x", st(2, 100))],
            &["sub", "empty"],
            &[("b.txt", st(3, 100)), ("same", st(5, 101))],
            &[],
        );
        let (items, _) = compare(&s, SyncDir::Both, Resolve::Newer);
        let kinds: Vec<_> = items.iter().map(|i| (i.rel.as_str(), i.kind)).collect();
        assert_eq!(kinds, [("a.txt", Kind::Upload), ("b.txt", Kind::Download), ("sub/x", Kind::Upload)]);
        let ops = plan(&s, &items, SyncDir::Both);
        assert_eq!(
            ops,
            [
                Op::MkdirRemote("empty".into()),
                Op::MkdirRemote("sub".into()),
                Op::Upload { rel: "a.txt".into(), size: 1 },
                Op::Download { rel: "b.txt".into(), size: 3 },
                Op::Upload { rel: "sub/x".into(), size: 2 },
            ]
        );
        // One-way upload ignores remote-only files.
        let (items, _) = compare(&s, SyncDir::Upload, Resolve::Newer);
        assert!(items.iter().all(|i| i.kind == Kind::Upload));
    }

    #[test]
    fn conflicts() {
        let s = scan(&[("f.md", st(10, 500))], &[], &[("f.md", st(20, 100))], &[]);
        let (mut items, _) = compare(&s, SyncDir::Both, Resolve::Newer);
        assert_eq!(items[0].kind, Kind::Conflict);
        assert_eq!(plan(&s, &items, SyncDir::Both), [Op::Upload { rel: "f.md".into(), size: 10 }]);
        items[0].resolve = Resolve::Larger;
        assert_eq!(plan(&s, &items, SyncDir::Both), [Op::Download { rel: "f.md".into(), size: 20 }]);
        // Larger wins remotely, but an upload-only sync never downloads.
        assert!(plan(&s, &items, SyncDir::Upload).is_empty());
        items[0].resolve = Resolve::KeepBoth;
        assert_eq!(
            plan(&s, &items, SyncDir::Both),
            [
                Op::RenameRemote { from: "f.md".into(), to: "f (copy).md".into() },
                Op::Upload { rel: "f.md".into(), size: 10 },
                Op::Download { rel: "f (copy).md".into(), size: 20 },
            ]
        );
        items[0].resolve = Resolve::Skip;
        assert!(plan(&s, &items, SyncDir::Both).is_empty());
        items[0].resolve = Resolve::Newer;
        items[0].include = false;
        assert!(plan(&s, &items, SyncDir::Both).is_empty());
    }

    #[test]
    fn file_folder_clash_is_left_alone() {
        let s = scan(&[("x/inner", st(1, 1))], &["x"], &[("x", st(1, 1))], &[]);
        let (items, clashes) = compare(&s, SyncDir::Both, Resolve::Newer);
        assert!(items.is_empty());
        assert_eq!(clashes, 1);
        assert!(plan(&s, &items, SyncDir::Both).is_empty());
    }

    #[test]
    fn copy_names() {
        assert_eq!(copy_name("a/b.tar.gz", |_| false), "a/b.tar (copy).gz");
        assert_eq!(copy_name(".bashrc", |_| false), ".bashrc (copy)");
        assert_eq!(copy_name("notes", |c| c == "notes (copy)"), "notes (copy 2)");
    }
}
