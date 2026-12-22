//! Files and folders the user picked to send, read where they are.
//!
//! A picked document has no path. On Android it is an address (`content://...`) that a provider app
//! answers to, on iOS a file outside the app's own folder that is only open to it while the app
//! says it uses it. [`DocTree`] shows them to pulsar-core's transfer engine as a `transfer::Tree`,
//! so nothing is copied first and no extra space is needed.
//!
//! - **After a restart** the engine asks for each source again by its key ([`Key`]): the address on
//!   Android (the right to read it is kept by the system, see [`reach`]), a bookmark on iOS.
//! - **One case still needs space:** some Android providers (mostly cloud storage) answer with a
//!   pipe, which can only be read from its start to its end. The engine reads at any offset, reads a
//!   part again when it was lost, and has to know the size before it starts. Such a file is copied to
//!   the app's storage when its turn comes, one at a time, and that copy goes when the file was sent
//!   ([`DocTree::staged`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Error, ErrorKind, Read as _, Result, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use pulsar_core::transfer::{self, Item, ReadAt, Source, Tree};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_pulsar_video::Doc;

/// Left free on the phone when a file has to be copied first.
const SPARE: u64 = 256 * 1024 * 1024;
/// Folder levels taken along. The engine ends a transfer with deeper paths, and a provider can
/// show a folder that contains itself.
const DEPTH_MAX: usize = 98;

/// Whoever has the documents. Addresses are its own.
pub(crate) trait Provider: Send + Sync {
    /// What is at `uri` now.
    fn describe(&self, uri: &str) -> Result<Doc>;
    fn list(&self, folder: &str) -> Result<Vec<Doc>>;
    fn open(&self, uri: &str) -> Result<File>;
}

/// Documents that are plain files (iOS, and runs of this shell on a desktop).
#[cfg(not(target_os = "android"))]
pub(crate) struct Files;

#[cfg(not(target_os = "android"))]
impl Files {
    fn doc(path: &Path, m: &std::fs::Metadata) -> Doc {
        let modified = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
        Doc {
            uri: path.to_string_lossy().into_owned(),
            name: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            dir: m.is_dir(),
            size: m.len() as i64,
            modified: modified.map_or(0, |d| d.as_millis() as i64),
        }
    }
}

#[cfg(not(target_os = "android"))]
impl Provider for Files {
    fn describe(&self, uri: &str) -> Result<Doc> {
        Ok(Self::doc(Path::new(uri), &std::fs::metadata(uri)?))
    }

    fn list(&self, folder: &str) -> Result<Vec<Doc>> {
        let mut docs = Vec::new();
        for e in std::fs::read_dir(folder)? {
            let e = e?;
            // Links could lead anywhere, also round in circles. Devices and pipes are no files.
            if let Ok(m) = e.metadata().and_then(|m| if m.is_dir() || m.is_file() { Ok(m) } else { Err(ErrorKind::Other.into()) }) {
                docs.push(Self::doc(&e.path(), &m));
            }
        }
        Ok(docs)
    }

    fn open(&self, uri: &str) -> Result<File> {
        File::open(uri)
    }
}

/// What a provider said about a file: (size, time). Another answer means another content.
type Told = (i64, i64);

/// A file that was copied because it cannot be read in place.
struct Staged {
    uri: String,
    told: Told,
    file: File,
}

/// One picked file or folder.
pub(crate) struct DocTree {
    provider: Box<dyn Provider>,
    root: String,
    /// Where files are copied that need it, and how much is free there.
    temp: PathBuf,
    pub(crate) free: fn(&Path) -> Option<u64>,
    /// Real sizes, of the files whose provider does not know or say them right.
    sizes: Mutex<HashMap<String, (Told, u64)>>,
    staged: Mutex<Option<Staged>>,
    /// For [`NEAR`].
    number: u64,
}

/// What this thread heard last. The engine walks a source on one thread per purpose: it lists a
/// folder, then asks for each entry, and before it opens a file it asks once more. An entry's
/// first question is answered from the list, which spares a provider tens of thousands of them;
/// every later one goes to the provider, as it is there to notice a change.
#[derive(Default)]
struct Near {
    listed: HashMap<(u64, String), Doc>,
    last: Option<(u64, String, Told)>,
}

thread_local! {
    static NEAR: RefCell<Near> = RefCell::default();
}

static NUMBER: AtomicU64 = AtomicU64::new(0);

