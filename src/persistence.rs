use std::cmp::Ordering as CmpOrdering;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::UNIX_EPOCH;

use crate::store::RequestProfile;

const MAX_SAFE_ID_LEN: usize = 200;
const MIN_LOAD_SCAN_LIMIT: usize = 200;
const MAX_PROFILE_FILE_BYTES: usize = 8 * 1024 * 1024;
const PERSIST_QUEUE_CAPACITY: usize = 256;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

enum PersistOp {
    Save {
        generation: u64,
        profile: Arc<RequestProfile>,
    },
    Clear {
        generation: u64,
        done: Option<mpsc::SyncSender<()>>,
    },
    #[cfg(test)]
    Flush(mpsc::SyncSender<()>),
}

struct PersistenceInner {
    dir: PathBuf,
    max_requests: usize,
    generation: Arc<AtomicU64>,
    worker_tx: Mutex<Option<mpsc::SyncSender<PersistOp>>>,
    worker_join: Mutex<Option<JoinHandle<()>>>,
    worker_failed: AtomicBool,
}

impl Drop for PersistenceInner {
    fn drop(&mut self) {
        // Drop the channel sender first so the worker drains queued operations and exits cleanly.
        drop(
            self.worker_tx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        if let Some(handle) = self
            .worker_join
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
    }
}

/// Best-effort, serialized background JSON disk persistence for completed [`RequestProfile`]
/// entries with generation-based race prevention and symlink-hardened filesystem I/O.
#[derive(Clone)]
pub(crate) struct DiskPersistence {
    inner: Arc<PersistenceInner>,
}

impl fmt::Debug for DiskPersistence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiskPersistence")
            .field("dir", &self.inner.dir)
            .field("max_requests", &self.inner.max_requests)
            .field("generation", &self.current_generation())
            .finish()
    }
}

impl DiskPersistence {
    /// Creates a new [`DiskPersistence`] handle targeting `dir` and retaining at most
    /// `max_requests` profiles on disk.
    pub(crate) fn new(dir: PathBuf, max_requests: usize) -> Self {
        Self {
            inner: Arc::new(PersistenceInner {
                dir,
                max_requests,
                generation: Arc::new(AtomicU64::new(0)),
                worker_tx: Mutex::new(None),
                worker_join: Mutex::new(None),
                worker_failed: AtomicBool::new(false),
            }),
        }
    }

