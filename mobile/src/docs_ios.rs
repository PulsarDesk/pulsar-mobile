//! Picked files and folders on iOS: the document picker, opened so that nothing is copied, and
//! bookmarks, which keep the right to read a file over a restart of the app.
//!
//! Type-checked only: there is no iOS project yet, so none of this ever ran.

use std::cell::RefCell;
use std::fs::File;
use std::io::Result;
use std::ptr::NonNull;
use std::sync::mpsc;

use objc2::rc::Retained;
use objc2::runtime::{Bool, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread as _, DefinedClass as _, MainThreadMarker, MainThreadOnly};
use objc2_foundation::{
    NSArray, NSData, NSDataBase64DecodingOptions, NSDataBase64EncodingOptions, NSObject, NSObjectProtocol, NSString,
    NSURLBookmarkCreationOptions, NSURLBookmarkResolutionOptions, NSURL,
};
use objc2_ui_kit::{UIDocumentPickerDelegate, UIDocumentPickerViewController, UIViewController};
use objc2_uniform_type_identifiers::{UTTypeFolder, UTTypeItem};
use tauri::{AppHandle, Manager as _, Runtime};
use tauri_plugin_pulsar_video::Doc;

use crate::docs::{Files, Key, Provider};

/// A picked file or folder while the app uses it: outside of that iOS lets nobody read it.
pub(crate) struct Scoped(Retained<NSURL>);

impl Scoped {
    /// From a bookmark (base64). `None`: it is gone, or the app may not read it any more.
    pub(crate) fn open(bookmark: &str) -> Option<Self> {
        let data = NSData::initWithBase64EncodedString_options(
            NSData::alloc(),
            &NSString::from_str(bookmark),
            NSDataBase64DecodingOptions::empty(),
        )?;
        let mut stale = Bool::NO;
        // SAFETY: `stale` outlives the call. A stale bookmark still leads to the file.
        let url = unsafe {
            NSURL::URLByResolvingBookmarkData_options_relativeToURL_bookmarkDataIsStale_error(
                &data,
                NSURLBookmarkResolutionOptions::empty(),
                None,
                &mut stale,
            )
        };
        let url = url.inspect_err(|e| log::warn!("docs: a bookmark leads nowhere: {e}")).ok()?;
        Self::start(url)
    }

    fn start(url: Retained<NSURL>) -> Option<Self> {
        // SAFETY: stopped once, in `drop`.
        unsafe { url.startAccessingSecurityScopedResource() }.then(|| Self(url))
    }

    pub(crate) fn path(&self) -> Option<String> {
        self.0.path().map(|p| p.to_string())
    }

    fn key(&self) -> Option<Key> {
        let bookmark = self
            .0
            .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
                NSURLBookmarkCreationOptions::empty(),
                None,
                None,
            )
            .inspect_err(|e| log::warn!("docs: no bookmark: {e}"))
            .ok()?;
        Some(Key {
            at: bookmark.base64EncodedStringWithOptions(NSDataBase64EncodingOptions::empty()).to_string(),
            name: self.0.lastPathComponent().map(|n| n.to_string()).unwrap_or_default(),
        })
    }
}

impl Drop for Scoped {
    fn drop(&mut self) {
        // SAFETY: started in `start`.
        unsafe { self.0.stopAccessingSecurityScopedResource() };
    }
}

/// While the right to it is held these are plain files.
impl Provider for Scoped {
    fn describe(&self, uri: &str) -> Result<Doc> {
        Files.describe(uri)
    }

    fn list(&self, folder: &str) -> Result<Vec<Doc>> {
        Files.list(folder)
    }

    fn open(&self, uri: &str) -> Result<File> {
        Files.open(uri)
    }
}

// ── The picker ───────────────────────────────────────────────────────────────

define_class!(
    // SAFETY: NSObject has no rules for its subclasses, and `Done` does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "PulsarDocumentPickerDone"]
    #[ivars = mpsc::Sender<Vec<Key>>]
    struct Done;

    unsafe impl NSObjectProtocol for Done {}

    unsafe impl UIDocumentPickerDelegate for Done {
        #[unsafe(method(documentPicker:didPickDocumentsAtURLs:))]
        fn picked(&self, _picker: &UIDocumentPickerViewController, urls: &NSArray<NSURL>) {
            // The right to read comes with these very objects, so the bookmarks are made here.
            let keys = urls.iter().filter_map(|u| Scoped::start(u)?.key()).collect();
            let _ = self.ivars().send(keys);
            DONE.take();
        }

        #[unsafe(method(documentPickerWasCancelled:))]
        fn cancelled(&self, _picker: &UIDocumentPickerViewController) {
            let _ = self.ivars().send(Vec::new());
            DONE.take();
        }
    }
);

thread_local! {
    /// The picker does not keep it.
    static DONE: RefCell<Option<Retained<Done>>> = const { RefCell::new(None) };
}

/// The system's picker, for files or one folder. Blocks until the user is done; empty = dismissed.
pub(crate) fn pick<R: Runtime>(app: &AppHandle<R>, folder: bool) -> std::result::Result<Vec<Key>, String> {
    let (tx, rx) = mpsc::channel();
    let window = app.get_webview_window("main").ok_or("no window")?;
    window
        .with_webview(move |view| {
            let Some(mtm) = MainThreadMarker::new() else { return };
            let Some(screen) = NonNull::new(view.view_controller().cast::<UIViewController>()) else { return };
            let done = Done::alloc(mtm).set_ivars(tx);
            // SAFETY: `init` of NSObject.
            let done: Retained<Done> = unsafe { msg_send![super(done), init] };
            // SAFETY: constants of the system.
            let kind = unsafe { if folder { UTTypeFolder } else { UTTypeItem } };
            // (Without `asCopy`: they are opened where they are.)
            let picker = UIDocumentPickerViewController::initForOpeningContentTypes(
                UIDocumentPickerViewController::alloc(mtm),
                &NSArray::from_slice(&[kind]),
            );
            picker.setAllowsMultipleSelection(!folder);
            picker.setDelegate(Some(ProtocolObject::from_ref(&*done)));
            // One that was left open is over: its sender goes, and its caller hears that.
            DONE.set(Some(done));
            // SAFETY: tauri hands over the window's controller, alive on this thread.
            unsafe { screen.as_ref() }.presentViewController_animated_completion(&picker, true, None);
        })
        .map_err(|e| e.to_string())?;
    // An error: the picker went without an answer.
    Ok(rx.recv().unwrap_or_default())
}
