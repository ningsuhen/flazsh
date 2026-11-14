//! macOS FSEvents streams owned by the watch worker: one stream per recursive
//! root, directory-level events, 100 ms trailing latency, all on one serial
//! dispatch queue. Adding or dropping a root touches only that root's stream.
//! CF objects live in `CFRetained` or are released in `Drop`; no API used
//! here creates a `CFError`.
use crate::watch::EXCLUSION_LIMIT;
use objc2_core_foundation as cf;
use objc2_core_services as fs;
use std::{
    ffi::{c_char, c_void, CStr, OsStr},
    os::unix::ffi::OsStrExt,
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::Arc,
};

const LATENCY: cf::CFTimeInterval = 0.1;
const LOST: fs::FSEventStreamEventFlags = fs::kFSEventStreamEventFlagUserDropped
    | fs::kFSEventStreamEventFlagKernelDropped
    | fs::kFSEventStreamEventFlagRootChanged;

/// One callback's events for one root.
pub struct Batch {
    pub events: usize,
    /// Directories whose direct entries changed.
    pub paths: Vec<PathBuf>,
    /// Subtrees whose events were coalesced or lost: everything beneath is stale.
    pub rescans: Vec<PathBuf>,
}
pub type Sink = Arc<dyn Fn(Batch) + Send + Sync>;

// dispatch2 is not in the lockfile; these three symbols are all we need.
#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    fn FSEventStreamSetDispatchQueue(stream: fs::FSEventStreamRef, queue: *mut c_void);
}
extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_release(object: *mut c_void);
}

/// The serial queue every stream delivers on. Outlive every `Stream`.
pub struct Queue(NonNull<c_void>);
// Dispatch queues are thread-safe objects.
unsafe impl Send for Queue {}
impl Queue {
    pub fn new() -> std::io::Result<Self> {
        // A null attribute makes a serial queue.
        let queue = unsafe { dispatch_queue_create(c"flazsh-fsevents".as_ptr(), std::ptr::null()) };
        NonNull::new(queue)
            .map(Self)
            .ok_or_else(|| std::io::Error::other("dispatch_queue_create failed"))
    }
}
impl Drop for Queue {
    fn drop(&mut self) {
        unsafe { dispatch_release(self.0.as_ptr()) }
    }
}

struct Context {
    root: PathBuf,
    sink: Sink,
}

pub struct Stream {
    raw: fs::FSEventStreamRef,
    started: bool,
    exclusions: Vec<PathBuf>,
}
// Owned and dropped by the single watch worker; FSEvents serializes callbacks
// on the queue and owns the callback context.
unsafe impl Send for Stream {}

impl Stream {
    /// `None` when FSEvents refuses the root; the root then grants no coverage.
    pub fn start(queue: &Queue, root: &Path, exclusions: Vec<PathBuf>, sink: Sink) -> Option<Self> {
        let string = |path: &Path| path.to_str().map(cf::CFString::from_str);
        let roots = cf::CFArray::from_retained_objects(&[string(root)?]);
        let excluded = exclusions
            .iter()
            .map(|path| string(path))
            .collect::<Option<Vec<_>>>()?;
        if excluded.len() > EXCLUSION_LIMIT {
            return None;
        }
        let excluded = cf::CFArray::from_retained_objects(&excluded);
        let info = Box::into_raw(Box::new(Context {
            root: root.to_owned(),
            sink,
        }));
        let mut context = fs::FSEventStreamContext {
            version: 0,
            info: info.cast(),
            retain: None,
            release: Some(release),
            copyDescription: None,
        };
        let raw = unsafe {
            fs::FSEventStreamCreate(
                None,
                Some(callback),
                &mut context,
                roots.as_opaque(),
                fs::kFSEventStreamEventIdSinceNow,
                LATENCY,
                // Directory-level (no FileEvents), trailing latency (no NoDefer).
                fs::kFSEventStreamCreateFlagWatchRoot,
            )
        };
        if raw.is_null() {
            drop(unsafe { Box::from_raw(info) });
            return None;
        }
        // From here `Drop` invalidates and releases; the release callback frees `info`.
        let mut stream = Self {
            raw,
            started: false,
            exclusions,
        };
        unsafe {
            FSEventStreamSetDispatchQueue(raw, queue.0.as_ptr());
            if !stream.exclusions.is_empty()
                && !fs::FSEventStreamSetExclusionPaths(raw, excluded.as_opaque())
            {
                return None;
            }
            stream.started = fs::FSEventStreamStart(raw);
        }
        stream.started.then_some(stream)
    }
    pub fn exclusions(&self) -> &[PathBuf] {
        &self.exclusions
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            if self.started {
                fs::FSEventStreamStop(self.raw);
            }
            fs::FSEventStreamInvalidate(self.raw);
            fs::FSEventStreamRelease(self.raw);
        }
    }
}

unsafe extern "C-unwind" fn release(info: *const c_void) {
    drop(unsafe { Box::from_raw(info.cast_mut().cast::<Context>()) });
}

unsafe extern "C-unwind" fn callback(
    _: fs::ConstFSEventStreamRef,
    info: *mut c_void,
    count: usize,
    paths: NonNull<c_void>,
    flags: NonNull<fs::FSEventStreamEventFlags>,
    _: NonNull<fs::FSEventStreamEventId>,
) {
    let context = unsafe { &*info.cast::<Context>() };
    let paths =
        unsafe { std::slice::from_raw_parts(paths.as_ptr().cast::<*const c_char>(), count) };
    let flags = unsafe { std::slice::from_raw_parts(flags.as_ptr(), count) };
    let mut batch = Batch {
        events: count,
        paths: Vec::new(),
        rescans: Vec::new(),
    };
    for (&path, &flag) in paths.iter().zip(flags) {
        let path = PathBuf::from(OsStr::from_bytes(
            unsafe { CStr::from_ptr(path) }.to_bytes(),
        ));
        if flag & LOST != 0 {
            batch.rescans.push(context.root.clone());
        } else if flag & fs::kFSEventStreamEventFlagMustScanSubDirs != 0 {
            batch.rescans.push(path);
        } else {
            batch.paths.push(path);
        }
    }
    // Directory-level batches repeat the same directory per write (measured:
    // 32 events, 2 directories); only distinct directories go downstream.
    batch.paths.sort_unstable();
    batch.paths.dedup();
    // Never unwind into FSEvents.
    let _ = catch_unwind(AssertUnwindSafe(|| (context.sink)(batch)));
}
