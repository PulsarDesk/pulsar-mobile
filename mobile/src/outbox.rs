//! Files the user picked to send, copied into the app's own storage first.
//!
//! pulsar-core's transfer engine reads by path, opens a file again to go on after a break, and
//! remembers paths across restarts. A picked document has none of that: Android gives a descriptor
//! that belongs to this process, and refuses to open `/proc/self/fd/N` again for a file of another
//! app (Android 11+). So the picked files are copied once ("preparing"), and the copy is deleted
//! when the transfer is over. It costs their size in free space until then.
//!
//! Layout: `<root>/<token>/files/...` is what is sent, `<root>/<token>/id` the transfer it is for.

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tauri_plugin_pulsar_video::Doc;

/// Left free on the phone.
const SPARE: u64 = 256 * 1024 * 1024;
/// Folder levels taken along (the engine refuses deeper paths).
const DEPTH_MAX: usize = 99;

/// Where picked documents come from.
pub(crate) trait Tree {
    /// The entries of a folder.
    fn list(&self, folder: &Doc) -> Result<Vec<Doc>, String>;
    fn open(&self, file: &Doc) -> Result<File, String>;
}

/// Documents that are plain files (every platform but Android).
#[cfg_attr(target_os = "android", allow(dead_code))]
pub(crate) struct Files;

impl Files {
    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub(crate) fn doc(path: &Path) -> Doc {
        let m = std::fs::symlink_metadata(path).ok();
        let modified = m.as_ref().and_then(|m| m.modified().ok()?.duration_since(UNIX_EPOCH).ok());
        Doc {
            uri: path.to_string_lossy().into_owned(),
            name: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            dir: m.as_ref().is_some_and(|m| m.is_dir()),
            size: m.as_ref().map_or(-1, |m| m.len() as i64),
            modified: modified.map_or(0, |d| d.as_millis() as i64),
        }
    }
}

impl Tree for Files {
    fn list(&self, folder: &Doc) -> Result<Vec<Doc>, String> {
        let entries = std::fs::read_dir(&folder.uri).map_err(|e| e.to_string())?;
        // Links could lead anywhere, also round in circles.
        let real = entries.flatten().filter(|e| e.file_type().is_ok_and(|t| !t.is_symlink()));
        Ok(real.map(|e| Self::doc(&e.path())).collect())
    }