    /// Returns the current clear/reset generation counter.
    pub(crate) fn current_generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// Increments the generation counter and returns the new generation.
    ///
    /// Any queued `Save` operations tagged with an older generation will be skipped by the
    /// background worker so stale profiles can never resurrect after a clear.
    pub(crate) fn bump_generation(&self) -> u64 {
        self.inner.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Enqueues an asynchronous profile write without blocking the caller.
    ///
    /// Drops gracefully with a debug log if the bounded background queue is full so request
    /// latency is never impacted by slow disks.
    pub(crate) fn enqueue_save(&self, generation: u64, profile: Arc<RequestProfile>) {
        if self.inner.max_requests == 0 || generation != self.current_generation() {
            return;
        }
        let Some(tx) = self.ensure_worker() else {
            return;
        };
        if let Err(err) = tx.try_send(PersistOp::Save {
            generation,
            profile,
        }) {
            tracing::debug!(
                dir = %self.inner.dir.display(),
                error = %err,
                "dropping toolbar persistence save because background queue is full or closed"
            );
        }
    }

    /// Submits a clear operation to the background worker and blocks until disk files have been
    /// removed.
    pub(crate) fn clear_blocking(&self, generation: u64) {
        let Some(tx) = self.ensure_worker() else {
            clear_sync(&self.inner.dir);
            return;
        };
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        if tx
            .send(PersistOp::Clear {
                generation,
                done: Some(done_tx),
            })
            .is_ok()
        {
            let _ = done_rx.recv();
        } else {
            clear_sync(&self.inner.dir);
        }
    }

    /// Clears persisted profile files asynchronously without blocking Tokio worker threads,
    /// resolving only after disk files have been removed.
    pub(crate) async fn clear_async(&self, generation: u64) {
        let persistence = self.clone();
        let _ = tokio::task::spawn_blocking(move || {
            persistence.clear_blocking(generation);
        })
        .await;
    }

    /// Waits for all previously enqueued background persistence operations to complete.
    #[cfg(test)]
    pub(crate) fn flush(&self) {
        let tx = self
            .inner
            .worker_tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(tx) = tx else {
            return;
        };
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        if tx.send(PersistOp::Flush(done_tx)).is_ok() {
            let _ = done_rx.recv();
        }
    }

    /// Enqueues a profile save at the current generation.
    #[cfg(test)]
    pub(crate) fn save_profile(&self, profile: &RequestProfile) {
        self.enqueue_save(self.current_generation(), Arc::new(profile.clone()));
    }

    /// Bumps the generation and clears persisted files synchronously through the worker queue.
    #[cfg(test)]
    pub(crate) fn clear(&self) {
        let generation = self.bump_generation();
        self.clear_blocking(generation);
    }

    /// Loads up to `max_requests` newest persisted profiles from disk, skipping symlinks,
    /// oversized files, malformed JSON, and profiles with unsafe IDs.
    pub(crate) fn load_profiles(&self) -> Vec<Arc<RequestProfile>> {
        if self.inner.max_requests == 0 || !verify_existing_dir_not_symlink(&self.inner.dir) {
            return Vec::new();
        }

        let mut candidates = collect_profile_candidates(&self.inner.dir);
        // Sort candidates newest-first BEFORE applying `read_limit` so newest profiles are
        // never dropped due to arbitrary `read_dir` filesystem order.
        candidates.sort_by(|(a, _), (b, _)| compare_file_sort_keys(b, a));

        let read_limit = self
            .inner
            .max_requests
            .saturating_mul(4)
            .max(MIN_LOAD_SCAN_LIMIT);
        let mut profiles = Vec::new();

        for (_, path) in candidates.into_iter().take(read_limit) {
            let Some(bytes) = read_bounded_profile_file(&path) else {
                continue;
            };

            match serde_json::from_slice::<RequestProfile>(&bytes) {
                Ok(profile) => {
                    if safe_filename(&profile.id).is_none() {
                        tracing::debug!(
                            path = %path.display(),
                            id = %profile.id,
                            "skipping persisted toolbar profile with unsafe id"
                        );
                        continue;
                    }
                    profiles.push(profile);
                }
                Err(err) => {
                    tracing::debug!(
                        path = %path.display(),
                        error = %err,
                        "skipping malformed persisted toolbar profile"
                    );
                }
            }
        }

        profiles.sort_by(|a, b| {
            b.timestamp_ms
                .cmp(&a.timestamp_ms)
                .then_with(|| compare_natural_ids(&b.id, &a.id))
        });
        profiles.truncate(self.inner.max_requests);

        profiles.into_iter().map(Arc::new).collect()
    }

    fn ensure_worker(&self) -> Option<mpsc::SyncSender<PersistOp>> {
        let mut guard = self
            .inner
            .worker_tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(ref tx) = *guard {
            return Some(tx.clone());
        }
        if self.inner.worker_failed.load(Ordering::Acquire) {
            return None;
        }

        let (tx, rx) = mpsc::sync_channel::<PersistOp>(PERSIST_QUEUE_CAPACITY);
        let dir = self.inner.dir.clone();
        let max_requests = self.inner.max_requests;
        let generation = Arc::clone(&self.inner.generation);

        match thread::Builder::new()
            .name("laravel-toolbar-persist".to_owned())
            .spawn(move || worker_loop(&dir, max_requests, &generation, &rx))
        {
            Ok(handle) => {
                *self
                    .inner
                    .worker_join
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(handle);
                *guard = Some(tx.clone());
                Some(tx)
            }
            Err(err) => {
                self.inner.worker_failed.store(true, Ordering::Release);
                tracing::debug!(
                    dir = %self.inner.dir.display(),
                    error = %err,
                    "failed to spawn toolbar persistence worker thread"
                );
                None
            }
        }
    }
}

fn worker_loop(
    dir: &Path,
    max_requests: usize,
    current_generation: &AtomicU64,
    rx: &mpsc::Receiver<PersistOp>,
) {
    let mut cleared_gen: u64 = 0;
    while let Ok(op) = rx.recv() {
        match op {
            PersistOp::Save {
                generation,
                profile,
            } => {
                let cur = current_generation.load(Ordering::Acquire);
                if generation != cur {
                    continue;
                }
                if cleared_gen < cur {
                    clear_sync(dir);
                    cleared_gen = cur;
                }
                save_profile_sync(dir, max_requests, &profile);
            }
            PersistOp::Clear { generation, done } => {
                let cur = current_generation.load(Ordering::Acquire);
                if cleared_gen < generation {
                    clear_sync(dir);
                    cleared_gen = cur;
                }
                if let Some(done_tx) = done {
                    let _ = done_tx.send(());
                }
            }
            #[cfg(test)]
            PersistOp::Flush(done_tx) => {
                let _ = done_tx.send(());
            }
        }
    }
}

fn collect_profile_candidates(dir: &Path) -> Vec<(FileSortKey, PathBuf)> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            tracing::debug!(
                dir = %dir.display(),
                error = %err,
                "failed to read toolbar persistence directory"
            );
            return Vec::new();
        }
    };

    let mut candidates = Vec::new();
    for entry_result in entries {
        let entry = match entry_result {
            Ok(entry) => entry,
            Err(err) => {
                tracing::debug!(
                    dir = %dir.display(),
                    error = %err,
                    "failed to read entry in toolbar persistence directory"
                );
                continue;
            }
        };

        let file_name = entry.file_name();
        if !is_toolbar_profile_name(&file_name) {
            continue;
        }

        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) => {
                tracing::debug!(
                    path = %path.display(),
                    error = %err,
                    "failed to inspect toolbar persistence entry"
                );
                continue;
            }
        };
        if !meta.file_type().is_file() {
            continue;
        }

        let sort_key = profile_file_sort_key(&file_name, &meta);
        candidates.push((sort_key, path));
    }
    candidates
}

