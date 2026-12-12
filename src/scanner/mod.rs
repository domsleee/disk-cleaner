#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
mod windows_volumes;
#[cfg(target_os = "windows")]
pub use windows_volumes::{disk_space, list_volumes};
/// Raw NTFS `$MFT` fast path for elevated whole-volume scans.
#[cfg(target_os = "windows")]
mod windows_ntfs;

use std::collections::HashSet;
#[cfg(target_os = "windows")]
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(all(unix, test))]
use std::os::unix::fs::MetadataExt;

#[cfg(not(target_os = "macos"))]
use rayon::iter::IntoParallelIterator;
#[cfg(not(target_os = "macos"))]
use rayon::prelude::ParallelIterator;

#[cfg(not(target_os = "macos"))]
use crate::tree::FileLeaf;
use crate::tree::{DirNode, FileNode};

/// Information about a mounted volume.
pub struct VolumeInfo {
    pub name: String,
    pub path: PathBuf,
    pub total_bytes: u64,
    pub available_bytes: u64,
}

/// Lossless widening to u64 for statvfs fields whose concrete type
/// varies across platforms (e.g. `fsblkcnt_t` is u32 on macOS, u64 on Linux).
#[cfg(unix)]
#[inline(always)]
fn widen(v: impl Into<u64>) -> u64 {
    v.into()
}

/// Get total and available bytes for the filesystem containing `path`.
#[cfg(unix)]
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;

    let c_path = CString::new(path.to_str()?).ok()?;
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    let result = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if result != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    let block_size = widen(stat.f_frsize);
    let total = widen(stat.f_blocks) * block_size;
    let available = widen(stat.f_bavail) * block_size;
    Some((total, available))
}

#[cfg(not(any(unix, target_os = "windows")))]
pub fn disk_space(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// macOS: keep only local, writable, disk-backed mounts (real drives).
/// Drops mounted disk images (read-only DMGs), network shares, and
/// pseudo/auto filesystems — none of which are meaningful to "clean".
#[cfg(target_os = "macos")]
fn is_real_drive(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(cpath.as_ptr(), &mut sfs) } != 0 {
        return false;
    }
    // statfs reports the fs *containing* path, so require path to BE the
    // mount point — else a plain dir under /Volumes inherits the writable
    // Data volume and passes.
    let on = unsafe { std::ffi::CStr::from_ptr(sfs.f_mntonname.as_ptr()) };
    let is_mount_point = on.to_bytes() == path.as_os_str().as_bytes();
    let local = sfs.f_flags & libc::MNT_LOCAL as u32 != 0;
    let read_only = sfs.f_flags & libc::MNT_RDONLY as u32 != 0;
    // Real block device (/dev/diskN), not //server/share or map auto_home.
    let from = unsafe { std::ffi::CStr::from_ptr(sfs.f_mntfromname.as_ptr()) };
    let disk_backed = from.to_bytes().starts_with(b"/dev/");
    is_mount_point && local && !read_only && disk_backed
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn is_real_drive(_path: &Path) -> bool {
    true
}

/// The startup disk's own name. macOS symlinks it into `/Volumes` under
/// whatever the user called it, which is rarely still "Macintosh HD".
#[cfg(target_os = "macos")]
fn root_volume_name() -> String {
    if let Ok(entries) = std::fs::read_dir("/Volumes") {
        for entry in entries.flatten() {
            let path = entry.path();
            let is_root = std::fs::read_link(&path).is_ok_and(|target| target == Path::new("/"))
                || std::fs::canonicalize(&path).is_ok_and(|c| c == Path::new("/"));
            if is_root && let Some(name) = path.file_name() {
                return name.to_string_lossy().to_string();
            }
        }
    }
    "Macintosh HD".to_string()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn root_volume_name() -> String {
    "Filesystem".to_string()
}

/// List mounted volumes. On macOS, reads `/Volumes/` and includes root `/`.
#[cfg(not(target_os = "windows"))]
pub fn list_volumes() -> Vec<VolumeInfo> {
    let mut volumes = Vec::new();

    // Root filesystem
    if let Some((total, available)) = disk_space(Path::new("/")) {
        volumes.push(VolumeInfo {
            name: root_volume_name(),
            path: PathBuf::from("/"),
            total_bytes: total,
            available_bytes: available,
        });
    }

    // /Volumes entries (excludes self-referencing "Macintosh HD" symlink if present)
    if let Ok(entries) = std::fs::read_dir("/Volumes") {
        for entry in entries.flatten() {
            let path = entry.path();

            // Skip the root volume alias (symlink to /)
            if let Ok(target) = std::fs::read_link(&path)
                && target == Path::new("/")
            {
                continue;
            }

            // Skip if it resolves to root
            if let Ok(canonical) = std::fs::canonicalize(&path)
                && canonical == Path::new("/")
            {
                continue;
            }

            if path.is_dir() && is_real_drive(&path) {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| path.display().to_string());

                if let Some((total, available)) = disk_space(&path) {
                    volumes.push(VolumeInfo {
                        name,
                        path,
                        total_bytes: total,
                        available_bytes: available,
                    });
                }
            }
        }
    }

    volumes
}

// ---------------------------------------------------------------------------
// Dedicated scan thread pool with elevated QoS
// ---------------------------------------------------------------------------

/// Thread pool for scanning, with macOS QoS set to USER_INITIATED to ensure
/// P-core scheduling and elevated I/O priority.
fn scan_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        // 0 = rayon default (core count); oversubscribing measured slower.
        let threads = std::env::var("SCAN_THREADS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .spawn_handler(|thread| {
                let mut b = std::thread::Builder::new();
                if let Some(name) = thread.name() {
                    b = b.name(name.to_owned());
                }
                if let Some(stack_size) = thread.stack_size() {
                    b = b.stack_size(stack_size);
                }
                b.spawn(move || {
                    #[cfg(target_os = "macos")]
                    unsafe {
                        libc::pthread_set_qos_class_self_np(
                            libc::qos_class_t::QOS_CLASS_USER_INITIATED,
                            0,
                        );
                    }
                    thread.run();
                })?;
                Ok(())
            })
            .build()
            .expect("failed to create scan thread pool")
    })
}