/// Picked documents ([`DocTree::root`]) of which something did not fit on this phone. The engine
/// only knows that it could not be read.
static FULL: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Did one of these not fit since the last time this was asked?
pub(crate) fn was_full(at: &[String]) -> bool {
    let mut full = FULL.lock().unwrap();
    let before = full.len();
    full.retain(|f| !at.contains(f));
    full.len() < before
}

impl DocTree {
    pub(crate) fn new(provider: Box<dyn Provider>, root: String, temp: PathBuf) -> Self {
        Self {
            provider,
            root,
            temp,
            free: transfer::free_space,
            sizes: Mutex::default(),
            staged: Mutex::default(),
            number: NUMBER.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// An id is the depth and the address: "2 content://...".
    fn at<'a>(&'a self, id: &'a str) -> Result<(usize, &'a str)> {
        if id.is_empty() {
            return Ok((0, &self.root));
        }
        let (depth, uri) = id.split_once(' ').ok_or(ErrorKind::InvalidInput)?;
        Ok((depth.parse().map_err(|_| ErrorKind::InvalidInput)?, uri))
    }

    fn size(&self, uri: &str, told: Told) -> Result<u64> {
        if let Some((t, real)) = self.sizes.lock().unwrap().get(uri) {
            if *t == told {
                return Ok(*real);
            }
        }
        if let Ok(size) = u64::try_from(told.0) {
            return Ok(size);
        }
        // Not told: look. What had to be copied for that is most likely wanted next.
        let file = self.provider.open(uri)?;
        if let Some(size) = in_place(&file, told) {
            self.sizes.lock().unwrap().insert(uri.into(), (told, size));
            return Ok(size);
        }
        let file = self.stage(uri, told, file)?;
        let size = file.metadata()?.len();
        *self.staged.lock().unwrap() = Some(Staged { uri: uri.into(), told, file });
        Ok(size)
    }

    fn stage(&self, uri: &str, told: Told, from: File) -> Result<File> {
        self.copy(uri, told, from).inspect_err(|e| {
            let mut full = FULL.lock().unwrap();
            if e.kind() == ErrorKind::StorageFull && !full.contains(&self.root) {
                full.push(self.root.clone());
            }
        })
    }

    /// Copy what cannot be read in place. The copy has no name (where the system allows that), so it
    /// is gone when it is closed, however the app ends.
    fn copy(&self, uri: &str, told: Told, mut from: File) -> Result<File> {
        // One at a time: the one before may still be here.
        self.staged.lock().unwrap().take();
        std::fs::create_dir_all(&self.temp)?;
        let path = self.temp.join(format!("{}-{}", std::process::id(), NUMBER.fetch_add(1, Ordering::Relaxed)));
        let mut to = File::options().read(true).write(true).create_new(true).open(&path)?;
        #[cfg(unix)]
        std::fs::remove_file(&path)?;
        let room = |more: u64| match (self.free)(&self.temp) {
            Some(free) if free < SPARE.saturating_add(more) => {
                log::warn!("docs: no room to copy a file that cannot be read in place");
                Err(Error::from(ErrorKind::StorageFull))
            }
            _ => Ok(()),
        };
        room(u64::try_from(told.0).unwrap_or(0))?;
        let mut buf = vec![0u8; 1 << 20];
        let mut size = 0u64;
        loop {
            let n = match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            to.write_all(&buf[..n])?;
            // The provider may not know the size: look at the space now and then.
            if (size + n as u64) >> 26 != size >> 26 {
                room(0)?;
            }
            size += n as u64;
        }
        self.sizes.lock().unwrap().insert(uri.into(), (told, size));
        Ok(to)
    }
}

/// The size of a file that can be read at any place; `None` for a pipe.
fn in_place(file: &File, told: Told) -> Option<u64> {
    let m = file.metadata().ok().filter(|m| m.is_file())?;
    let mut f = file;
    f.seek(SeekFrom::Current(0)).ok()?;
    // A provider that answers reads itself may leave the size of its handle at 0.
    Some(if m.len() == 0 && told.0 > 0 { told.0 as u64 } else { m.len() })
}

impl Tree for DocTree {
    fn item(&self, id: &str) -> Result<Item> {
        let (_, uri) = self.at(id)?;
        let near = NEAR.with_borrow_mut(|n| n.listed.remove(&(self.number, uri.to_string())));
        let doc = near.map_or_else(|| self.provider.describe(uri), Ok)?;
        let told = (doc.size, doc.modified);
        NEAR.with_borrow_mut(|n| n.last = Some((self.number, uri.into(), told)));
        Ok(Item {
            id: id.into(),
            size: if doc.dir { 0 } else { self.size(uri, told)? },
            name: doc.name,
            folder: doc.dir,
            modified: doc.modified.max(0),
        })
    }