#[cfg(unix)]
fn is_world_writable_sticky(meta: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o1002 == 0o1002
}

fn verify_existing_dir_not_symlink(dir: &Path) -> bool {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                tracing::debug!(
                    dir = %dir.display(),
                    "refusing to access symlinked toolbar persistence directory"
                );
                return false;
            }
            if !meta.file_type().is_dir() {
                tracing::debug!(
                    dir = %dir.display(),
                    "refusing to access non-directory toolbar persistence path"
                );
                return false;
            }
            #[cfg(unix)]
            if is_world_writable_sticky(&meta) {
                tracing::debug!(
                    dir = %dir.display(),
                    "refusing to access world-writable sticky directory for toolbar persistence"
                );
                return false;
            }
            true
        }
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(err) => {
            tracing::debug!(
                dir = %dir.display(),
                error = %err,
                "failed to inspect toolbar persistence directory"
            );
            false
        }
    }
}

fn ensure_safe_dir(dir: &Path) -> bool {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                tracing::debug!(
                    dir = %dir.display(),
                    "refusing to write to symlinked or non-directory toolbar persistence path"
                );
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if is_world_writable_sticky(&meta) {
                    tracing::debug!(
                        dir = %dir.display(),
                        "refusing to write to world-writable sticky directory for toolbar persistence"
                    );
                    return false;
                }
                let mode = meta.permissions().mode();
                if mode & 0o077 != 0
                    && let Err(err) = fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                    && mode & 0o022 != 0
                {
                    tracing::debug!(
                        dir = %dir.display(),
                        error = %err,
                        "refusing to write to group/world-writable toolbar persistence directory"
                    );
                    return false;
                }
            }
            return true;
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            tracing::debug!(
                dir = %dir.display(),
                error = %err,
                "failed to inspect toolbar persistence directory before create"
            );
            return false;
        }
    }

    if let Err(err) = create_dir_private(dir) {
        tracing::debug!(
            dir = %dir.display(),
            error = %err,
            "failed to create toolbar persistence directory"
        );
        return false;
    }

    verify_existing_dir_not_symlink(dir)
}

#[cfg(unix)]
fn create_dir_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_dir_private(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)
}