/// Sharded set of file ids seen during a scan, used to count hardlinked
/// files (same inode, multiple directory entries) only once. Sharded across
/// several mutexes so the parallel walker's threads rarely contend.
///
/// Keys are 128-bit: macOS packs `(device, file id)` (a file id is only
/// unique within a volume and a scan can cross mount points); Windows uses
/// the native 128-bit `FileId` alone (its bulk walker never crosses volumes —
/// mount points are name-surrogate reparse points, which it skips).
///
/// On macOS only files with link count > 1 ever touch the set. Windows bulk
/// enumeration has no link count, so every nonzero-size file is recorded —
/// the set is cleared once the scan finishes to release that memory.
type InodeShard = Mutex<HashSet<u128>>;

pub struct InodeSet {
    // insert_new() exists only for the macOS/Windows bulk walkers; the
    // generic walker doesn't dedup.
    shards: Box<[InodeShard]>,
}

impl InodeSet {
    const SHARDS: usize = 64;

    pub fn new() -> Self {
        let shards = (0..Self::SHARDS)
            .map(|_| Mutex::new(HashSet::new()))
            .collect();
        Self { shards }
    }

    /// Record a file id; returns `true` the first time it is seen (so the
    /// caller counts its size) and `false` for every later hardlink to the
    /// same inode.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub fn insert_new(&self, key: u128) -> bool {
        let hash = (key as u64) ^ ((key >> 64) as u64).rotate_left(1);
        let shard = &self.shards[(hash as usize) & (Self::SHARDS - 1)];
        shard.lock().unwrap().insert(key)
    }

    /// Drop all recorded ids and release their memory. The set is only
    /// meaningful while a scan is running; on Windows it holds an entry per
    /// scanned file, which is worth freeing once the tree is built.
    pub fn clear(&self) {
        for shard in &self.shards {
            let mut set = shard.lock().unwrap();
            set.clear();
            set.shrink_to_fit();
        }
    }
}

impl Default for InodeSet {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default)]
pub struct ScanProgress {
    pub file_count: AtomicU64,
    pub total_size: AtomicU64,
    /// Failed reads that may leave the tree incomplete, excluding successful retries.
    pub read_errors: AtomicU64,
    pub fallback_count: AtomicU64,
    pub access_denied_fallback_count: AtomicU64,
    pub bulk_scan_fallback_count: AtomicU64,
    pub fallback_details: Mutex<Vec<ScanFallbackDetail>>,
    pub cancelled: AtomicBool,
    /// Hardlinked inodes already counted (dedup). See [`InodeSet`].
    /// Only read by the macOS/Windows bulk walkers; inert elsewhere.
    pub seen_inodes: InodeSet,
    pub mft_used: AtomicBool,
    pub mft_elevation_hint: AtomicBool,
}

#[cfg(target_os = "windows")]
const MAX_FALLBACK_DETAILS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub enum ScanFallbackKind {
    AccessDeniedOpen,
    OtherOpen,
    BulkScan,
    MftRecords,
}

impl ScanFallbackKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::AccessDeniedOpen => "Protected folder",
            Self::OtherOpen => "Open retry",
            Self::BulkScan => "Scan retry",
            Self::MftRecords => "MFT records skipped",
        }
    }
}

pub fn format_fallback_summary(total: u64, access_denied: u64, bulk_scan: u64) -> Option<String> {
    if total == 0 {
        return None;
    }

    let other_open = total
        .saturating_sub(access_denied)
        .saturating_sub(bulk_scan);

    if access_denied > 0 && other_open == 0 && bulk_scan == 0 {
        return Some(format!(
            "Compatibility mode used for {} protected folder{}",
            access_denied,
            if access_denied == 1 { "" } else { "s" }
        ));
    }

    let mut parts = Vec::new();
    if access_denied > 0 {
        parts.push(format!("{access_denied} protected"));
    }
    if other_open > 0 {
        parts.push(format!("{other_open} open issue"));
    }
    if bulk_scan > 0 {
        parts.push(format!("{bulk_scan} scan issue"));
    }

    Some(format!(
        "Compatibility mode used for {} folder{} ({})",
        total,
        if total == 1 { "" } else { "s" },
        parts.join(", ")
    ))
}

#[derive(Clone, Debug)]
pub struct ScanFallbackDetail {
    pub kind: ScanFallbackKind,
    pub path: PathBuf,
    pub error: Box<str>,
}