    fn list(&self, folder: &str) -> Result<Vec<Item>> {
        let (depth, uri) = self.at(folder)?;
        if depth >= DEPTH_MAX {
            return Err(Error::other("too many folders in each other"));
        }
        let mut docs = self.provider.list(uri)?;
        docs.sort_by(|a, b| (&a.name, &a.uri).cmp(&(&b.name, &b.uri)));
        let one = |d: &Doc| Item {
            id: format!("{} {}", depth + 1, d.uri),
            name: d.name.clone(),
            folder: d.dir,
            ..Item::default()
        };
        let items = docs.iter().map(one).collect();
        NEAR.with_borrow_mut(|n| n.listed.extend(docs.into_iter().map(|d| ((self.number, d.uri.clone()), d))));
        Ok(items)
    }

    fn open(&self, id: &str) -> Result<Box<dyn ReadAt>> {
        let (_, uri) = self.at(id)?;
        let last = NEAR.with_borrow(|n| n.last.clone());
        let told = last.filter(|l| l.0 == self.number && l.1 == uri).map_or((-1, 0), |l| l.2);
        let staged = self.staged.lock().unwrap().take_if(|s| s.uri == uri && s.told == told);
        if let Some(s) = staged {
            return Ok(Box::new(s.file));
        }
        let file = self.provider.open(uri)?;
        let Some(size) = in_place(&file, told) else {
            return Ok(Box::new(self.stage(uri, told, file)?));
        };
        if told.0 >= 0 && size != told.0 as u64 {
            // The engine finds that it is not as long as announced, asks again, and gets this.
            self.sizes.lock().unwrap().insert(uri.into(), (told, size));
        }
        Ok(Box::new(file))
    }
}

// ── Sources ──────────────────────────────────────────────────────────────────

/// What a source is made from again after a restart. Kept by the engine as JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Key {
    /// Android: the document's address. iOS: a bookmark (base64). Else a path.
    pub at: String,
    pub name: String,
}

fn temp_dir<R: Runtime>(app: &AppHandle<R>) -> PathBuf {
    app.path().app_cache_dir().unwrap_or_else(|_| std::env::temp_dir()).join("to-send")
}

/// Send `doc`, wherever `key` says it is.
pub(crate) fn source<R: Runtime>(app: &AppHandle<R>, key: &Key) -> Option<Source> {
    let (provider, root) = platform::provider(app, &key.at)?;
    was_full(std::slice::from_ref(&root));
    let tree = DocTree::new(provider, root, temp_dir(app));
    let json = serde_json::to_string(key).ok()?;
    Some(Source::tree(plain(&key.name), Arc::new(tree)).key(json))
}

/// `transfer::Config::restore`: `None` when the app may not read it any more.
pub(crate) fn restore<R: Runtime>(app: &AppHandle<R>, key: &str) -> Option<Source> {
    let key: Key = serde_json::from_str(key).ok()?;
    if reach(app, std::slice::from_ref(&key.at), false).is_empty() {
        log::warn!("docs: no access to a picked document any more");
        return None;
    }
    source(app, &key)
}

/// One plain name: the engine takes the name of what was picked as it is.
fn plain(name: &str) -> String {
    let plain: String = name.chars().map(|c| if c == '/' || c.is_control() { '_' } else { c }).collect();
    if plain.is_empty() || plain == "." || plain == ".." {
        return "file".into();
    }
    let (stem, ext) = match plain.rfind('.') {
        Some(i) if i > 0 && plain.len() - i <= 16 => plain.split_at(i),
        _ => (&plain[..], ""),
    };
    // File systems take 255 bytes; room for a number.
    let mut end = stem.len().min(230 - ext.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ext}", &stem[..end])
}

pub(crate) use platform::{pick, reach, FOLDERS};

#[cfg(target_os = "android")]
mod platform {
    use super::*;
    use tauri_plugin_pulsar_video::PulsarVideoExt as _;

    pub(crate) const FOLDERS: bool = true;

    struct Documents<R: Runtime>(AppHandle<R>);