fn open_private_temp_file(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn read_bounded_profile_file(path: &Path) -> Option<Vec<u8>> {
    let symlink_meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) => {
            tracing::debug!(
                path = %path.display(),
                error = %err,
                "failed to lstat persisted toolbar profile"
            );
            return None;
        }
    };
    if !symlink_meta.file_type().is_file() {
        tracing::debug!(
            path = %path.display(),
            "skipping symlink or non-regular persisted toolbar profile"
        );
        return None;
    }

    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) => {
            tracing::debug!(
                path = %path.display(),
                error = %err,
                "failed to open persisted toolbar profile"
            );
            return None;
        }
    };

    let file_meta = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => {
            tracing::debug!(
                path = %path.display(),
                error = %err,
                "failed to stat persisted toolbar profile"
            );
            return None;
        }
    };

    if !file_meta.is_file() || file_meta.len() > MAX_PROFILE_FILE_BYTES as u64 {
        tracing::debug!(
            path = %path.display(),
            bytes = file_meta.len(),
            max_bytes = MAX_PROFILE_FILE_BYTES,
            "skipping oversized or non-regular persisted toolbar profile"
        );
        return None;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (symlink_meta.dev(), symlink_meta.ino()) != (file_meta.dev(), file_meta.ino()) {
            tracing::debug!(
                path = %path.display(),
                "skipping persisted toolbar profile whose inode changed between lstat and open"
            );
            return None;
        }
    }

    let mut bytes = Vec::new();
    let limit = (MAX_PROFILE_FILE_BYTES + 1) as u64;
    if let Err(err) = file.take(limit).read_to_end(&mut bytes) {
        tracing::debug!(
            path = %path.display(),
            error = %err,
            "failed to read persisted toolbar profile"
        );
        return None;
    }

    if bytes.len() > MAX_PROFILE_FILE_BYTES {
        tracing::debug!(
            path = %path.display(),
            max_bytes = MAX_PROFILE_FILE_BYTES,
            "skipping persisted toolbar profile that exceeded byte cap during read"
        );
        return None;
    }

    Some(bytes)
}

fn save_profile_sync(dir: &Path, max_requests: usize, profile: &RequestProfile) {
    if max_requests == 0 {
        return;
    }

    let Some(safe_id) = safe_filename(&profile.id) else {
        tracing::debug!(
            id = %profile.id,
            "refusing to persist toolbar profile with unsafe id"
        );
        return;
    };

    if !ensure_safe_dir(dir) {
        return;
    }

    let bytes = match serde_json::to_vec(profile) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::debug!(
                id = %profile.id,
                error = %err,
                "failed to serialize toolbar profile for persistence"
            );
            return;
        }
    };

    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let ts = profile.timestamp_ms;
    let tmp_path = dir.join(format!("{ts:016}-{safe_id}.{pid}.{seq}.json.tmp"));
    let final_path = dir.join(format!("{ts:016}-{safe_id}.json"));

    let mut file = match open_private_temp_file(&tmp_path) {
        Ok(file) => file,
        Err(err) => {
            tracing::debug!(
                path = %tmp_path.display(),
                error = %err,
                "failed to create temporary toolbar profile file"
            );
            return;
        }
    };

    if let Err(err) = file.write_all(&bytes) {
        tracing::debug!(
            path = %tmp_path.display(),
            error = %err,
            "failed to write temporary toolbar profile file"
        );
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return;
    }
    drop(file);

    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        tracing::debug!(
            from = %tmp_path.display(),
            to = %final_path.display(),
            error = %err,
            "failed to finalize persisted toolbar profile file"
        );
        let _ = fs::remove_file(&tmp_path);
        return;
    }

    prune_excess_files(dir, max_requests, &final_path);
}

fn clear_sync(dir: &Path) {
    if !verify_existing_dir_not_symlink(dir) {
        return;
    }

    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return,
        Err(err) => {
            tracing::debug!(
                dir = %dir.display(),
                error = %err,
                "failed to read toolbar persistence directory during clear"
            );
            return;
        }
    };

    for entry_result in entries {
        let entry = match entry_result {
            Ok(entry) => entry,
            Err(err) => {
                tracing::debug!(
                    dir = %dir.display(),
                    error = %err,
                    "failed to read entry during toolbar persistence clear"
                );
                continue;
            }
        };

        let file_name = entry.file_name();
        if !is_toolbar_profile_name(&file_name) && !is_toolbar_temp_name(&file_name) {
            continue;
        }

        let path = entry.path();
        if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file()) {
            continue;
        }

        if let Err(err) = fs::remove_file(&path)
            && err.kind() != ErrorKind::NotFound
        {
            tracing::debug!(
                path = %path.display(),
                error = %err,
                "failed to remove persisted toolbar profile file"
            );
        }
    }
}

fn prune_excess_files(dir: &Path, max_requests: usize, keep_path: &Path) {
    if !verify_existing_dir_not_symlink(dir) {
        return;
    }

    let mut files = collect_profile_candidates(dir);
    if files.len() <= max_requests {
        return;
    }

    files.sort_by(|(key_a, path_a), (key_b, path_b)| {
        compare_file_sort_keys(key_a, key_b)
            .then_with(|| (path_a.as_path() == keep_path).cmp(&(path_b.as_path() == keep_path)))
    });

    let excess = files.len() - max_requests;
    for (_, path) in files
        .into_iter()
        .filter(|(_, path)| path.as_path() != keep_path)
        .take(excess)
    {
        if let Err(err) = fs::remove_file(&path)
            && err.kind() != ErrorKind::NotFound
        {
            tracing::debug!(
                path = %path.display(),
                error = %err,
                "failed to prune old persisted toolbar profile"
            );
        }
    }
}