impl ScanProgress {
    #[cfg(target_os = "windows")]
    pub(crate) fn record_windows_bulk_scan_fallback(
        &self,
        stage: &str,
        path: &Path,
        err: &io::Error,
    ) {
        self.fallback_count.fetch_add(1, Ordering::Relaxed);
        self.bulk_scan_fallback_count
            .fetch_add(1, Ordering::Relaxed);
        self.push_fallback_detail(ScanFallbackKind::BulkScan, path, err);
        log_windows_fallback(stage, path, err);
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn record_windows_mft_parse_errors(&self, count: u64, path: &Path, err: &io::Error) {
        self.read_errors.fetch_add(count, Ordering::Relaxed);
        self.fallback_count.fetch_add(count, Ordering::Relaxed);
        self.bulk_scan_fallback_count
            .fetch_add(count, Ordering::Relaxed);
        self.push_fallback_detail(ScanFallbackKind::MftRecords, path, err);
        log_windows_fallback("raw MFT record parse", path, err);
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn record_windows_mft_blocked_dir(&self, path: &Path) {
        self.read_errors.fetch_add(1, Ordering::Relaxed);
        let err = io::Error::from(io::ErrorKind::PermissionDenied);
        self.fallback_count.fetch_add(1, Ordering::Relaxed);
        self.access_denied_fallback_count
            .fetch_add(1, Ordering::Relaxed);
        self.push_fallback_detail(ScanFallbackKind::AccessDeniedOpen, path, &err);
        log_windows_fallback("raw MFT blocked directory", path, &err);
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn record_windows_child_open_fallback(&self, path: &Path, err: &io::Error) {
        self.fallback_count.fetch_add(1, Ordering::Relaxed);
        let kind = if err.kind() == io::ErrorKind::PermissionDenied {
            self.access_denied_fallback_count
                .fetch_add(1, Ordering::Relaxed);
            ScanFallbackKind::AccessDeniedOpen
        } else {
            ScanFallbackKind::OtherOpen
        };
        self.push_fallback_detail(kind, path, err);
        log_windows_fallback("child open", path, err);
    }

    pub fn fallback_details_snapshot(&self) -> Vec<ScanFallbackDetail> {
        self.fallback_details
            .lock()
            .expect("fallback details lock poisoned")
            .clone()
    }

    #[cfg(target_os = "windows")]
    fn push_fallback_detail(&self, kind: ScanFallbackKind, path: &Path, err: &io::Error) {
        let mut details = self
            .fallback_details
            .lock()
            .expect("fallback details lock poisoned");
        if details.len() < MAX_FALLBACK_DETAILS {
            details.push(ScanFallbackDetail {
                kind,
                path: path.to_path_buf(),
                error: err.to_string().into_boxed_str(),
            });
        }
    }
}

#[cfg(target_os = "windows")]
static FALLBACK_LOGGING: OnceLock<bool> = OnceLock::new();

/// Call before the first scan when diagnostic paths must stay out of stderr.
#[cfg(target_os = "windows")]
pub fn disable_fallback_logging() {
    let _ = FALLBACK_LOGGING.set(false);
}

#[cfg(target_os = "windows")]
fn windows_fallback_logging_enabled() -> bool {
    *FALLBACK_LOGGING.get_or_init(|| {
        std::env::var("DISK_CLEANER_LOG_WINDOWS_FALLBACKS").is_ok_and(|value| value != "0")
    })
}

#[cfg(target_os = "windows")]
fn log_windows_fallback(stage: &str, path: &Path, err: &io::Error) {
    if windows_fallback_logging_enabled() {
        eprintln!(
            "[scan][windows] bulk fallback ({stage}) for {}: {err}",
            path.display()
        );
    }
}

/// Build a set of paths to skip during scanning to avoid double-counting.
/// On macOS APFS, `/System/Volumes/Data` contains the real user data but is also
/// accessible via firmlinks (e.g. `/Users` → `/System/Volumes/Data/Users`).
/// Scanning from `/` without skipping Data counts everything twice.
/// Mount points under `/Volumes/` also cause inflation when scanning root.
fn build_skip_set(root: &Path) -> Arc<HashSet<PathBuf>> {
    let mut skip = platform_skip_paths(root);
    skip.retain(|p| p.starts_with(root));
    Arc::new(skip)
}

#[cfg(target_os = "macos")]
fn platform_skip_paths(root: &Path) -> HashSet<PathBuf> {
    let mut skip = HashSet::new();

    let data_vol = Path::new("/System/Volumes/Data");
    // Only apply APFS dedup when scanning from a path that isn't under the Data volume
    if !root.starts_with(data_vol) {
        // Skip the entire Data volume — all user-visible content is
        // accessible via firmlinks from the root, so descending into
        // /System/Volumes/Data would double-count everything.
        skip.insert(data_vol.to_path_buf());

        // Also skip other APFS sub-volume mounts that inflate size
        for sub in &[
            "Preboot",
            "Recovery",
            "VM",
            "Update",
            "BaseSystem",
            "FieldService",
            "FieldServiceDiagnostic",
            "FieldServiceRepair",
            "iSCPreboot",
            "xarts",
            "Hardware",
        ] {
            let p = Path::new("/System/Volumes").join(sub);
            if p.exists() && !root.starts_with(&p) {
                skip.insert(p);
            }
        }
    }

    // Skip mount points under /Volumes/ to avoid counting other drives.
    // /Volumes/ contains mount points like "Macintosh HD" (root alias) and
    // "Macintosh HD - Data" (Data volume alias) plus external drives.
    // When scanning root, traversing these re-counts the same data.
    if !root.starts_with("/Volumes/")
        && root != Path::new("/Volumes")
        && let Ok(entries) = std::fs::read_dir("/Volumes")
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path != root {
                skip.insert(path);
            }
        }
    }

    skip
}

#[cfg(target_os = "linux")]
fn platform_skip_paths(root: &Path) -> HashSet<PathBuf> {
    // A scan of / should not walk virtual filesystems, other drives, bind
    // mounts or mounted snap images. Explicitly selected mounts still work.
    if root != Path::new("/") {
        return HashSet::new();
    }
    let mut skip: HashSet<_> = ["/proc", "/sys", "/dev", "/run", "/snap"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    if let Ok(bytes) = std::fs::read("/proc/self/mountinfo") {
        for line in String::from_utf8_lossy(&bytes).lines() {
            if let Some(mount) = line.split_ascii_whitespace().nth(4)
                && mount != "/"
            {
                skip.insert(PathBuf::from(
                    mount
                        .replace("\\040", " ")
                        .replace("\\011", "\t")
                        .replace("\\012", "\n")
                        .replace("\\134", "\\"),
                ));
            }
        }
    }
    skip
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn platform_skip_paths(_root: &Path) -> HashSet<PathBuf> {
    HashSet::new()
}

pub fn scan_directory(root: &Path, progress: Arc<ScanProgress>) -> FileNode {
    let skip = build_skip_set(root);
    scan_pool().install(|| scan_directory_inner(root, progress, skip))
}

fn scan_directory_inner(
    root: &Path,
    progress: Arc<ScanProgress>,
    skip: Arc<HashSet<PathBuf>>,
) -> FileNode {
    // Root node gets the full absolute path as its name so that
    // path reconstruction (root.name / child.name / ...) produces
    // correct absolute paths.
    #[cfg(target_os = "macos")]
    let mut root_node = {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        // Compute root dir's name and hidden status (child dirs get these
        // from the parent's bulk call, but the root has no parent).
        let root_name: Box<str> = root
            .file_name()
            .map(|n| os_name_to_boxed(n.to_os_string()))
            .unwrap_or_else(|| root.to_string_lossy().into_owned().into_boxed_str());
        let root_hidden = std::fs::symlink_metadata(root)
            .map(|m| is_hidden_from_metadata(&root_name, &m))
            .unwrap_or_else(|_| root_name.starts_with('.'));

        // Open root directory fd — children will use openat() for
        // fd-relative opens instead of resolving full paths from /.
        let root_fd = CString::new(root.as_os_str().as_bytes())
            .ok()
            .map(|c| unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) })
            .unwrap_or(-1);
        if root_fd < 0 {
            progress.read_errors.fetch_add(1, Ordering::Relaxed);
            FileNode::Dir(Box::new(DirNode {
                name: root_name,
                size: 0,
                children: Vec::new(),
                expanded: false,
                hidden: root_hidden,
            }))
        } else {
            macos::walk_dir_bulk(root_fd, root, root_name, root_hidden, &progress, &skip)
        }
    };
    #[cfg(target_os = "windows")]
    let mut root_node = {
        let root_name: Box<str> = root
            .file_name()
            .map(|n| os_name_to_boxed(n.to_os_string()))
            .unwrap_or_else(|| root.to_string_lossy().into_owned().into_boxed_str());
        let root_hidden = std::fs::symlink_metadata(root)
            .map(|m| is_hidden_from_metadata(&root_name, &m))
            .unwrap_or_else(|_| root_name.starts_with('.'));

        let mft_node = if let Some(eligibility) = windows_ntfs::should_use_mft_scan(root, &progress)
        {
            match windows_ntfs::scan_volume_tree(root, &eligibility, &progress) {
                Ok(node) => {
                    progress.mft_used.store(true, Ordering::Relaxed);
                    Some(node)
                }
                Err(_) if progress.cancelled.load(Ordering::Relaxed) => {
                    Some(FileNode::Dir(Box::new(DirNode {
                        name: root_name.clone(),
                        size: 0,
                        children: Vec::new(),
                        expanded: false,
                        hidden: false,
                    })))
                }
                Err(err) => {
                    // Reset MFT totals before the fallback walker accumulates its own.
                    progress.file_count.store(0, Ordering::Relaxed);
                    progress.total_size.store(0, Ordering::Relaxed);
                    if !windows_ntfs::is_mft_declined(&err) {
                        progress.record_windows_bulk_scan_fallback("raw MFT scan", root, &err);
                    }
                    None
                }
            }
        } else {
            None
        };

        if let Some(node) = mft_node {
            node
        } else {
            match windows::DirectoryHandle::open_root(root).and_then(|root_dir| {
                windows::walk_dir_bulk(
                    root_dir,
                    root,
                    root_name.clone(),
                    root_hidden,
                    &progress,
                    &skip,
                )
            }) {
                Ok(node) => node,
                Err(err) => {
                    progress.record_windows_bulk_scan_fallback("root bulk scan", root, &err);
                    walk_dir(root, &progress, &skip)
                }
            }
        }
    };
    #[cfg(not(target_os = "macos"))]
    #[cfg(not(target_os = "windows"))]
    let mut root_node = walk_dir(root, &progress, &skip);
    // The dedup set is only needed while walking; on Windows it holds an id
    // per scanned file (can be ~100 MB on a full-drive scan) and the progress
    // struct outlives the scan, so release it now.
    progress.seen_inodes.clear();
    crate::tree::sort_children_recursive(&mut root_node);
    root_node.set_expanded(true);
    // Override name to be the full path (walk_dir used file_name only).
    // The scan root is explicitly chosen by the user, so it must always be
    // visible — drive roots like `C:\` carry FILE_ATTRIBUTE_HIDDEN on Windows,
    // which would otherwise hide the whole tree when "Show hidden" is off.
    if let FileNode::Dir(d) = &mut root_node {
        d.name = root.to_string_lossy().into_owned().into_boxed_str();
        d.hidden = false;
    }
    root_node
}

/// Convert an OsString to Box<str>, reusing the OsString allocation when
/// the name is valid UTF-8 (the common case on macOS/Linux). `into_string()`
/// transfers ownership of the inner buffer instead of copying the bytes.
fn os_name_to_boxed(name: std::ffi::OsString) -> Box<str> {
    match name.into_string() {
        Ok(s) => s.into_boxed_str(),
        Err(os) => os.to_string_lossy().into_owned().into_boxed_str(),
    }
}

#[cfg(target_os = "macos")]
use macos::is_hidden_from_metadata;

#[cfg(target_os = "windows")]
fn is_hidden_from_metadata(name: &str, metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;

    name.starts_with('.') || metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}

#[cfg(not(target_os = "macos"))]
#[cfg(not(target_os = "windows"))]
fn is_hidden_from_metadata(name: &str, _metadata: &std::fs::Metadata) -> bool {
    name.starts_with('.')
}

// ---------------------------------------------------------------------------
// Non-macOS directory walker
// ---------------------------------------------------------------------------

/// Parallel recursive directory walk using `read_dir` + per-entry `lstat`.
/// Used on non-macOS platforms; macOS uses `walk_dir_bulk` instead.
#[cfg(not(target_os = "macos"))]
fn walk_dir(dir: &Path, progress: &Arc<ScanProgress>, skip: &Arc<HashSet<PathBuf>>) -> FileNode {
    let dir_name: Box<str> = dir
        .file_name()
        .map(|n| os_name_to_boxed(n.to_os_string()))
        .unwrap_or_else(|| dir.to_string_lossy().into_owned().into_boxed_str());

    let dir_hidden = std::fs::symlink_metadata(dir)
        .map(|m| is_hidden_from_metadata(&dir_name, &m))
        .unwrap_or_else(|_| dir_name.starts_with('.'));

    // Build the empty fallback only in early-return paths to avoid cloning
    // dir_name and allocating a Vec on every directory visit.

    // Bail out early if scan was cancelled
    if progress.cancelled.load(Ordering::Relaxed) {
        return FileNode::Dir(Box::new(DirNode {
            name: dir_name,
            size: 0,
            children: Vec::new(),
            expanded: false,
            hidden: dir_hidden,
        }));
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            progress.read_errors.fetch_add(1, Ordering::Relaxed);
            return FileNode::Dir(Box::new(DirNode {
                name: dir_name,
                size: 0,
                children: Vec::new(),
                expanded: false,
                hidden: dir_hidden,
            }));
        }
    };

