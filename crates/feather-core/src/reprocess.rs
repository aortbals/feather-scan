//! Runs text recognition and naming again for a document that already exists,
//! from its stored original pages or, without those, from the PDF itself.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::ocr::{self, OcrEngine};
use crate::pdf::{ReadPdf, read_pdf};
use crate::pipeline::{self, Batch, Existing, Processed, Saved, Timings};
use crate::store::{Store, try_lock};
use crate::time::LocalTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A folder in the store.
    Scan(String),
    Pdf(PathBuf),
}

impl Target {
    /// An absolute path is a PDF; anything else is a stored scan's ID.
    pub fn parse(s: &str) -> Target {
        if s.starts_with('/') {
            Target::Pdf(s.into())
        } else {
            Target::Scan(s.into())
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Target::Scan(id) => write!(f, "the scan from {id}"),
            Target::Pdf(p) => write!(f, "{}", p.file_name().unwrap_or_default().display()),
        }
    }
}

const NOT_OURS: &str = "it wasn't made by Feather Scan, or another app has changed it, \
                        and rewriting it could lose those changes";

/// Processes `target` again. An existing PDF is replaced only when the new one
/// is complete; on any error it is left as it was.
pub fn run(
    store: Option<Store>,
    target: &Target,
    cfg: Config,
    engine: Arc<dyn OcrEngine>,
) -> Result<Saved> {
    let id = match (target, &store) {
        (Target::Scan(id), _) => Some(id.clone()),
        (Target::Pdf(p), Some(s)) => s.find_by_pdf(p),
        (Target::Pdf(_), None) => None,
    };
    if let (Some(id), Some(store)) = (id, &store) {
        let job = store.open(&id)?;
        // If the PDF was moved, deleted or edited, leave it be and make a new one.
        // Asked for that PDF by name, though, say why it can't be done.
        let existing = match (&job.manifest.saved_path, target) {
            (Some(p), Target::Pdf(_)) => Some(open_pdf(p)?.1),
            (Some(p), Target::Scan(_)) => open_pdf(p).ok().map(|(_, e)| e),
            (None, _) => None,
        };
        return Batch::resume(job, cfg, engine)?
            .finish_replacing(existing)
            .map_err(|f| f.error);
    }
    match target {
        Target::Pdf(p) => from_pdf(p, &cfg, engine.as_ref()),
        Target::Scan(id) => Err(Error::Store(format!("no stored scan {id}"))),
    }
}

fn open_pdf(path: &Path) -> Result<(ReadPdf, Existing)> {
    let doc = read_pdf(&std::fs::read(path)?).ok_or_else(|| Error::Store(NOT_OURS.into()))?;
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let existing = Existing {
        path: path.to_path_buf(),
        ours_to_name: doc.title.as_deref().is_some_and(|t| is_name_for(&stem, t)),
        has_text: doc.pages.iter().any(|p| p.has_text),
    };
    Ok((doc, existing))
}

/// Whether a file name is the title, possibly with the " (2)" of a duplicate.
fn is_name_for(stem: &str, title: &str) -> bool {
    stem.strip_prefix(title).is_some_and(|rest| {
        rest.is_empty()
            || rest
                .strip_prefix(" (")
                .and_then(|r| r.strip_suffix(')'))
                .is_some_and(|n| n.parse::<u32>().is_ok())
    })
}