#[derive(Debug)]
struct FileSortKey {
    timestamp_ms: u64,
    id_part: String,
}

fn profile_file_sort_key(file_name: &OsStr, meta: &Metadata) -> FileSortKey {
    let stem = file_name
        .to_str()
        .and_then(|s| s.strip_suffix(".json"))
        .unwrap_or_default();

    if let Some((ts, id_part)) = split_timestamp_prefix(stem) {
        FileSortKey {
            timestamp_ms: ts,
            id_part: id_part.to_owned(),
        }
    } else {
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| u64::try_from(d.as_millis()).ok())
            .unwrap_or(0);
        FileSortKey {
            timestamp_ms: mtime_ms,
            id_part: stem.to_owned(),
        }
    }
}

fn split_timestamp_prefix(stem: &str) -> Option<(u64, &str)> {
    let (prefix, rest) = stem.split_once('-')?;
    if prefix.len() >= 16 && !rest.is_empty() && prefix.bytes().all(|b| b.is_ascii_digit()) {
        let ts = prefix.parse::<u64>().ok()?;
        Some((ts, rest))
    } else {
        None
    }
}

fn compare_file_sort_keys(a: &FileSortKey, b: &FileSortKey) -> CmpOrdering {
    a.timestamp_ms
        .cmp(&b.timestamp_ms)
        .then_with(|| compare_natural_ids(&a.id_part, &b.id_part))
}

fn split_trailing_number(s: &str) -> (&str, Option<u64>) {
    let digit_start = s
        .bytes()
        .rposition(|b| !b.is_ascii_digit())
        .map_or(0, |idx| idx + 1);
    if digit_start == s.len() {
        return (s, None);
    }
    let prefix = &s[..digit_start];
    let num = s[digit_start..].parse::<u64>().ok();
    (prefix, num)
}

fn compare_natural_ids(a: &str, b: &str) -> CmpOrdering {
    let (pa, na) = split_trailing_number(a);
    let (pb, nb) = split_trailing_number(b);
    match (pa == pb, na, nb) {
        (true, Some(x), Some(y)) => x.cmp(&y).then_with(|| a.cmp(b)),
        _ => a.cmp(b),
    }
}

fn safe_filename(id: &str) -> Option<&str> {
    if id.is_empty()
        || id.len() > MAX_SAFE_ID_LEN
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(id)
}

fn is_legacy_profile_stem(stem: &str) -> bool {
    let Some(rest) = stem.strip_prefix('r') else {
        return false;
    };
    let Some((hex_part, seq_part)) = rest.split_once('-') else {
        return false;
    };
    !hex_part.is_empty()
        && hex_part.bytes().all(|b| b.is_ascii_hexdigit())
        && !seq_part.is_empty()
        && seq_part.bytes().all(|b| b.is_ascii_digit())
}

fn is_toolbar_profile_stem(stem: &str) -> bool {
    split_timestamp_prefix(stem).is_some_and(|(_, id)| safe_filename(id).is_some())
        || is_legacy_profile_stem(stem)
}

fn is_toolbar_profile_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|s| s.strip_suffix(".json"))
        .is_some_and(is_toolbar_profile_stem)
}