    // Collect entries eagerly so rayon gets full workload visibility.
    let count_error = |_: &std::io::Error| {
        progress.read_errors.fetch_add(1, Ordering::Relaxed);
    };
    let dir_entries: Vec<_> = entries
        .filter_map(|e| e.inspect_err(count_error).ok())
        .collect();

    let mut children: Vec<FileNode> = Vec::with_capacity(dir_entries.len());
    let mut subdirs: Vec<PathBuf> = Vec::new();

    for entry in dir_entries {
        if progress.cancelled.load(Ordering::Relaxed) {
            break;
        }
        let ft = match entry.file_type().inspect_err(count_error) {
            Ok(ft) => ft,
            Err(_) => continue,
        };

        if ft.is_dir() {
            let path = entry.path();
            if !skip.contains(&path) {
                subdirs.push(path);
            }
        } else if ft.is_file() {
            let metadata = match entry.metadata().inspect_err(count_error) {
                Ok(m) => m,
                Err(_) => continue,
            };
            #[cfg(unix)]
            let len = {
                use std::os::unix::fs::MetadataExt;
                metadata.blocks() * 512
            };
            // On-disk allocation, matching the Windows bulk walker. Falls
            // back to logical size if the query fails.
            #[cfg(windows)]
            let len = windows::allocation_size(&entry.path()).unwrap_or(metadata.len());
            #[cfg(not(any(unix, windows)))]
            let len = metadata.len();
            progress.file_count.fetch_add(1, Ordering::Relaxed);
            progress.total_size.fetch_add(len, Ordering::Relaxed);
            let name = os_name_to_boxed(entry.file_name());
            let hidden = is_hidden_from_metadata(&name, &metadata);
            children.push(FileNode::File(FileLeaf::new(name, len, hidden)));
        }
    }