    fn open(&self, file: &Doc) -> Result<File, String> {
        File::open(&file.uri).map_err(|e| e.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fail {
    Cancelled,
    NoSpace,
    Disk,
    /// Nothing of it could be read.
    Unreadable,
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            ErrorKind::StorageFull | ErrorKind::QuotaExceeded => Fail::NoSpace,
            _ => Fail::Disk,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Staged {
    /// What to send: the picked files and folders.
    pub sources: Vec<PathBuf>,
    /// What could not be read, as paths below the picked ones.
    pub left_out: Vec<String>,
}

/// How far it is. Returns `false` to stop.
pub(crate) type Step<'a> = &'a mut dyn FnMut(u64, u64) -> bool;

/// Copy `docs` into the folder `into`.
pub(crate) fn stage(
    tree: &dyn Tree,
    docs: Vec<Doc>,
    into: &Path,
    free: &dyn Fn() -> Option<u64>,
    step: Step,
) -> Result<Staged, Fail> {
    let mut out = Staged::default();
    let (mut files, mut bytes) = (0u64, 0u64);
    // One listing per level, with the folder it goes to and that folder's path for messages.
    let mut levels = vec![(docs.into_iter(), into.to_path_buf(), String::new())];
    while let Some((docs, dir, shown)) = levels.last_mut() {
        let Some(doc) = docs.next() else {
            levels.pop();
            continue;
        };
        if !step(files, bytes) {
            return Err(Fail::Cancelled);
        }
        let (dir, shown) = (dir.clone(), format!("{shown}{}", doc.name));
        let top = levels.len() == 1;
        if doc.dir {
            let list = (levels.len() <= DEPTH_MAX).then(|| tree.list(&doc));
            let Some(Ok(list)) = list else {
                out.left_out.push(shown);
                continue;
            };
            let (path, ()) = numbered(&dir, &doc.name, true, |p| std::fs::create_dir(p))?;
            if top {
                out.sources.push(path.clone());
            }
            levels.push((list.into_iter(), path, format!("{shown}/")));
            continue;
        }
        let Ok(mut from) = tree.open(&doc) else {
            out.left_out.push(shown);
            continue;
        };
        let size = u64::try_from(doc.size).unwrap_or(0);
        let fits = |more: u64| free().is_none_or(|f| more <= f.saturating_sub(SPARE));
        if !fits(size) {
            return Err(Fail::NoSpace);
        }
        let (path, mut to) = numbered(&dir, &doc.name, false, |p| File::options().write(true).create_new(true).open(p))?;
        let mut buf = vec![0u8; 1 << 20];
        let mut done = 0u64;
        let whole = loop {
            let n = match from.read(&mut buf) {
                Ok(0) => break done >= size,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break false,
            };
            to.write_all(&buf[..n])?;
            let before = done;
            done += n as u64;
            // The provider may not know the size: look at the space now and then.
            if done > size && done >> 26 != before >> 26 && !fits(0) {
                return Err(Fail::NoSpace);
            }
            if !step(files, bytes + done) {
                return Err(Fail::Cancelled);
            }
        };
        if !whole {
            drop(to);
            let _ = std::fs::remove_file(&path);
            out.left_out.push(shown);
            continue;
        }
        if doc.modified > 0 {
            // Only for the date it shows over there.
            let _ = to.set_modified(UNIX_EPOCH + Duration::from_millis(doc.modified as u64));
        }
        (files, bytes) = (files + 1, bytes + done);
        if top {
            out.sources.push(path);
        }
    }
    step(files, bytes);
    if out.sources.is_empty() { Err(Fail::Unreadable) } else { Ok(out) }
}

/// Make something named `name` in `dir`: always one plain name, with a number when it is taken.
fn numbered<T>(
    dir: &Path,
    name: &str,
    folder: bool,
    make: impl Fn(&Path) -> std::io::Result<T>,
) -> Result<(PathBuf, T), Fail> {
    let mut plain: String = name.chars().map(|c| if c == '/' || c.is_control() { '_' } else { c }).collect();
    if plain.is_empty() || plain == "." || plain == ".." {
        plain = "file".into();
    }
    let (stem, ext) = match plain.rfind('.') {
        Some(i) if i > 0 && !folder => plain.split_at(i),
        _ => (&plain[..], ""),
    };
    // File systems take 255 bytes; room for the number.
    let ext = if ext.len() <= 16 { ext } else { "" };
    let mut end = stem.len().min(230 - ext.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    let stem = &stem[..end];
    let mut n = 0;
    loop {
        let path = dir.join(if n == 0 { format!("{stem}{ext}") } else { format!("{stem} ({n}){ext}") });
        match make(&path) {
            Ok(made) => return Ok((path, made)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists && n < 100_000 => n += 1,
            Err(e) => return Err(e.into()),
        }
    }
}

// ── The copies on disk ───────────────────────────────────────────────────────

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A new, empty folder for one transfer; its copy goes to `files` in it.
pub(crate) fn create(root: &Path) -> std::io::Result<PathBuf> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    let dir = root.join(format!("{now}-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(dir.join("files"))?;
    Ok(dir)
}

/// The copy in `dir` belongs to the transfer `id`.
pub(crate) fn assign(dir: &Path, id: &str) -> std::io::Result<()> {
    std::fs::write(dir.join("id"), id)
}

pub(crate) fn all(root: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).collect()
}

/// Delete those of `dirs` that belong to no transfer in `keep`.
pub(crate) fn clean(dirs: &[PathBuf], keep: impl Fn(&str) -> bool) {
    for dir in dirs {
        if !std::fs::read_to_string(dir.join("id")).is_ok_and(|id| keep(&id)) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// The transfer `id` is over.
pub(crate) fn release(root: &Path, id: &str) {
    for dir in all(root) {
        if std::fs::read_to_string(dir.join("id")).is_ok_and(|i| i == id) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("pulsar-outbox-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn picked(from: &Path) -> Vec<Doc> {
        Files.list(&Files::doc(from)).unwrap()
    }

    fn run(tree: &dyn Tree, docs: Vec<Doc>, into: &Path) -> Result<Staged, Fail> {
        stage(tree, docs, into, &|| None, &mut |_, _| true)
    }

    #[test]
    fn a_folder_keeps_its_structure_and_times() {
        let t = Dir::new("tree");
        let (from, into) = (t.0.join("from"), t.0.join("into"));
        std::fs::create_dir_all(from.join("Game/data/empty")).unwrap();
        std::fs::create_dir_all(&into).unwrap();
        std::fs::write(from.join("Game/a.txt"), "a").unwrap();
        std::fs::write(from.join("Game/data/Straße 😀.pak"), vec![7u8; 3 << 20]).unwrap();
        std::fs::write(from.join("Game/data/nothing"), "").unwrap();
        let time = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        File::options().write(true).open(from.join("Game/a.txt")).unwrap().set_modified(time).unwrap();
        let mut last = (0, 0);
        let s = stage(&Files, picked(&from), &into, &|| None, &mut |f, b| {
            last = (f, b);
            true
        });
        assert_eq!(s.unwrap().sources, vec![into.join("Game")]);
        assert_eq!(last, (3, (3 << 20) + 1));
        assert_eq!(std::fs::read(into.join("Game/data/Straße 😀.pak")).unwrap(), vec![7u8; 3 << 20]);
        assert_eq!(std::fs::metadata(into.join("Game/data/nothing")).unwrap().len(), 0);
        assert!(into.join("Game/data/empty").is_dir());
        assert_eq!(std::fs::metadata(into.join("Game/a.txt")).unwrap().modified().unwrap(), time);
    }

    /// What a hostile or sloppy provider app can say.
    struct Odd;

    impl Tree for Odd {
        fn list(&self, folder: &Doc) -> Result<Vec<Doc>, String> {
            match &folder.uri[..] {
                // Never ends.
                "loop" => Ok(vec![folder.clone()]),
                _ => Err("no".into()),
            }
        }

        fn open(&self, file: &Doc) -> Result<File, String> {
            if file.uri == "gone" { Err("gone".into()) } else { File::open(&file.uri).map_err(|e| e.to_string()) }
        }
    }

    #[test]
    fn names_from_a_provider_stay_in_the_folder() {
        let t = Dir::new("names");
        let into = t.0.join("into");
        std::fs::create_dir_all(&into).unwrap();
        std::fs::write(t.0.join("src"), "x").unwrap();
        let src = t.0.join("src").to_string_lossy().into_owned();
        let doc = |name: &str| Doc { uri: src.clone(), name: name.into(), size: 1, ..Default::default() };
        let long = format!("{}.jpg", "ü".repeat(300));
        let names = ["../../evil", "/etc/passwd", "..", "", "a\0b", "same.txt", "same.txt", &long];
        let s = run(&Odd, names.iter().map(|n| doc(n)).collect(), &into).unwrap();
        assert_eq!(s.sources.len(), names.len());
        for p in &s.sources {
            assert_eq!(p.parent(), Some(into.as_path()), "{p:?}");
            assert!(p.is_file());
        }
        assert!(into.join("same (1).txt").is_file());
        assert!(s.sources[7].to_string_lossy().ends_with("ü.jpg"));
    }

    #[test]
    fn what_cannot_be_read_is_named_and_the_rest_is_sent() {
        let t = Dir::new("unreadable");
        let into = t.0.join("into");
        std::fs::create_dir_all(&into).unwrap();
        std::fs::write(t.0.join("src"), "xyz").unwrap();
        let src = t.0.join("src").to_string_lossy().into_owned();
        let file = |uri: &str, name: &str, size| Doc { uri: uri.into(), name: name.into(), size, ..Default::default() };
        let folder = |uri: &str| Doc { uri: uri.into(), name: uri.into(), dir: true, ..Default::default() };
        let docs = vec![
            file(&src, "good", 3),
            // The size is not known.
            file(&src, "good too", -1),
            file("gone", "gone", 3),
            // Ends early: half a file is never sent as a whole one.
            file(&src, "short", 9),
            folder("closed"),
        ];
        let s = run(&Odd, docs, &into).unwrap();
        assert_eq!(s.sources, vec![into.join("good"), into.join("good too")]);
        assert_eq!(s.left_out, vec!["gone", "short", "closed"]);
        assert!(!into.join("short").exists());
        assert_eq!(run(&Odd, vec![file("gone", "gone", 3)], &into).unwrap_err(), Fail::Unreadable);
        // A folder that contains itself ends.
        assert_eq!(run(&Odd, vec![folder("loop")], &into).unwrap().left_out.len(), 1);
    }

    #[test]
    fn a_full_phone_and_a_cancel_stop_it() {
        let t = Dir::new("stop");
        let (from, into) = (t.0.join("from"), t.0.join("into"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&into).unwrap();
        std::fs::write(from.join("big"), vec![0u8; 5 << 20]).unwrap();
        let full = stage(&Files, picked(&from), &into, &|| Some(SPARE + 1000), &mut |_, _| true);
        assert_eq!(full.unwrap_err(), Fail::NoSpace);
        let stop = stage(&Files, picked(&from), &into, &|| Some(u64::MAX), &mut |_, b| b < 2 << 20);
        assert_eq!(stop.unwrap_err(), Fail::Cancelled);
    }

    #[test]
    fn a_copy_lives_as_long_as_its_transfer() {
        let t = Dir::new("life");
        let (a, b, c) = (create(&t.0).unwrap(), create(&t.0).unwrap(), create(&t.0).unwrap());
        assign(&a, "one").unwrap();
        assign(&b, "two").unwrap();
        // c: the app died while it was prepared.
        clean(&all(&t.0), |id| id == "one" || id == "two");
        assert!(a.exists() && b.exists() && !c.exists());
        release(&t.0, "one");
        assert!(!a.exists() && b.exists());
        clean(&all(&t.0), |_| false);
        assert!(all(&t.0).is_empty());
    }
}