fn is_toolbar_temp_name(name: &OsStr) -> bool {
    let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".json.tmp")) else {
        return false;
    };
    if is_toolbar_profile_stem(stem) {
        return true;
    }
    let Some((before_seq, seq)) = stem.rsplit_once('.') else {
        return false;
    };
    let Some((profile_stem, pid)) = before_seq.rsplit_once('.') else {
        return false;
    };
    !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && !seq.is_empty()
        && seq.bytes().all(|b| b.is_ascii_digit())
        && is_toolbar_profile_stem(profile_stem)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir()
                .join(format!("laravel-rs-toolbar-persist-{label}-{pid}-{seq}"));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test temp directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_profile(id: &str, timestamp_ms: u64) -> RequestProfile {
        serde_json::from_value(json!({
            "id": id,
            "timestamp_ms": timestamp_ms,
            "method": "GET",
            "path": "/dashboard",
            "query_string": "",
            "status": 200,
            "duration_ms": 12.5,
            "is_inertia": false,
            "inertia_component": null,
            "query_count": 0,
            "total_query_ms": 0.0,
            "collectors": [],
        }))
        .expect("valid request profile fixture")
    }

    #[test]
    fn safe_filename_validates_ids_and_rejects_traversal() {
        assert_eq!(safe_filename("r1a2b-42"), Some("r1a2b-42"));
        assert_eq!(safe_filename("req_123-ABC"), Some("req_123-ABC"));

        assert_eq!(safe_filename(""), None);
        assert_eq!(safe_filename("."), None);
        assert_eq!(safe_filename(".."), None);
        assert_eq!(safe_filename("../evil"), None);
        assert_eq!(safe_filename("/etc/passwd"), None);
        assert_eq!(safe_filename("nested/id"), None);
        assert_eq!(safe_filename("nested\\id"), None);
        assert_eq!(safe_filename("bad.json"), None);
        assert_eq!(safe_filename("has space"), None);
        assert_eq!(safe_filename(&"a".repeat(MAX_SAFE_ID_LEN + 1)), None);
    }

    #[test]
    fn load_profiles_returns_empty_when_dir_does_not_exist() {
        let tmp = TempDir::new("missing");
        let persistence = DiskPersistence::new(tmp.path().join("does-not-exist"), 10);
        assert!(persistence.load_profiles().is_empty());
    }

    #[test]
    fn save_and_load_profiles_sorts_newest_first() {
        let tmp = TempDir::new("roundtrip");
        let persistence = DiskPersistence::new(tmp.path().to_path_buf(), 10);

        persistence.save_profile(&make_profile("req-1", 1_000));
        persistence.save_profile(&make_profile("req-3", 3_000));
        persistence.save_profile(&make_profile("req-2a", 2_000));
        persistence.save_profile(&make_profile("req-2b", 2_000));
        persistence.flush();

        let loaded = persistence.load_profiles();
        let ids: Vec<&str> = loaded.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["req-3", "req-2b", "req-2a", "req-1"]);
        assert_eq!(loaded[0].summary.method, "GET");
        assert_eq!(loaded[0].summary.path, "/dashboard");
        assert_eq!(loaded[0].summary.status, 200);
    }

    #[test]
    fn save_profile_prunes_oldest_files_including_unpadded_numeric_ids() {
        let tmp = TempDir::new("prune-natural");
        let persistence = DiskPersistence::new(tmp.path().to_path_buf(), 2);

        // Identical timestamp_ms tests natural numeric ordering (`r1a2b-9` < `r1a2b-10`).
        persistence.save_profile(&make_profile("r1a2b-8", 5_000));
        persistence.save_profile(&make_profile("r1a2b-9", 5_000));
        persistence.save_profile(&make_profile("r1a2b-10", 5_000));
        persistence.save_profile(&make_profile("r1a2b-11", 5_000));
        persistence.flush();

        let json_files: Vec<_> = fs::read_dir(tmp.path())
            .expect("read temp dir")
            .filter_map(Result::ok)
            .filter(|e| is_toolbar_profile_name(&e.file_name()))
            .collect();
        assert_eq!(json_files.len(), 2);

        let loaded = persistence.load_profiles();
        let ids: Vec<&str> = loaded.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["r1a2b-11", "r1a2b-10"]);
    }

    #[test]
    fn legacy_unpadded_filenames_prune_and_load_deterministically() {
        let tmp = TempDir::new("legacy-natural");
        for id in ["r1a2b-8", "r1a2b-9", "r1a2b-10"] {
            let bytes = serde_json::to_vec(&make_profile(id, 5_000)).expect("serialize");
            fs::write(tmp.path().join(format!("{id}.json")), bytes).expect("write legacy file");
        }

        let persistence = DiskPersistence::new(tmp.path().to_path_buf(), 2);
        let loaded = persistence.load_profiles();
        let ids: Vec<&str> = loaded.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["r1a2b-10", "r1a2b-9"]);
    }

    #[test]
    fn generation_bump_prevents_stale_enqueued_saves_from_writing() {
        let tmp = TempDir::new("gen-race");
        let persistence = DiskPersistence::new(tmp.path().to_path_buf(), 10);

        let stale_gen = persistence.current_generation();
        let fresh_gen = persistence.bump_generation();
        assert_eq!(fresh_gen, stale_gen + 1);

        // Enqueue with stale generation must be skipped.
        persistence.enqueue_save(stale_gen, Arc::new(make_profile("stale-1", 1_000)));
        // Also test worker-side skip when generation changes after enqueue.
        let (tx, rx) = mpsc::sync_channel::<PersistOp>(4);
        let gen_atomic = Arc::new(AtomicU64::new(0));
        tx.send(PersistOp::Save {
            generation: 0,
            profile: Arc::new(make_profile("stale-in-queue", 1_500)),
        })
        .unwrap();
        gen_atomic.store(1, Ordering::Release);
        drop(tx);
        worker_loop(tmp.path(), 10, &gen_atomic, &rx);

        // Fresh generation writes cleanly.
        persistence.enqueue_save(fresh_gen, Arc::new(make_profile("fresh-1", 2_000)));
        persistence.flush();

        let loaded = persistence.load_profiles();
        let ids: Vec<&str> = loaded.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["fresh-1"]);
    }

    #[test]
    fn load_profiles_skips_corrupt_tmp_subdirectories_unsafe_ids_and_oversized_files() {
        let tmp = TempDir::new("corrupt");
        let persistence = DiskPersistence::new(tmp.path().to_path_buf(), 10);

        persistence.save_profile(&make_profile("req-valid", 5_000));
        persistence.flush();

        fs::write(
            tmp.path().join("0000000000004000-corrupt.json"),
            b"{not valid json",
        )
        .expect("write corrupt file");
        fs::write(
            tmp.path().join("0000000000009000-in-progress.1.1.json.tmp"),
            serde_json::to_vec(&make_profile("req-tmp", 9_000)).expect("serialize"),
        )
        .expect("write tmp file");
        fs::create_dir(tmp.path().join("0000000000007000-subdir.json")).expect("create subdir");
        fs::write(tmp.path().join("notes.txt"), b"unrelated").expect("write unrelated file");
        fs::write(
            tmp.path().join("0000000000008000-tampered.json"),
            serde_json::to_vec(&make_profile("../evil", 8_000)).expect("serialize"),
        )
        .expect("write tampered id file");

        // Oversized file (> MAX_PROFILE_FILE_BYTES) must be skipped cleanly.
        let oversized = vec![b' '; MAX_PROFILE_FILE_BYTES + 128];
        fs::write(tmp.path().join("9999999999999999-huge.json"), oversized)
            .expect("write oversized file");

        let loaded = persistence.load_profiles();
        let ids: Vec<&str> = loaded.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["req-valid"]);
    }

    #[test]
    fn save_profile_rejects_unsafe_ids_without_writing() {
        let tmp = TempDir::new("unsafe-id");
        let sub = tmp.path().join("profiles");
        let persistence = DiskPersistence::new(sub.clone(), 10);

        persistence.save_profile(&make_profile("../escape", 1_000));
        persistence.flush();
        assert!(!sub.exists());
        assert!(!tmp.path().join("escape.json").exists());
        assert!(persistence.load_profiles().is_empty());
    }

    #[test]
    fn clear_removes_profile_and_tmp_files_only() {
        let tmp = TempDir::new("clear");
        let persistence = DiskPersistence::new(tmp.path().to_path_buf(), 10);

        persistence.save_profile(&make_profile("req-1", 1_000));
        persistence.flush();
        fs::write(
            tmp.path().join("0000000000002000-req-2.123.1.json.tmp"),
            b"partial",
        )
        .expect("write tmp");
        fs::write(tmp.path().join("package.json"), br#"{"name":"app"}"#)
            .expect("write unrelated package.json");
        fs::write(tmp.path().join("keep.txt"), b"unrelated").expect("write unrelated");
        fs::create_dir(tmp.path().join("keep-dir")).expect("create subdir");

        persistence.clear();

        assert!(tmp.path().is_dir());
        let remaining_toolbar: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                is_toolbar_profile_name(&e.file_name()) || is_toolbar_temp_name(&e.file_name())
            })
            .collect();
        assert!(remaining_toolbar.is_empty());
        assert!(
            tmp.path().join("package.json").is_file(),
            "unrelated package.json must NOT be deleted by clear_sync"
        );
        assert!(tmp.path().join("keep.txt").is_file());
        assert!(tmp.path().join("keep-dir").is_dir());
        assert!(persistence.load_profiles().is_empty());
    }

    #[test]
    fn worker_clear_save_ordering_race_does_not_wipe_newer_generation() {
        let tmp = TempDir::new("clear-save-race");
        let gen_atomic = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::sync_channel::<PersistOp>(8);

        // 1. Gen 0 profile is written first.
        tx.send(PersistOp::Save {
            generation: 0,
            profile: Arc::new(make_profile("old-gen0", 1_000)),
        })
        .unwrap();

        // Simulate `clear()` bumping generation to 1, while a concurrent request finishes at
        // gen 1 and enqueues `Save { generation: 1 }` BEFORE `Clear { generation: 1 }` arrives.
        gen_atomic.store(1, Ordering::Release);
        tx.send(PersistOp::Save {
            generation: 1,
            profile: Arc::new(make_profile("new-gen1", 2_000)),
        })
        .unwrap();
        tx.send(PersistOp::Clear {
            generation: 1,
            done: None,
        })
        .unwrap();
        drop(tx);

        // Also place an already-persisted gen-0 file on disk to prove the lazy clear runs first.
        save_profile_sync(tmp.path(), 10, &make_profile("disk-gen0", 500));

        worker_loop(tmp.path(), 10, &gen_atomic, &rx);

        let persistence = DiskPersistence::new(tmp.path().to_path_buf(), 10);
        let loaded = persistence.load_profiles();
        let ids: Vec<&str> = loaded.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["new-gen1"]);
    }

    #[tokio::test]
    async fn clear_async_removes_files_without_blocking_runtime() {
        let tmp = TempDir::new("clear-async");
        let persistence = DiskPersistence::new(tmp.path().to_path_buf(), 10);

        persistence.save_profile(&make_profile("req-async-1", 1_000));
        persistence.flush();
        assert_eq!(persistence.load_profiles().len(), 1);

        let generation = persistence.bump_generation();
        persistence.clear_async(generation).await;
        assert!(persistence.load_profiles().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn unix_rejects_symlinks_and_enforces_private_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        // 1. Private permissions (0o700 dir, 0o600 file).
        let tmp_perm = TempDir::new("unix-perms");
        let private_dir = tmp_perm.path().join("profiles");
        let persistence = DiskPersistence::new(private_dir.clone(), 10);

        persistence.save_profile(&make_profile("perm-1", 1_000));
        persistence.flush();

        let dir_mode = fs::symlink_metadata(&private_dir)
            .expect("stat private dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        let profile_file = private_dir.join("0000000000001000-perm-1.json");
        let file_mode = fs::symlink_metadata(&profile_file)
            .expect("stat profile file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);

        // 2. Symlinked JSON file inside directory is skipped on load and NOT deleted on clear.
        let external = TempDir::new("unix-external");
        let secret_file = external.path().join("outside.json");
        fs::write(
            &secret_file,
            serde_json::to_vec(&make_profile("secret-1", 9_000)).unwrap(),
        )
        .unwrap();
        let symlink_in_dir = private_dir.join("9999999999999999-secret-1.json");
        symlink(&secret_file, &symlink_in_dir).expect("create file symlink");

        let loaded = persistence.load_profiles();
        let ids: Vec<&str> = loaded.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["perm-1"]);

        persistence.clear();
        assert!(secret_file.is_file(), "external target must stay intact");
        assert!(
            fs::symlink_metadata(&symlink_in_dir).is_ok(),
            "symlink entry itself should not be deleted as a regular file"
        );

        // 3. Symlinked persistence directory is refused for reads, writes, and clears.
        let symlink_dir = tmp_perm.path().join("dir-link");
        symlink(external.path(), &symlink_dir).expect("create dir symlink");
        let link_persistence = DiskPersistence::new(symlink_dir, 10);

        assert!(link_persistence.load_profiles().is_empty());
        link_persistence.save_profile(&make_profile("should-not-write", 2_000));
        link_persistence.flush();
        assert!(
            !external
                .path()
                .join("0000000000002000-should-not-write.json")
                .exists()
        );
        link_persistence.clear();
        assert!(
            secret_file.is_file(),
            "clear must refuse symlinked persistence directory"
        );
    }

    #[test]
    fn prune_excess_files_keeps_just_saved_profile_even_if_clock_stepped_backwards() {
        let tmp = TempDir::new("clock-backwards");
        let persistence = DiskPersistence::new(tmp.path().to_path_buf(), 1);

        persistence.save_profile(&make_profile("older-high-ts", 1_000_000));
        persistence.flush();
        persistence.save_profile(&make_profile("newer-low-ts", 999_990));
        persistence.flush();

        let loaded = persistence.load_profiles();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "newer-low-ts");
    }
}