    fn failed(e: tauri_plugin_pulsar_video::Error) -> Error {
        Error::other(e.to_string())
    }

    impl<R: Runtime> Provider for Documents<R> {
        fn describe(&self, uri: &str) -> Result<Doc> {
            self.0.pulsar_video().describe_doc(uri).map_err(failed)
        }

        fn list(&self, folder: &str) -> Result<Vec<Doc>> {
            self.0.pulsar_video().list_docs(folder).map_err(failed)
        }

        fn open(&self, uri: &str) -> Result<File> {
            use std::os::fd::FromRawFd as _;
            let fd = self.0.pulsar_video().open_doc(uri).map_err(failed)?;
            if fd < 0 {
                return Err(Error::other("no descriptor"));
            }
            // SAFETY: the plugin detached it from its owner, so it is ours to close.
            Ok(unsafe { File::from_raw_fd(fd) })
        }
    }

    pub(super) fn provider<R: Runtime>(app: &AppHandle<R>, at: &str) -> Option<(Box<dyn Provider>, String)> {
        Some((Box::new(Documents(app.clone())), at.into()))
    }

    /// The system's picker. Blocks until the user is done; empty = dismissed.
    pub(crate) fn pick<R: Runtime>(app: &AppHandle<R>, folder: bool) -> std::result::Result<Vec<Key>, String> {
        let docs = app.pulsar_video().pick_docs(folder).map_err(|e| e.to_string())?;
        Ok(docs.into_iter().map(|d| Key { at: d.uri, name: d.name }).collect())
    }

    /// Which of `at` the app may read; the right to is kept over a restart where the provider allows
    /// that. `only`: those of all other documents are given back (the system keeps a limited number).
    pub(crate) fn reach<R: Runtime>(app: &AppHandle<R>, at: &[String], only: bool) -> Vec<String> {
        app.pulsar_video().keep_docs(at, only).unwrap_or_else(|e| {
            log::warn!("docs: asking for the access failed: {e}");
            Vec::new()
        })
    }
}

#[cfg(target_os = "ios")]
mod platform {
    use super::*;

    pub(crate) use crate::docs_ios::pick;
    pub(crate) const FOLDERS: bool = true;

    pub(super) fn provider<R: Runtime>(_: &AppHandle<R>, at: &str) -> Option<(Box<dyn Provider>, String)> {
        let scoped = crate::docs_ios::Scoped::open(at)?;
        let path = scoped.path()?;
        Some((Box::new(scoped), path))
    }

    /// A bookmark is the right to read.
    pub(crate) fn reach<R: Runtime>(_: &AppHandle<R>, at: &[String], _only: bool) -> Vec<String> {
        at.iter().filter(|b| crate::docs_ios::Scoped::open(b).is_some()).cloned().collect()
    }
}

#[cfg(desktop)]
mod platform {
    use super::*;

    pub(crate) const FOLDERS: bool = true;

    pub(super) fn provider<R: Runtime>(_: &AppHandle<R>, at: &str) -> Option<(Box<dyn Provider>, String)> {
        Some((Box::new(Files), at.into()))
    }

    pub(crate) fn pick<R: Runtime>(app: &AppHandle<R>, folder: bool) -> std::result::Result<Vec<Key>, String> {
        use tauri_plugin_dialog::DialogExt as _;
        let dialog = app.dialog().file();
        let picked =
            if folder { dialog.blocking_pick_folder().map(|f| vec![f]) } else { dialog.blocking_pick_files() };
        let paths = picked.unwrap_or_default().into_iter().filter_map(|f| f.into_path().ok());
        Ok(paths.map(|p| key(&p)).collect())
    }

    pub(crate) fn key(path: &Path) -> Key {
        Key {
            at: path.to_string_lossy().into_owned(),
            name: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
        }
    }

    pub(crate) fn reach<R: Runtime>(_: &AppHandle<R>, at: &[String], _only: bool) -> Vec<String> {
        at.iter().filter(|p| Path::new(p).exists()).cloned().collect()
    }
}