/// Keeps the page images exactly as they are in the PDF.
fn from_pdf(path: &Path, cfg: &Config, engine: &dyn OcrEngine) -> Result<Saved> {
    let start = Instant::now();
    let _lock = try_lock(path, false)?
        .ok_or_else(|| Error::Store("it is already being processed".into()))?;
    let (doc, existing) = open_pdf(path)?;
    let created = doc
        .created
        .as_deref()
        .and_then(LocalTime::from_pdf_date)
        .ok_or_else(|| Error::Store("its creation date can't be read".into()))?;
    let pages = doc
        .pages
        .into_iter()
        .map(|p| {
            let t = Instant::now();
            let mut ocr = ocr::recognize_page(engine, &p.jpeg, true);
            if !ocr.has_text() {
                // Nothing to tell which way is up; show it as before.
                ocr.upside_down = p.upside_down;
            }
            Processed {
                jpeg: p.jpeg,
                geometry: p.geometry,
                ocr,
                blank: false,
                back: false,
                prep_ms: 0,
                ocr_ms: t.elapsed().as_millis() as u64,
                problem: None,
            }
        })
        .collect();
    let mut saved = pipeline::write_document(
        pages,
        cfg,
        created,
        Some(existing),
        Vec::new(),
        Timings::default(),
    )?;
    saved.timings.total_ms = start.elapsed().as_millis() as u64;
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::enhance::{Rgb, encode};
    use crate::ocr::{OcrPage, Word};
    use crate::pipeline::ScannedImage;
    use crate::store::IssueKind;
    use crate::store::tests::temp_dir;

    /// Finds one word on every page, or fails while `broken`.
    struct Fake {
        broken: AtomicBool,
    }

    impl OcrEngine for Fake {
        fn recognize(&self, _: &[u8], _: bool) -> Result<OcrPage> {
            if self.broken.load(Ordering::Relaxed) {
                return Err(Error::Ocr("model failed to load".into()));
            }
            Ok(OcrPage {
                lines: vec![vec![Word {
                    text: "electricity".into(),
                    x: 0.1,
                    y: 0.1,
                    w: 0.3,
                    h: 0.05,
                }]],
                confidence: 1.0,
                ..Default::default()
            })
        }
    }

    struct Setup {
        dir: PathBuf,
        store: Store,
        cfg: Config,
        engine: Arc<Fake>,
    }

    impl Setup {
        fn new(name: &str) -> Setup {
            let dir = temp_dir(name);
            let mut cfg = Config {
                output_dir: dir.join("out"),
                ..Default::default()
            };
            cfg.llm.enabled = false;
            Setup {
                store: Store::new(dir.join("scans")),
                dir,
                cfg,
                engine: Arc::new(Fake {
                    broken: AtomicBool::new(false),
                }),
            }
        }

        fn batch(&self) -> Batch {
            Batch::new(
                self.cfg.clone(),
                self.engine.clone(),
                Some(self.store.clone()),
            )
        }

        fn broken(&self, b: bool) {
            self.engine.broken.store(b, Ordering::Relaxed);
        }

        fn run(&self, target: &Target) -> Result<Saved> {
            run(
                Some(self.store.clone()),
                target,
                self.cfg.clone(),
                self.engine.clone(),
            )
        }

        fn pdfs(&self) -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(&self.cfg.output_dir)
                .map(|d| {
                    d.map(|e| e.unwrap().file_name().into_string().unwrap())
                        .collect()
                })
                .unwrap_or_default();
            v.sort();
            v
        }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A page with some ink on it, so it isn't blank.
    fn sheet() -> ScannedImage {
        let (w, h) = (400, 520);
        let mut px = vec![255u8; w * h * 3];
        for y in (40..480).step_by(20) {
            px[(y * w + 40) * 3..(y * w + 360) * 3].fill(0);
        }
        ScannedImage {
            jpeg: encode(&Rgb { w, h, px }, 50).unwrap(),
            dpi: 50.0,
            back: false,
        }
    }

    fn kinds(s: &Saved) -> Vec<IssueKind> {
        s.issues.iter().map(|i| i.kind).collect()
    }

    /// A title service that gives one canned answer per request.
    fn title_service(answers: Vec<(u16, &'static str)>) -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for (status, body) in answers {
                let (mut s, _) = l.accept().unwrap();
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                // The client has sent everything once it goes quiet.
                let quiet = std::time::Duration::from_millis(300);
                s.set_read_timeout(Some(quiet)).unwrap();
                while let Ok(n @ 1..) = s.read(&mut buf) {
                    got.extend_from_slice(&buf[..n]);
                }
                assert!(got.starts_with(b"POST /v1/chat/completions"));
                let _ = write!(
                    s,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        url
    }

    const TITLE: &str = r#"{"choices":[{"message":{"content":"2026-12-01 - Power Bill"}}]}"#;
    const NO_CREDIT: &str =
        r#"{"error":{"message":"You exceeded your quota","code":"insufficient_quota"}}"#;

    #[test]
    fn ocr_failure_is_reported_then_fixed_from_originals() {
        let s = Setup::new("ocr-fix");
        s.broken(true);
        let mut b = s.batch();
        b.add_sheet(sheet(), None);
        b.add_sheet(sheet(), None);
        let saved = b.finish().unwrap();
        assert_eq!((saved.pages, kinds(&saved)), (2, vec![IssueKind::Ocr]));
        assert!(saved.issues[0].message.contains("pages 1, 2"));
        let item = s.store.attention().remove(0);
        assert_eq!(item.path.as_ref(), Some(&saved.path));

        // Still broken: the PDF must not change.
        let before = std::fs::read(&saved.path).unwrap();
        assert!(s.run(&Target::Pdf(saved.path.clone())).is_err());
        assert_eq!(std::fs::read(&saved.path).unwrap(), before);
        assert_eq!(s.store.attention().len(), 1, "still listed");

        s.broken(false);
        let again = s.run(&Target::Scan(item.id)).unwrap();
        assert!(again.issues.is_empty());
        assert_eq!(again.path, saved.path, "replaced in place");
        let pdf = read_pdf(&std::fs::read(&again.path).unwrap()).unwrap();
        assert!(pdf.pages.len() == 2 && pdf.pages.iter().all(|p| p.has_text));
        assert!(s.store.attention().is_empty());
        assert_eq!(s.pdfs().len(), 1);
    }

    #[test]
    fn unwritable_folder_keeps_the_pages() {
        let mut s = Setup::new("no-folder");
        let good = s.cfg.output_dir.clone();
        // A file where the folder should be.
        std::fs::write(s.dir.join("file"), b"").unwrap();
        s.cfg.output_dir = s.dir.join("file/out");
        let mut b = s.batch();
        b.add_sheet(sheet(), None);
        let f = b.finish().unwrap_err();
        assert!(f.originals.is_some());
        let item = s.store.attention().remove(0);
        assert_eq!(item.issues[0].kind, IssueKind::Save);
        s.cfg.output_dir = good;
        assert!(s.run(&Target::Scan(item.id)).unwrap().issues.is_empty());
        assert!(s.store.attention().is_empty() && s.pdfs().len() == 1);
    }

    #[test]
    fn a_damaged_page_is_kept_and_reported() {
        let s = Setup::new("damaged");
        let mut bad = sheet();
        bad.jpeg.truncate(300);
        let bytes = bad.jpeg.clone();
        let mut b = s.batch();
        b.add_sheet(sheet(), None);
        b.add_sheet(bad, None);
        b.scan_stopped("The scan stopped at sheet 2: paper jam".into());
        let saved = b.finish().unwrap();
        assert_eq!(saved.pages, 2);
        assert_eq!(kinds(&saved), [IssueKind::Scan, IssueKind::Page]);
        let pdf = read_pdf(&std::fs::read(&saved.path).unwrap()).unwrap();
        assert_eq!(pdf.pages[1].jpeg, bytes);
    }

    #[test]
    fn a_crash_mid_scan_is_recovered() {
        let s = Setup::new("crash");
        let mut b = s.batch();
        b.add_sheet(sheet(), None);
        drop(b); // The app quit before `finish`.
        let ids = s.store.interrupted();
        assert_eq!(ids.len(), 1);
        let saved = s.run(&Target::Scan(ids[0].clone())).unwrap();
        assert_eq!((saved.pages, kinds(&saved)), (1, vec![IssueKind::Scan]));
        assert!(s.store.interrupted().is_empty());
    }

    #[test]
    fn a_reviewed_incomplete_scan_stays_reviewed_unless_something_else_fails() {
        let s = Setup::new("reviewed");
        let mut b = s.batch();
        b.add_sheet(sheet(), None);
        b.scan_stopped("The scan stopped at sheet 2: paper jam".into());
        b.finish().unwrap();
        let target = Target::Scan(s.store.attention()[0].id.clone());

        // Processing again can't bring the pages back, so it stays listed.
        s.run(&target).unwrap();
        let items = s.store.attention();
        assert_eq!(items.len(), 1);

        s.store.dismiss(&items[0].id).unwrap();
        let saved = s.run(&target).unwrap();
        assert_eq!(kinds(&saved), [IssueKind::Scan]);
        assert!(s.store.attention().is_empty());

        // The PDF is left alone when recognition fails, but that is a new problem.
        s.broken(true);
        assert!(s.run(&target).is_err());
        let kinds: Vec<_> = s.store.attention()[0]
            .issues
            .iter()
            .map(|i| i.kind)
            .collect();
        assert_eq!(kinds, [IssueKind::Scan, IssueKind::Save]);
    }

    #[test]
    fn title_failure_is_reported_then_fixed() {
        let mut s = Setup::new("title");
        s.cfg.llm.enabled = true;
        s.cfg.llm.base_url = title_service(vec![(429, NO_CREDIT), (503, "{}"), (200, TITLE)]);
        let mut b = s.batch();
        b.add_sheet(sheet(), None);
        let saved = b.finish().unwrap();
        assert_eq!(kinds(&saved), [IssueKind::Title]);
        assert!(
            saved.issues[0].message.contains("quota"),
            "{:?}",
            saved.issues
        );
        // Gets a 503 first, and tries again by itself.
        let again = s.run(&Target::Pdf(saved.path.clone())).unwrap();
        assert!(again.issues.is_empty(), "{:?}", again.issues);
        assert_eq!(s.pdfs(), ["2026-12-01 - Power Bill.pdf"]);
        assert_eq!(again.replaced, Some(saved.path));
    }

    #[test]
    fn pdf_without_originals() {
        let mut s = Setup::new("pdf-only");
        s.broken(true);
        let saved = pipeline::process(vec![sheet()], &s.cfg, s.engine.clone(), None).unwrap();
        let image = |p: &Path| {
            let mut d = read_pdf(&std::fs::read(p).unwrap()).unwrap();
            (d.created.take(), d.pages.remove(0).jpeg)
        };
        let before = image(&saved.path);
        // The user picked this name, so it stays even with titles on.
        let named = saved.path.with_file_name("My bill.pdf");
        std::fs::rename(&saved.path, &named).unwrap();
        s.broken(false);
        s.cfg.llm.enabled = true;
        s.cfg.llm.base_url = "http://127.0.0.1:1/v1".into();
        let again = s.run(&Target::Pdf(named.clone())).unwrap();
        assert!(again.issues.is_empty() && again.path == named);
        assert_eq!(image(&named), before);

        // Edited elsewhere: refused, unchanged.
        let mut edited = std::fs::read(&named).unwrap();
        edited.extend_from_slice(b"%%EOF\n");
        std::fs::write(&named, &edited).unwrap();
        assert!(s.run(&Target::Pdf(named.clone())).is_err());
        assert_eq!(std::fs::read(&named).unwrap(), edited);
    }

    #[test]
    fn same_name_never_overwrites() {
        let s = Setup::new("same-name");
        let paths: Vec<PathBuf> = std::thread::scope(|t| {
            let hs: Vec<_> = (0..4)
                .map(|_| {
                    t.spawn(|| {
                        let cfg = s.cfg.clone();
                        pipeline::process(vec![sheet()], &cfg, s.engine.clone(), None)
                            .unwrap()
                            .path
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(s.pdfs().len(), 4, "{paths:?}");
    }
}
