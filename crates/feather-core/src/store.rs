//! Scanned pages on disk. Every sheet is written here as it arrives, before any
//! processing, so a crash, a full output folder or a failed step can't lose it.
//!
//! One folder per scan: the scanner's JPEGs plus `job.json`. Folders whose
//! document has a problem stay until it is fixed or dismissed; the rest are
//! removed after `KEEP_DAYS`.

use std::fs::{self, File};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::time::{LocalTime, local_now};

/// How long originals are kept once their document is fine.
pub const KEEP_DAYS: u64 = 30;
/// Interrupted jobs restart on their own this many times (a page that crashes
/// the app must not do so forever).
const MAX_AUTO_ATTEMPTS: u32 = 3;
const MANIFEST: &str = "job.json";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    /// The scan stopped early: sheets may be missing.
    Scan,
    /// A page couldn't be cleaned up; its original image was used.
    Page,
    /// Text recognition failed.
    Ocr,
    Title,
    /// The pages couldn't be kept on disk before processing.
    Backup,
    /// No PDF was written.
    Save,
}

/// Something that went wrong with a document, in words for the user.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Issue {
    pub kind: IssueKind,
    pub message: String,
}

impl Issue {
    pub fn new(kind: IssueKind, message: impl Into<String>) -> Issue {
        Issue {
            kind,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredSheet {
    pub front: String,
    pub back: Option<String>,
    pub dpi: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub created: LocalTime,
    pub sheets: Vec<StoredSheet>,
    /// All sheets arrived; false if the app quit while scanning.
    pub complete: bool,
    #[serde(default)]
    pub scan_error: Option<String>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub saved_path: Option<PathBuf>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub issues: Vec<Issue>,
    /// The user has seen the issues.
    #[serde(default)]
    pub dismissed: bool,
    /// Unix seconds.
    #[serde(default)]
    pub finished_at: Option<u64>,
}

/// A document the user should look at.
#[derive(Debug, Clone, Serialize)]
pub struct Attention {
    pub id: String,
    pub title: String,
    /// The PDF, if one was saved.
    pub path: Option<PathBuf>,
    /// Folder with the original page images.
    pub originals: PathBuf,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

/// One scan's folder, locked while this value lives.
pub struct Job {
    pub dir: PathBuf,
    pub manifest: Manifest,
    _lock: File,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Takes an exclusive lock, or `None` if someone else holds it.
pub fn try_lock(path: &Path, create: bool) -> std::io::Result<Option<File>> {
    let f = File::options()
        .read(true)
        .write(create)
        .create(create)
        .truncate(false)
        .open(path)?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(f));
    }
    let e = std::io::Error::last_os_error();
    if e.kind() == std::io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(e)
    }
}

/// Writes a file so that it is either complete and on disk, or absent.
pub fn write_durably(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    let tmp = path.with_file_name(name);
    let written = (|| {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

impl Store {
    pub fn new(root: PathBuf) -> Store {
        Store { root }
    }

    pub fn default_location() -> Option<Store> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        Some(Store::new(
            home.join("Library/Application Support/Feather Scan/scans"),
        ))
    }

    /// Starts a new scan's folder.
    pub fn create(&self) -> Result<Job> {
        let mut private = fs::DirBuilder::new();
        private.mode(0o700);
        // Scans are private: other users on this Mac can't read the folder.
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&self.root)?;
        let created = local_now();
        for n in 1..1000 {
            let dir = self.root.join(match n {
                1 => created.stamp(),
                n => format!("{} ({n})", created.stamp()),
            });
            match private.create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
            let lock = try_lock(&dir.join("lock"), true)?
                .ok_or_else(|| Error::Store("a new scan folder is locked".into()))?;
            let job = Job {
                dir,
                manifest: Manifest {
                    created,
                    sheets: Vec::new(),
                    complete: false,
                    scan_error: None,
                    attempts: 0,
                    saved_path: None,
                    title: None,
                    issues: Vec::new(),
                    dismissed: false,
                    finished_at: None,
                },
                _lock: lock,
            };
            job.save()?;
            return Ok(job);
        }
        Err(Error::Store("too many scans at once".into()))
    }

    /// Opens a scan for processing. Fails if it is being processed already.
    pub fn open(&self, id: &str) -> Result<Job> {
        if id.is_empty() || id.starts_with('.') || id.contains('/') {
            return Err(Error::Store(format!("bad scan id {id:?}")));
        }
        let dir = self.root.join(id);
        let manifest = read_manifest(&dir)?;
        // Listing takes the lock for an instant, so try for a moment.
        let start = Instant::now();
        loop {
            if let Some(lock) = try_lock(&dir.join("lock"), true)? {
                return Ok(Job {
                    // It may have changed while we waited.
                    manifest: read_manifest(&dir).unwrap_or(manifest),
                    dir,
                    _lock: lock,
                });
            }
            if start.elapsed() > Duration::from_secs(1) {
                return Err(Error::Store("this scan is already being processed".into()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn ids(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        v.sort();
        v
    }

    /// Whether another job holds this folder.
    fn busy(&self, id: &str) -> bool {
        matches!(
            try_lock(&self.root.join(id).join("lock"), true),
            Ok(None) | Err(_)
        )
    }

    /// The scan a saved PDF came from.
    pub fn find_by_pdf(&self, pdf: &Path) -> Option<String> {
        self.ids().into_iter().rev().find(|id| {
            read_manifest(&self.root.join(id)).is_ok_and(|m| m.saved_path.as_deref() == Some(pdf))
        })
    }

    /// Scans with problems that nobody has dismissed, newest first.
    pub fn attention(&self) -> Vec<Attention> {
        let mut out = Vec::new();
        for id in self.ids().into_iter().rev() {
            if self.busy(&id) {
                continue;
            }
            let dir = self.root.join(&id);
            let (title, path, issues) = match read_manifest(&dir) {
                Ok(m) if m.dismissed => continue,
                Ok(m) => {
                    let mut issues = m.issues;
                    if m.saved_path.is_none() && issues.is_empty() {
                        issues.push(Issue::new(
                            IssueKind::Save,
                            "Processing was interrupted before a PDF was saved",
                        ));
                    }
                    (m.title.unwrap_or_else(|| id.clone()), m.saved_path, issues)
                }
                Err(e) => (
                    id.clone(),
                    None,
                    vec![Issue::new(
                        IssueKind::Save,
                        format!("The scan's record can't be read: {e}"),
                    )],
                ),
            };
            if !issues.is_empty() {
                out.push(Attention {
                    id,
                    title,
                    path,
                    originals: dir,
                    issues,
                });
            }
        }
        out
    }

    /// Scans cut off by a quit or crash that should be finished now.
    pub fn interrupted(&self) -> Vec<String> {
        self.ids()
            .into_iter()
            .filter(|id| {
                read_manifest(&self.root.join(id)).is_ok_and(|m| {
                    !m.sheets.is_empty()
                        && m.finished_at.is_none()
                        && !m.dismissed
                        && m.attempts < MAX_AUTO_ATTEMPTS
                }) && !self.busy(id)
            })
            .collect()
    }

    /// Stops listing a scan's problems. Its originals are kept another `KEEP_DAYS`.
    pub fn dismiss(&self, id: &str) -> Result<()> {
        let mut job = self.open(id)?;
        job.manifest.dismissed = true;
        job.manifest.finished_at = Some(now_secs());
        job.save()
    }

    /// Removes old scans whose document is fine (or dismissed). Anything
    /// unreadable, unsaved or with open problems stays.
    pub fn purge(&self) {
        let cutoff = now_secs().saturating_sub(KEEP_DAYS * 24 * 3600);
        for id in self.ids() {
            let Ok(job) = self.open(&id) else { continue };
            let m = &job.manifest;
            let settled = m.dismissed || (m.saved_path.is_some() && m.issues.is_empty());
            if settled && m.finished_at.is_some_and(|t| t < cutoff) {
                let _ = fs::remove_dir_all(&job.dir);
            }
        }
    }
}

fn read_manifest(dir: &Path) -> Result<Manifest> {
    let s = fs::read(dir.join(MANIFEST))?;
    serde_json::from_slice(&s).map_err(|e| Error::Store(e.to_string()))
}

impl Job {
    pub fn save(&self) -> Result<()> {
        let json =
            serde_json::to_vec_pretty(&self.manifest).map_err(|e| Error::Store(e.to_string()))?;
        Ok(write_durably(&self.dir.join(MANIFEST), &json)?)
    }

    /// Puts one sheet on disk.
    pub fn add_sheet(&mut self, front: &[u8], back: Option<&[u8]>, dpi: f64) -> Result<()> {
        let n = self.manifest.sheets.len() + 1;
        let sheet = StoredSheet {
            front: format!("{n:03}-front.jpg"),
            back: back.map(|_| format!("{n:03}-back.jpg")),
            dpi,
        };
        write_durably(&self.dir.join(&sheet.front), front)?;
        if let (Some(name), Some(data)) = (&sheet.back, back) {
            write_durably(&self.dir.join(name), data)?;
        }
        self.manifest.sheets.push(sheet);
        self.save()
    }

    pub fn read_page(&self, name: &str) -> Result<Vec<u8>> {
        fs::read(self.dir.join(name))
            .map_err(|e| Error::Store(format!("original page {name} can't be read: {e}")))
    }

    /// Records the outcome: the saved PDF, or why there is none.
    pub fn finish(&mut self, saved: Option<(PathBuf, String)>, issues: Vec<Issue>) -> Result<()> {
        if let Some((path, title)) = saved {
            self.manifest.saved_path = Some(path);
            self.manifest.title = Some(title);
        }
        // Pages the scanner never delivered stay missing however often the rest is
        // processed, so a review of that still holds. Any other problem is new.
        self.manifest.dismissed &= issues
            .iter()
            .all(|i| i.kind == IssueKind::Scan && self.manifest.issues.contains(i));
        self.manifest.issues = issues;
        self.manifest.finished_at = Some(now_secs());
        self.save()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("feather-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn interrupted_scan_is_found_and_locked_scans_are_left_alone() {
        let dir = temp_dir("store");
        let store = Store::new(dir.join("scans"));
        let mut job = store.create().unwrap();
        job.add_sheet(b"front", Some(b"back"), 300.0).unwrap();
        let id = job.dir.file_name().unwrap().to_str().unwrap().to_string();
        // Still being processed.
        assert!(store.interrupted().is_empty() && store.attention().is_empty());
        drop(job);
        assert_eq!(store.interrupted(), std::slice::from_ref(&id));
        assert_eq!(store.attention().len(), 1);
        let job = store.open(&id).unwrap();
        assert_eq!(job.read_page("001-back.jpg").unwrap(), b"back");
        drop(job);
        store.dismiss(&id).unwrap();
        assert!(store.interrupted().is_empty() && store.attention().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn purge_keeps_anything_unresolved() {
        let dir = temp_dir("purge");
        let store = Store::new(dir.join("scans"));
        let issue = || vec![Issue::new(IssueKind::Ocr, "x")];
        let saved = || Some((PathBuf::from("/a.pdf"), "a".to_string()));
        let mut ids = Vec::new();
        for (s, i) in [(saved(), vec![]), (saved(), issue()), (None, issue())] {
            let mut job = store.create().unwrap();
            job.add_sheet(b"x", None, 300.0).unwrap();
            job.finish(s, i).unwrap();
            job.manifest.finished_at = Some(1);
            job.save().unwrap();
            ids.push(job.dir.clone());
        }
        // Finished just now: too new to remove.
        let mut fresh = store.create().unwrap();
        fresh.finish(saved(), vec![]).unwrap();
        ids.push(fresh.dir.clone());
        drop(fresh);
        store.purge();
        let left: Vec<bool> = ids.iter().map(|d| d.exists()).collect();
        assert_eq!(left, [false, true, true, true]);
        let _ = fs::remove_dir_all(dir);
    }
}