    // Small-dir sequential fallback — skip rayon for few subdirs.
    const PAR_THRESHOLD: usize = 4;
    if subdirs.len() <= PAR_THRESHOLD {
        for path in subdirs {
            children.push(walk_dir(&path, progress, skip));
        }
    } else {
        let dir_children: Vec<FileNode> = subdirs
            .into_par_iter()
            .map(|path| walk_dir(&path, progress, skip))
            .collect();
        children.extend(dir_children);
    }

    let size = children.iter().map(|c| c.size()).sum();

    FileNode::Dir(Box::new(DirNode {
        name: dir_name,
        size,
        children,
        expanded: false,
        hidden: dir_hidden,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_root_scan_excludes_nested_mounts() {
        let skip = platform_skip_paths(Path::new("/"));
        assert!(skip.contains(Path::new("/proc")));
        assert!(skip.contains(Path::new("/sys")));
        assert!(!skip.contains(Path::new("/")));
        assert!(platform_skip_paths(Path::new("/proc")).is_empty());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn root_volume_is_named_after_the_disk() {
        let name = root_volume_name();
        assert!(!name.trim().is_empty());
        assert!(!name.contains('/'), "{name}");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(name, "Filesystem");
    }

    fn new_progress() -> Arc<ScanProgress> {
        Arc::new(ScanProgress::default())
    }

    /// On-disk allocation size via `FILE_STANDARD_INFO` — the reference
    /// value the scanner is expected to report on Windows.
    #[cfg(target_os = "windows")]
    fn allocation_size(path: &Path) -> u64 {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
        };

        let file = fs::File::open(path).unwrap();
        let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileStandardInfo,
                (&mut info as *mut FILE_STANDARD_INFO).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        assert_ne!(ok, 0, "GetFileInformationByHandleEx failed");
        info.AllocationSize as u64
    }

    #[test]
    fn scan_empty_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress.clone());

        assert!(root.is_dir());
        assert!(root.children().is_empty());
        assert_eq!(root.size(), 0);
        assert!(root.expanded());
        assert_eq!(progress.file_count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn scan_flat_files() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("a.txt"), "hello").unwrap();
        fs::write(tmp.path().join("b.txt"), "hi").unwrap();

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress.clone());

        assert_eq!(root.children().len(), 2);
        assert_eq!(progress.file_count.load(Ordering::Relaxed), 2);
        // On unix, sizes are reported as disk usage (blocks * 512), not apparent size.
        // Both small files fit in one block each, so they report the same on-disk size.
        #[cfg(unix)]
        {
            let expected_per_file = fs::metadata(tmp.path().join("a.txt")).unwrap().blocks() * 512;
            assert_eq!(root.size(), expected_per_file * 2);
        }
        // Windows reports on-disk allocation. These files are tiny enough to
        // be MFT-resident, where the directory index and FILE_STANDARD_INFO
        // can disagree by an 8-byte rounding unit — so assert a band rather
        // than exact equality. Exact checks live in the dedicated
        // windows_reports_allocation_* tests, which use non-resident files.
        #[cfg(windows)]
        {
            let reference = allocation_size(&tmp.path().join("a.txt"))
                + allocation_size(&tmp.path().join("b.txt"));
            assert!(
                root.size() >= 7 && root.size() <= reference + 16,
                "expected size in [7, {}], got {}",
                reference + 16,
                root.size()
            );
        }
        #[cfg(not(any(unix, windows)))]
        {
            assert_eq!(root.size(), 7);
        }
    }