#[cfg(all(test, desktop))]
pub(crate) use platform::key;

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("pulsar-docs-{name}-{}", std::process::id()));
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

    /// What a provider app can say: whatever it wants.
    #[derive(Default)]
    struct App {
        /// By address. A file's content is in `files`.
        docs: Mutex<HashMap<String, Doc>>,
        files: HashMap<String, Vec<u8>>,
        /// Answer with a pipe.
        pipes: bool,
        dir: PathBuf,
        asked: Mutex<Vec<String>>,
    }

    impl App {
        fn add(&mut self, uri: &str, name: &str, size: i64, bytes: &[u8]) {
            let doc = Doc { uri: uri.into(), name: name.into(), size, modified: 1_000, ..Default::default() };
            self.docs.get_mut().unwrap().insert(uri.into(), doc);
            self.files.insert(uri.into(), bytes.into());
        }

        fn folder(&mut self, uri: &str) {
            let doc = Doc { uri: uri.into(), name: uri.into(), dir: true, size: -1, ..Default::default() };
            self.docs.get_mut().unwrap().insert(uri.into(), doc);
        }

        fn asked(&self, what: &str) -> usize {
            self.asked.lock().unwrap().iter().filter(|a| a.starts_with(what)).count()
        }
    }

    impl Provider for Arc<App> {
        fn describe(&self, uri: &str) -> Result<Doc> {
            self.asked.lock().unwrap().push(format!("describe {uri}"));
            Ok(self.docs.lock().unwrap().get(uri).ok_or(ErrorKind::NotFound)?.clone())
        }

        fn list(&self, folder: &str) -> Result<Vec<Doc>> {
            let below = |d: &&Doc| d.uri.strip_prefix(folder).is_some_and(|r| r.starts_with('/') && !r[1..].contains('/'));
            match folder {
                // It holds itself.
                "loop" => Ok(vec![self.describe("loop")?]),
                _ => Ok(self.docs.lock().unwrap().values().filter(below).cloned().collect()),
            }
        }

        fn open(&self, uri: &str) -> Result<File> {
            self.asked.lock().unwrap().push(format!("open {uri}"));
            let bytes = self.files.get(uri).ok_or(ErrorKind::PermissionDenied)?.clone();
            #[cfg(unix)]
            if self.pipes {
                let (from, mut to) = std::io::pipe()?;
                std::thread::spawn(move || to.write_all(&bytes));
                return Ok(File::from(std::os::fd::OwnedFd::from(from)));
            }
            assert!(!self.pipes);
            let path = self.dir.join(NUMBER.fetch_add(1, Ordering::Relaxed).to_string());
            std::fs::write(&path, bytes)?;
            File::open(path)
        }
    }

    fn tree(app: &Arc<App>, root: &str, temp: &Dir) -> DocTree {
        DocTree::new(Box::new(app.clone()), root.into(), temp.0.join("temp"))
    }

    fn all(mut r: Box<dyn ReadAt>) -> Vec<u8> {
        let (mut out, mut buf) = (Vec::new(), [0; 1000]);
        loop {
            match r.read_at(out.len() as u64, &mut buf).unwrap() {
                0 => return out,
                n => out.extend(&buf[..n]),
            }
        }
    }

    #[test]
    fn a_folder_is_asked_about_once_and_each_file_again_when_it_is_read() {
        let d = Dir::new("walk");
        let mut app = App { dir: d.0.clone(), ..Default::default() };
        app.folder("root");
        app.add("root/b", "b", 1, b"b");
        app.add("root/a", "a", 1, b"a");
        let app = Arc::new(app);
        let t = tree(&app, "root", &d);
        assert!(t.item("").unwrap().folder);
        let list = t.list("").unwrap();
        assert_eq!(list.iter().map(|i| &i.name[..]).collect::<Vec<_>>(), ["a", "b"]);
        for i in &list {
            assert_eq!(t.item(&i.id).unwrap().size, 1);
        }
        // Another thread is not answered from what this one was told.
        std::thread::scope(|s| s.spawn(|| t.item(&list[0].id).unwrap()).join().unwrap());
        assert_eq!(app.asked("describe root/"), 1);
        assert_eq!(all(t.open(&list[0].id).unwrap()), b"a");
        // Later changes are seen.
        app.docs.lock().unwrap().get_mut("root/a").unwrap().modified = 2_000;
        assert_eq!(t.item(&list[0].id).unwrap().modified, 2_000);
        app.docs.lock().unwrap().remove("root/a");
        assert!(t.item(&list[0].id).is_err());
    }

    #[test]
    fn sizes_are_right_when_the_provider_is_not() {
        let d = Dir::new("sizes");
        let mut app = App { dir: d.0.clone(), ..Default::default() };
        app.add("unknown", "unknown", -1, b"12345");
        app.add("wrong", "wrong", 99, b"123");
        let app = Arc::new(app);
        assert_eq!(tree(&app, "unknown", &d).item("").unwrap().size, 5);
        let t = tree(&app, "wrong", &d);
        assert_eq!(t.item("").unwrap().size, 99);
        assert_eq!(all(t.open("").unwrap()), b"123");
        assert_eq!(t.item("").unwrap().size, 3);
        assert!(!d.0.join("temp").exists(), "nothing was copied");
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_is_copied_once_and_leaves_nothing() {
        let d = Dir::new("pipe");
        let mut app = App { dir: d.0.clone(), pipes: true, ..Default::default() };
        let bytes: Vec<u8> = (0..3_000_000u32).map(|i| (i / 5) as u8).collect();
        app.add("cloud", "cloud", -1, &bytes);
        let app = Arc::new(app);
        let t = tree(&app, "cloud", &d);
        assert_eq!(t.item("").unwrap().size, 3_000_000);
        let mut r = t.open("").unwrap();
        assert_eq!(app.asked("open"), 1);
        let mut buf = [0; 4];
        assert_eq!(r.read_at(2_000_000, &mut buf).unwrap(), 4);
        assert_eq!(buf, bytes[2_000_000..2_000_004]);
        assert!(all(r) == bytes);
        // Again, for a part that was lost.
        t.item("").unwrap();
        assert!(all(t.open("").unwrap()) == bytes);
        assert_eq!(std::fs::read_dir(d.0.join("temp")).unwrap().count(), 0);
        // A changed file is not taken from the copy.
        t.item("").unwrap();
        app.docs.lock().unwrap().get_mut("cloud").unwrap().modified = 5;
        t.item("").unwrap();
        let before = app.asked("open");
        t.open("").unwrap();
        assert!(app.asked("open") <= before + 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_that_does_not_fit_is_refused() {
        let d = Dir::new("full");
        let mut app = App { dir: d.0.clone(), pipes: true, ..Default::default() };
        app.add("cloud", "cloud", 1000, &[1; 1000]);
        let mut t = tree(&Arc::new(app), "cloud", &d);
        t.free = |_| Some(SPARE + 999);
        t.item("").unwrap();
        assert_eq!(t.open("").err().unwrap().kind(), ErrorKind::StorageFull);
        t.free = |_| Some(SPARE + 1000);
        assert_eq!(all(t.open("").unwrap()).len(), 1000);
        // Nor does one fill the phone that does not tell its size.
        let mut app = App { dir: d.0.clone(), pipes: true, ..Default::default() };
        app.add("unknown", "unknown", -1, &[1; 1000]);
        let mut t = tree(&Arc::new(app), "unknown", &d);
        t.free = |_| Some(SPARE - 1);
        assert_eq!(t.item("").err().unwrap().kind(), ErrorKind::StorageFull);
    }

    #[test]
    fn a_folder_that_holds_itself_ends() {
        let d = Dir::new("loop");
        let mut app = App::default();
        app.folder("loop");
        let t = tree(&Arc::new(app), "loop", &d);
        let mut id = String::new();
        let mut levels = 0;
        while let Ok(list) = t.list(&id) {
            id = list[0].id.clone();
            levels += 1;
        }
        assert_eq!(levels, DEPTH_MAX);
    }

    #[cfg(unix)]
    #[test]
    fn links_and_pipes_in_a_folder_are_left_out() {
        let d = Dir::new("links");
        std::fs::write(d.0.join("real"), "x").unwrap();
        std::os::unix::fs::symlink("/etc", d.0.join("link")).unwrap();
        let list = Files.list(&d.0.to_string_lossy()).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!((&list[0].name[..], list[0].size), ("real", 1));
    }

    #[test]
    fn a_name_from_a_provider_is_one_plain_name() {
        for (name, plain) in [
            ("photo.jpg", "photo.jpg"),
            ("../../evil", ".._.._evil"),
            ("/etc/passwd", "_etc_passwd"),
            ("..", "file"),
            ("", "file"),
            ("a\0b\n", "a_b_"),
            (".hidden", ".hidden"),
        ] {
            assert_eq!(super::plain(name), plain);
        }
        let long = super::plain(&format!("{}.jpg", "ü".repeat(300)));
        assert!(long.len() <= 230 && long.ends_with("ü.jpg"), "{long}");
    }
}