    // Hardlink dedup is implemented in the macOS bulk walker.
    #[cfg(target_os = "macos")]
    #[test]
    fn scan_dedups_hardlinks() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("orig.bin"), vec![0u8; 8192]).unwrap();
        fs::hard_link(tmp.path().join("orig.bin"), tmp.path().join("link1.bin")).unwrap();
        fs::hard_link(tmp.path().join("orig.bin"), tmp.path().join("link2.bin")).unwrap();

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress.clone());

        // Three directory entries, but the shared inode's size counts once.
        assert_eq!(root.children().len(), 3);
        assert_eq!(progress.file_count.load(Ordering::Relaxed), 3);
        let one_alloc = fs::metadata(tmp.path().join("orig.bin")).unwrap().blocks() * 512;
        assert_eq!(
            root.size(),
            one_alloc,
            "hardlinked inode should count once, not 3x"
        );
        assert_eq!(progress.total_size.load(Ordering::Relaxed), one_alloc);
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn find_file<'a>(node: &'a FileNode, name: &str) -> Option<&'a FileNode> {
        for c in node.children() {
            if !c.is_dir() && c.name() == name {
                return Some(c);
            }
            if c.is_dir()
                && let Some(f) = find_file(c, name)
            {
                return Some(f);
            }
        }
        None
    }

    // Hard links in *different* directories are walked by separate threads;
    // the shared inode set must still count the inode's size only once.
    #[cfg(target_os = "macos")]
    #[test]
    fn scan_dedups_hardlinks_across_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("a")).unwrap();
        fs::create_dir(tmp.path().join("b")).unwrap();
        fs::write(tmp.path().join("a/orig.bin"), vec![0u8; 8192]).unwrap();
        fs::hard_link(tmp.path().join("a/orig.bin"), tmp.path().join("b/link.bin")).unwrap();

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress.clone());

        let one = fs::metadata(tmp.path().join("a/orig.bin"))
            .unwrap()
            .blocks()
            * 512;
        assert_eq!(root.size(), one, "cross-dir hardlink counted once");
        assert_eq!(progress.total_size.load(Ordering::Relaxed), one);
        assert!(find_file(&root, "orig.bin").unwrap().is_hard_link());
        assert!(find_file(&root, "link.bin").unwrap().is_hard_link());
    }

    // The hard-link flag is set for every link and never for a normal file.
    #[cfg(target_os = "macos")]
    #[test]
    fn scan_hardlink_flag_only_on_links() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("normal.bin"), vec![0u8; 4096]).unwrap();
        fs::write(tmp.path().join("shared.bin"), vec![0u8; 4096]).unwrap();
        fs::hard_link(
            tmp.path().join("shared.bin"),
            tmp.path().join("shared2.bin"),
        )
        .unwrap();

        let root = scan_directory(tmp.path(), new_progress());
        assert!(!find_file(&root, "normal.bin").unwrap().is_hard_link());
        assert!(find_file(&root, "shared.bin").unwrap().is_hard_link());
        assert!(find_file(&root, "shared2.bin").unwrap().is_hard_link());
    }

    // A file with nlink>1 whose other links are outside the scan is counted
    // once at full size (it genuinely occupies that space here).
    #[cfg(target_os = "macos")]
    #[test]
    fn scan_hardlink_single_link_in_scope_full_size() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir(&sub).unwrap();
        // orig lives outside `sub`; only its link is scanned.
        fs::write(tmp.path().join("orig.bin"), vec![0u8; 8192]).unwrap();
        fs::hard_link(tmp.path().join("orig.bin"), sub.join("only-link.bin")).unwrap();

        let progress = new_progress();
        let root = scan_directory(&sub, progress.clone());

        let one = fs::metadata(sub.join("only-link.bin")).unwrap().blocks() * 512;
        assert_eq!(root.size(), one, "single in-scope link keeps full size");
        assert!(find_file(&root, "only-link.bin").unwrap().is_hard_link());
    }

    /// Count leaves carrying the hard-link mark anywhere in the tree.
    #[cfg(target_os = "windows")]
    fn count_hard_link_marks(node: &FileNode) -> usize {
        let own = usize::from(node.is_hard_link());
        own + node
            .children()
            .iter()
            .map(count_hard_link_marks)
            .sum::<usize>()
    }

    // Windows dedups by file id alone (no link count in bulk enumeration), so
    // exactly one entry per inode keeps the size; the rest count 0 and are
    // marked as hard links. Which entry wins depends on walk order.
    #[cfg(target_os = "windows")]
    #[test]
    fn scan_dedups_hardlinks_windows() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("orig.bin"), vec![0u8; 8192]).unwrap();
        fs::hard_link(tmp.path().join("orig.bin"), tmp.path().join("link1.bin")).unwrap();
        fs::hard_link(tmp.path().join("orig.bin"), tmp.path().join("link2.bin")).unwrap();

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress.clone());

        // Three directory entries, but the shared inode's size counts once.
        assert_eq!(root.children().len(), 3);
        assert_eq!(progress.file_count.load(Ordering::Relaxed), 3);
        assert_eq!(
            root.size(),
            8192,
            "hardlinked inode should count once, not 3x"
        );
        assert_eq!(progress.total_size.load(Ordering::Relaxed), 8192);
        // First-seen entry is unmarked (link count is unknowable in bulk
        // enumeration); the two later sightings are marked.
        assert_eq!(count_hard_link_marks(&root), 2);
    }

    // Hard links in *different* directories can be walked by separate
    // threads; the shared inode set must still count the size only once.
    #[cfg(target_os = "windows")]
    #[test]
    fn scan_dedups_hardlinks_across_dirs_windows() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("a")).unwrap();
        fs::create_dir(tmp.path().join("b")).unwrap();
        fs::write(tmp.path().join("a/orig.bin"), vec![0u8; 8192]).unwrap();
        fs::hard_link(tmp.path().join("a/orig.bin"), tmp.path().join("b/link.bin")).unwrap();

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress.clone());

        assert_eq!(root.size(), 8192, "cross-dir hardlink counted once");
        assert_eq!(progress.total_size.load(Ordering::Relaxed), 8192);
        assert_eq!(count_hard_link_marks(&root), 1);
    }

    // Independent files must never be deduped or marked, even with equal
    // sizes and contents.
    #[cfg(target_os = "windows")]
    #[test]
    fn scan_windows_distinct_files_not_deduped() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("normal.bin"), vec![0u8; 4096]).unwrap();
        fs::write(tmp.path().join("shared.bin"), vec![0u8; 4096]).unwrap();
        fs::hard_link(
            tmp.path().join("shared.bin"),
            tmp.path().join("shared2.bin"),
        )
        .unwrap();

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress.clone());

        assert_eq!(root.size(), 8192, "two distinct inodes count in full");
        assert!(!find_file(&root, "normal.bin").unwrap().is_hard_link());
        assert_eq!(count_hard_link_marks(&root), 1);
    }

    // Zero-size files never enter the dedup set: nothing to over-count, and
    // skipping them keeps the set (an entry per scanned file) smaller.
    #[cfg(target_os = "windows")]
    #[test]
    fn scan_windows_zero_size_hardlinks_unmarked() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("empty.bin"), b"").unwrap();
        fs::hard_link(tmp.path().join("empty.bin"), tmp.path().join("empty2.bin")).unwrap();

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress.clone());

        assert_eq!(root.children().len(), 2);
        assert_eq!(root.size(), 0);
        assert_eq!(count_hard_link_marks(&root), 0);
    }

    #[test]
    fn scan_nested_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("file.bin"), vec![0u8; 100]).unwrap();
        fs::write(tmp.path().join("root.txt"), "r").unwrap();

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress.clone());

        assert_eq!(root.children().len(), 2);
        assert_eq!(progress.file_count.load(Ordering::Relaxed), 2);

        // Both small files use one block each on unix, so same on-disk size
        #[cfg(unix)]
        {
            let block_size = fs::metadata(sub.join("file.bin")).unwrap().blocks() * 512;
            assert_eq!(root.size(), block_size * 2);
        }
        // Band rather than exact equality — see scan_flat_files for why
        // (MFT-resident allocation reporting is inconsistent).
        #[cfg(windows)]
        {
            let reference = allocation_size(&sub.join("file.bin"))
                + allocation_size(&tmp.path().join("root.txt"));
            assert!(
                root.size() >= 101 && root.size() <= reference + 16,
                "expected size in [101, {}], got {}",
                reference + 16,
                root.size()
            );
        }
        #[cfg(not(any(unix, windows)))]
        {
            assert_eq!(root.size(), 101);
        }

        // sub dir should sort before root.txt (or equal size, stable order)
        let sub_node = &root.children().iter().find(|c| c.name() == "sub").unwrap();
        assert!(sub_node.is_dir());
        assert_eq!(sub_node.children().len(), 1);
    }

    #[test]
    fn root_is_expanded_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress);
        assert!(root.expanded());
    }

    #[test]
    fn children_not_expanded_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("child")).unwrap();
        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress);
        assert!(!root.children()[0].expanded());
    }

    #[test]
    #[cfg(unix)]
    fn sparse_file_reports_apparent_size_not_disk_usage() {
        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::tempdir().unwrap();
        let sparse_path = tmp.path().join("sparse.raw");

        // Create a sparse file: seek to 1GB and write one byte.
        // Apparent size = 1GB+1, but actual disk usage is one block (~4KB).
        let file = fs::File::create(&sparse_path).unwrap();
        use std::io::{Seek, Write};
        let mut writer = std::io::BufWriter::new(file);
        writer
            .seek(std::io::SeekFrom::Start(1_000_000_000))
            .unwrap();
        writer.write_all(b"\0").unwrap();
        writer.flush().unwrap();
        drop(writer);

        let meta = fs::metadata(&sparse_path).unwrap();
        let apparent = meta.len();
        let on_disk = meta.blocks() * 512;

        // Confirm the file is actually sparse
        assert_eq!(apparent, 1_000_000_001);
        assert!(
            on_disk < 1_000_000,
            "expected sparse file to use <1MB on disk, got {on_disk}"
        );

        // Scanner should report actual disk usage, not apparent size
        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress.clone());
        let scanned_size = root.size();

        assert_eq!(
            scanned_size, on_disk,
            "scanner should report on-disk size, not apparent size"
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_reports_allocation_not_logical_size() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("file.bin");
        // 5000 bytes is non-resident and can't be cluster-aligned (clusters
        // are powers of two >= 512), so allocation must differ from logical.
        fs::write(&path, vec![0u8; 5000]).unwrap();

        let on_disk = allocation_size(&path);
        assert_ne!(on_disk, 5000, "allocation should be cluster-rounded");

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress);
        assert_eq!(
            root.size(),
            on_disk,
            "scanner should report on-disk allocation, not logical size"
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_sparse_file_reports_allocation_not_apparent_size() {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::windows::io::AsRawHandle;

        const FSCTL_SET_SPARSE: u32 = 0x000900C4;
        // Declared manually to avoid enabling the Win32_System_IO feature
        // of windows-sys for a single test.
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn DeviceIoControl(
                handle: *mut core::ffi::c_void,
                code: u32,
                in_buf: *const core::ffi::c_void,
                in_len: u32,
                out_buf: *mut core::ffi::c_void,
                out_len: u32,
                returned: *mut u32,
                overlapped: *mut core::ffi::c_void,
            ) -> i32;
        }

        let tmp = tempfile::tempdir().unwrap();
        let sparse_path = tmp.path().join("sparse.raw");

        // Create a sparse file: mark sparse, then write one byte at 100MB.
        // Apparent size = 100MB+1, but only the final cluster is allocated.
        let mut file = fs::File::create(&sparse_path).unwrap();
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0, "FSCTL_SET_SPARSE failed");
        file.seek(SeekFrom::Start(100_000_000)).unwrap();
        file.write_all(b"x").unwrap();
        file.sync_all().unwrap();
        drop(file);

        let apparent = fs::metadata(&sparse_path).unwrap().len();
        let on_disk = allocation_size(&sparse_path);
        assert_eq!(apparent, 100_000_001);
        assert!(
            on_disk < 1_000_000,
            "expected sparse file to allocate <1MB on disk, got {on_disk}"
        );

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress.clone());
        assert_eq!(
            root.size(),
            on_disk,
            "scanner should report on-disk allocation, not apparent size"
        );
        assert_eq!(
            progress.total_size.load(Ordering::Relaxed),
            on_disk,
            "progress counter should also report on-disk allocation"
        );
    }

    /// Set the macOS UF_HIDDEN flag on a path using chflags(2).
    #[cfg(target_os = "macos")]
    fn set_uf_hidden(path: &Path) {
        let c_path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        let rc = unsafe { libc::lstat(c_path.as_ptr(), stat.as_mut_ptr()) };
        assert_eq!(rc, 0, "lstat failed");
        let stat = unsafe { stat.assume_init() };
        let rc = unsafe { libc::chflags(c_path.as_ptr(), stat.st_flags | 0x8000) };
        assert_eq!(rc, 0, "chflags failed");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn uf_hidden_file_detected_as_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        // Non-dot file with UF_HIDDEN flag
        let hidden_file = tmp.path().join("visible_name.txt");
        fs::write(&hidden_file, "secret").unwrap();
        set_uf_hidden(&hidden_file);

        // Normal non-dot file for comparison
        fs::write(tmp.path().join("normal.txt"), "hello").unwrap();

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress);

        let hidden_node = root
            .children()
            .iter()
            .find(|c| c.name() == "visible_name.txt")
            .expect("hidden file should appear in scan");
        assert!(
            hidden_node.is_hidden(),
            "UF_HIDDEN file should be marked hidden"
        );

        let normal_node = root
            .children()
            .iter()
            .find(|c| c.name() == "normal.txt")
            .expect("normal file should appear in scan");
        assert!(!normal_node.is_hidden(), "normal file should not be hidden");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn uf_hidden_dir_detected_as_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        // Non-dot directory with UF_HIDDEN flag
        let hidden_dir = tmp.path().join("secret_dir");
        fs::create_dir(&hidden_dir).unwrap();
        fs::write(hidden_dir.join("child.txt"), "data").unwrap();
        set_uf_hidden(&hidden_dir);

        // Normal directory for comparison
        let normal_dir = tmp.path().join("normal_dir");
        fs::create_dir(&normal_dir).unwrap();

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress);

        let hidden_node = root
            .children()
            .iter()
            .find(|c| c.name() == "secret_dir")
            .expect("hidden dir should appear in scan");
        assert!(
            hidden_node.is_hidden(),
            "UF_HIDDEN dir should be marked hidden"
        );
        assert_eq!(
            hidden_node.children().len(),
            1,
            "hidden dir contents should still be scanned"
        );

        let normal_node = root
            .children()
            .iter()
            .find(|c| c.name() == "normal_dir")
            .expect("normal dir should appear in scan");
        assert!(!normal_node.is_hidden(), "normal dir should not be hidden");
    }

    #[cfg(target_os = "windows")]
    fn set_hidden_attribute(path: &Path) {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_HIDDEN, GetFileAttributesW, SetFileAttributesW,
        };

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        assert_ne!(attrs, u32::MAX, "GetFileAttributesW failed");
        let rc = unsafe { SetFileAttributesW(wide.as_ptr(), attrs | FILE_ATTRIBUTE_HIDDEN) };
        assert_ne!(rc, 0, "SetFileAttributesW failed");
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_hidden_attribute_detected_as_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        let hidden_file = tmp.path().join("visible_name.txt");
        fs::write(&hidden_file, "secret").unwrap();
        set_hidden_attribute(&hidden_file);

        fs::write(tmp.path().join("normal.txt"), "hello").unwrap();

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress);

        let hidden_node = root
            .children()
            .iter()
            .find(|c| c.name() == "visible_name.txt")
            .expect("hidden file should appear in scan");
        assert!(
            hidden_node.is_hidden(),
            "FILE_ATTRIBUTE_HIDDEN file should be marked hidden"
        );

        let normal_node = root
            .children()
            .iter()
            .find(|c| c.name() == "normal.txt")
            .expect("normal file should appear in scan");
        assert!(!normal_node.is_hidden(), "normal file should not be hidden");
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_hidden_scan_root_is_never_marked_hidden() {
        // Drive roots like `C:\` carry FILE_ATTRIBUTE_HIDDEN on Windows. The
        // scan root is chosen explicitly by the user, so it must always be
        // visible — otherwise the UI filter hides the entire tree when
        // "Show hidden" is off.
        let tmp = tempfile::tempdir().unwrap();
        set_hidden_attribute(tmp.path());
        fs::write(tmp.path().join("normal.txt"), "hello").unwrap();

        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress);

        assert!(
            !root.is_hidden(),
            "scan root must not be hidden even when it has FILE_ATTRIBUTE_HIDDEN"
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_bulk_child_open_failure_falls_back_to_generic_walk() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir(&sub).unwrap();
        // 5000 bytes is non-resident, so its on-disk allocation is at least
        // one cluster and strictly larger than the logical 5000 (regardless
        // of cluster size). This lets us assert the fallback path reports
        // on-disk allocation, not logical size.
        let nested = sub.join("nested.bin");
        fs::write(&nested, vec![0u8; 5000]).unwrap();
        fs::write(tmp.path().join("root.txt"), "root").unwrap();

        let _guard = windows::fail_open_relative_for_name("sub");
        let progress = new_progress();
        let root = scan_directory(tmp.path(), progress.clone());

        let sub_node = root
            .children()
            .iter()
            .find(|c| c.name() == "sub")
            .expect("sub directory should appear in scan");
        assert!(sub_node.is_dir(), "sub should remain a directory");
        assert_eq!(
            sub_node.children().len(),
            1,
            "failed Windows bulk child open should fall back and still scan contents"
        );
        // The fallback (generic walk) must report on-disk allocation too,
        // matching the bulk walker — not logical metadata.len() (5000).
        let nested_size = sub_node.children()[0].size();
        let nested_alloc = allocation_size(&nested);
        assert_eq!(
            nested_size, nested_alloc,
            "fallback path should report on-disk allocation ({nested_alloc}), got {nested_size}"
        );
        assert!(
            nested_size > 5000,
            "on-disk allocation of a non-resident 5000-byte file must exceed its logical size"
        );
        assert_eq!(
            progress.file_count.load(Ordering::Relaxed),
            2,
            "fallback scan should still count the nested file"
        );
        assert_eq!(
            progress.fallback_count.load(Ordering::Relaxed),
            1,
            "fallback counter should record the Windows child open fallback"
        );
        assert_eq!(
            progress
                .access_denied_fallback_count
                .load(Ordering::Relaxed),
            0,
            "injected open failure should not be classified as access denied"
        );
        assert_eq!(
            progress.bulk_scan_fallback_count.load(Ordering::Relaxed),
            0,
            "child open fallback should not be classified as a bulk scan failure"
        );
    }

    #[test]
    fn cancelled_scan_returns_empty_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("file.bin"), vec![0u8; 100]).unwrap();
        fs::write(tmp.path().join("root.txt"), "data").unwrap();

        let progress = new_progress();
        // Cancel before scanning starts
        progress.cancelled.store(true, Ordering::Relaxed);
        let root = scan_directory(tmp.path(), progress.clone());

        // Cancelled scan should produce an empty root with no children
        assert!(root.children().is_empty());
        assert_eq!(root.size(), 0);
        assert_eq!(progress.file_count.load(Ordering::Relaxed), 0);
    }
}
