//! Scanned images → analysis → clean-up + OCR → searchable PDF with a smart name → output folder.
//!
//! The paper may be gone once it is scanned, so no step here may drop a page or
//! hide a failure: pages go to disk first (`store`), a page that can't be cleaned
//! up is kept as scanned, and every problem ends up in `Saved::issues`.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::config::Config;
use crate::enhance;
use crate::error::{Error, Result};
use crate::imaging::{self, Analysis, PageGeometry};
use crate::ocr::{self, OcrEngine, OcrPage};
use crate::pdf::{self, Metadata, PdfPage};
use crate::store::{Issue, IssueKind, Job, Store, write_durably};
use crate::time::{LocalTime, local_now};

pub struct ScannedImage {
    pub jpeg: Vec<u8>,
    pub dpi: f64,
    /// Back side of a sheet (candidate for blank removal).
    pub back: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Timings {
    pub analyze_ms: u64,
    /// Waiting for page clean-up and OCR after the last sheet arrived
    /// (pages are processed while scanning continues).
    pub pages_ms: u64,
    /// Summed over pages: decode, crop, clean-up and encode.
    pub prep_ms: u64,
    /// Summed over pages: text recognition.
    pub ocr_ms: u64,
    /// Slowest single page's text recognition.
    pub ocr_max_ms: u64,
    pub title_ms: u64,
    pub write_ms: u64,
    /// From the first sheet to the saved PDF.
    pub total_ms: u64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Saved {
    pub path: PathBuf,
    pub title: String,
    pub pages: usize,
    pub removed_blank: usize,
    /// Everything that went wrong; empty when the document is complete.
    pub issues: Vec<Issue>,
    /// The PDF this one took the place of, when reprocessing.
    pub replaced: Option<PathBuf>,
    pub timings: Timings,
}

pub(crate) struct Processed {
    pub jpeg: Vec<u8>,
    pub geometry: PageGeometry,
    pub ocr: OcrPage,
    pub blank: bool,
    pub back: bool,
    pub prep_ms: u64,
    pub ocr_ms: u64,
    /// Why the page is as scanned instead of cleaned up.
    pub problem: Option<String>,
}

/// Runs the current thread at user-initiated priority (macOS), so a scan the
/// user is waiting on isn't treated as background work.
pub fn prioritize_current_thread() {
    #[cfg(target_os = "macos")]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0);
    }
}

type Slot = (usize, Processed);

/// A scan in progress. Sheets are stored, analyzed and their pages cleaned up and
/// recognized as they arrive, while the scanner feeds the next sheet;
/// `finish` then names the document and writes the PDF.
pub struct Batch {
    cfg: std::sync::Arc<Config>,
    jobs: Option<std::sync::mpsc::Sender<(usize, ScannedImage, Analysis)>>,
    results: std::sync::mpsc::Receiver<Slot>,
    workers: Vec<std::thread::JoinHandle<()>>,
    images: usize,
    analyze_ms: u64,
    started: Instant,
    /// Where to keep the pages; the folder is made with the first sheet.
    store: Option<Store>,
    job: Option<Job>,
    issues: Vec<Issue>,
    created: LocalTime,
}

/// Why a batch produced no PDF.
#[derive(Debug)]
pub struct Failure {
    pub error: Error,
    /// Folder holding every scanned page, if they are safe on disk.
    pub originals: Option<PathBuf>,
}

impl Batch {
    /// With a `store`, every sheet is written to disk before it is processed.
    pub fn new(cfg: Config, engine: std::sync::Arc<dyn OcrEngine>, store: Option<Store>) -> Batch {
        let cfg = std::sync::Arc::new(cfg);
        let (job_tx, job_rx) = std::sync::mpsc::channel::<(usize, ScannedImage, Analysis)>();
        let job_rx = std::sync::Arc::new(std::sync::Mutex::new(job_rx));
        let (res_tx, results) = std::sync::mpsc::channel::<Slot>();
        let n = std::env::var("FEATHER_OCR_THREADS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2usize)
            .max(1);
        let workers = (0..n)
            .map(|_| {
                let (job_rx, res_tx, cfg, engine) =
                    (job_rx.clone(), res_tx.clone(), cfg.clone(), engine.clone());
                std::thread::spawn(move || {
                    prioritize_current_thread();
                    loop {
                        let job = job_rx.lock().unwrap().recv();
                        let Ok((i, img, analysis)) = job else { break };
                        let page = process_page(img, &analysis, &cfg, engine.as_ref());
                        if res_tx.send((i, page)).is_err() {
                            break;
                        }
                    }
                })
            })
            .collect();
        Batch {
            cfg,
            jobs: Some(job_tx),
            results,
            workers,
            images: 0,
            analyze_ms: 0,
            started: Instant::now(),
            store,
            job: None,
            issues: Vec::new(),
            created: local_now(),
        }
    }

    /// Stores and queues one sheet; the heavy work runs on the workers.
    pub fn add_sheet(&mut self, front: ScannedImage, back: Option<ScannedImage>) {
        if let Some(store) = &self.store {
            let kept = match &mut self.job {
                Some(_) => Ok(()),
                None => store.create().map(|j| self.job = Some(j)),
            }
            .and_then(|()| {
                let job = self.job.as_mut().expect("created above");
                job.add_sheet(&front.jpeg, back.as_ref().map(|b| &b.jpeg[..]), front.dpi)
            });
            if let Err(e) = kept {
                // Don't leave a folder that looks complete but misses this sheet.
                self.store = None;
                if let Some(mut job) = self.job.take() {
                    job.manifest.scan_error = Some("some pages were not stored".into());
                    let _ = job.save();
                }
                self.issues.push(Issue::new(
                    IssueKind::Backup,
                    format!("The original pages couldn't be kept on this Mac: {e}"),
                ));
            }
        }
        self.queue_sheet(front, back);
    }

    fn queue_sheet(&mut self, front: ScannedImage, back: Option<ScannedImage>) {
        let t = Instant::now();
        let mut sides = vec![front];
        sides.extend(back);
        let mut analyses: Vec<Analysis> = sides.iter().map(analyze).collect();
        // Front and back are the same sheet: if edges were found on only one side, reuse them.
        if let [a, b] = analyses.as_mut_slice()
            && (a.geometry.img_w, a.geometry.img_h) == (b.geometry.img_w, b.geometry.img_h)
        {
            if a.geometry.detected && !b.geometry.detected {
                b.geometry = a.geometry.mirrored();
            } else if b.geometry.detected && !a.geometry.detected {
                a.geometry = b.geometry.mirrored();
            }
        }
        self.analyze_ms += t.elapsed().as_millis() as u64;
        for (img, analysis) in sides.into_iter().zip(analyses) {
            if let Some(tx) = &self.jobs {
                let _ = tx.send((self.images, img, analysis));
            }
            self.images += 1;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.images == 0
    }

    /// Notes that the scan stopped before the feeder was empty.
    pub fn scan_stopped(&mut self, why: String) {
        if let Some(job) = &mut self.job {
            job.manifest.scan_error = Some(why.clone());
        }
        self.issues.push(Issue::new(IssueKind::Scan, why));
    }

    /// Runs a stored scan again from its original pages.
    pub(crate) fn resume(
        mut job: Job,
        cfg: Config,
        engine: std::sync::Arc<dyn OcrEngine>,
    ) -> Result<Batch> {
        let mut batch = Batch::new(cfg, engine, None);
        batch.created = job.manifest.created;
        if !job.manifest.complete {
            // Recorded, so the warning survives another interruption.
            job.manifest.scan_error.get_or_insert(
                "Feather Scan quit during this scan; check that every page is here".into(),
            );
        }
        if let Some(why) = &job.manifest.scan_error {
            batch.issues.push(Issue::new(IssueKind::Scan, why.clone()));
        }
        for sheet in &job.manifest.sheets {
            let image = |name: &String, back| {
                Ok::<_, Error>(ScannedImage {
                    jpeg: job.read_page(name)?,
                    dpi: sheet.dpi,
                    back,
                })
            };
            let back = sheet.back.as_ref().map(|b| image(b, true)).transpose()?;
            batch.queue_sheet(image(&sheet.front, false)?, back);
        }
        batch.job = Some(job);
        Ok(batch)
    }

    /// Waits for the remaining pages, names the document and writes the PDF.
    /// With `existing`, the new PDF takes that file's place.
    pub(crate) fn finish_replacing(
        mut self,
        existing: Option<Existing>,
    ) -> std::result::Result<Saved, Failure> {
        prioritize_current_thread();
        if let Some(job) = &mut self.job
            && existing.is_none()
            && job.manifest.saved_path.is_none()
        {
            job.manifest.complete |= job.manifest.attempts == 0;
            job.manifest.attempts += 1;
            if let Err(e) = job.save() {
                self.issues.push(Issue::new(
                    IssueKind::Backup,
                    format!("The scan's record couldn't be updated: {e}"),
                ));
            }
        }
        let result = self.write(existing);
        let originals = self.job.as_ref().map(|j| j.dir.clone());
        match result {
            Ok(mut saved) => {
                saved.timings.total_ms = self.started.elapsed().as_millis() as u64;
                if let Some(job) = &mut self.job
                    && let Err(e) = job.finish(
                        Some((saved.path.clone(), saved.title.clone())),
                        saved.issues.clone(),
                    )
                {
                    saved.issues.push(Issue::new(
                        IssueKind::Backup,
                        format!("The scan's record couldn't be updated: {e}"),
                    ));
                }
                Ok(saved)
            }
            Err(error) => {
                if let Some(job) = &mut self.job {
                    let mut issues = std::mem::take(&mut self.issues);
                    issues.push(Issue::new(IssueKind::Save, error.to_string()));
                    // If this can't be recorded either, the folder still counts as unfinished.
                    let _ = job.finish(None, issues);
                }
                Err(Failure { error, originals })
            }
        }
    }

    pub fn finish(self) -> std::result::Result<Saved, Failure> {
        self.finish_replacing(None)
    }

    fn write(&mut self, existing: Option<Existing>) -> Result<Saved> {
        let finishing = Instant::now();
        let mut timings = Timings {
            analyze_ms: self.analyze_ms,
            ..Default::default()
        };
        drop(self.jobs.take());
        let mut slots: Vec<Option<Processed>> = (0..self.images).map(|_| None).collect();
        for (i, p) in self.results.iter().take(self.images) {
            slots[i] = Some(p);
        }
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
        let pages = slots
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Error::Protocol("a page was not processed".into()))?;
        // Time spent waiting for pages after the last sheet arrived.
        timings.pages_ms = finishing.elapsed().as_millis() as u64;
        write_document(
            pages,
            &self.cfg,
            self.created,
            existing,
            self.issues.clone(),
            timings,
        )
    }
}

/// Processes already-scanned images (fronts and backs in order) in one go.
pub fn process(
    images: Vec<ScannedImage>,
    cfg: &Config,
    engine: std::sync::Arc<dyn OcrEngine>,
    store: Option<Store>,
) -> std::result::Result<Saved, Failure> {
    let mut batch = Batch::new(cfg.clone(), engine, store);
    let mut it = images.into_iter().peekable();
    while let Some(front) = it.next() {
        let back = if it.peek().is_some_and(|n| n.back) {
            it.next()
        } else {
            None
        };
        batch.add_sheet(front, back);
    }
    batch.finish()
}

/// A PDF that reprocessing should replace.
#[derive(Debug, Clone)]
pub(crate) struct Existing {
    pub path: PathBuf,
    /// The file still has the name we gave it, so we may give it a better one.
    pub ours_to_name: bool,
    pub has_text: bool,
}

/// "page 2" or "pages 2, 3", 1-based.
fn page_list(pages: &[usize]) -> String {
    let nums: Vec<String> = pages.iter().map(|p| (p + 1).to_string()).collect();
    format!(
        "page{} {}",
        if pages.len() == 1 { "" } else { "s" },
        nums.join(", ")
    )
}

pub(crate) fn write_document(
    mut pages: Vec<Processed>,
    cfg: &Config,
    created: LocalTime,
    existing: Option<Existing>,
    mut issues: Vec<Issue>,
    mut timings: Timings,
) -> Result<Saved> {
    timings.prep_ms = pages.iter().map(|p| p.prep_ms).sum();
    timings.ocr_ms = pages.iter().map(|p| p.ocr_ms).sum();
    timings.ocr_max_ms = pages.iter().map(|p| p.ocr_ms).max().unwrap_or(0);

    let before = pages.len();
    if cfg.remove_blank_pages && pages.iter().any(|p| !p.blank) {
        pages.retain(|p| {
            let failed = p.problem.is_some() || p.ocr.error.is_some();
            !(p.blank && p.back && !failed && p.ocr.text().trim().len() < 8)
        });
    }
    let removed = before - pages.len();

    // Page numbers as in the PDF. One message per kind, with the first reason.
    let mut report = |kind, what: &str, why: &dyn Fn(&Processed) -> Option<String>| {
        let failed: Vec<(usize, String)> = pages
            .iter()
            .enumerate()
            .filter_map(|(i, p)| why(p).map(|w| (i, w)))
            .collect();
        if let Some((_, reason)) = failed.first() {
            let numbers: Vec<usize> = failed.iter().map(|(i, _)| *i).collect();
            issues.push(Issue::new(
                kind,
                format!("{what} on {}: {reason}", page_list(&numbers)),
            ));
        }
        !failed.is_empty()
    };
    report(IssueKind::Page, "Kept the page as scanned", &|p| {
        p.problem.clone()
    });
    let ocr_failed = report(IssueKind::Ocr, "Text recognition failed", &|p| {
        p.ocr.error.clone()
    });
    if let Some(old) = &existing {
        let lost_text = old.has_text && !pages.iter().any(|p| p.ocr.has_text());
        if ocr_failed || lost_text {
            let why = issues
                .iter()
                .find(|i| i.kind == IssueKind::Ocr)
                .map_or("no text was found this time", |i| &i.message);
            return Err(Error::Store(format!("The PDF was left as it was. {why}")));
        }
    }

    // Name it.
    let t = Instant::now();
    let text: String = pages
        .iter()
        .map(|p| p.ocr.text())
        .collect::<Vec<_>>()
        .join("\n\n");
    let current = existing.as_ref().map(|e| {
        e.path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });
    let may_name = existing.as_ref().is_none_or(|e| e.ours_to_name);
    let fallback = current
        .clone()
        .unwrap_or_else(|| format!("{} Scan", created.stamp()));
    let title = if !(may_name && cfg.llm.should_request()) {
        fallback
    } else if text.trim().is_empty() && ocr_failed {
        issues.push(Issue::new(
            IssueKind::Title,
            "No smart title, because no text could be recognized",
        ));
        fallback
    } else {
        match crate::title::generate(&cfg.llm, &text, &created.date()) {
            Ok(t) => t,
            Err(e) => {
                issues.push(Issue::new(IssueKind::Title, e.to_string()));
                fallback
            }
        }
    };
    timings.title_ms = t.elapsed().as_millis() as u64;

    // Write it.
    let t = Instant::now();
    let pdf_pages: Vec<PdfPage> = pages
        .into_iter()
        .map(|p| PdfPage {
            jpeg: p.jpeg,
            geometry: p.geometry,
            ocr: p.ocr,
        })
        .collect();
    let bytes = pdf::write_pdf(
        &pdf_pages,
        &Metadata {
            title: Some(title.clone()),
            created: created.pdf_date(),
        },
    );
    let intact = pdf::read_pdf(&bytes).is_some_and(|r| {
        r.pages.len() == pdf_pages.len()
            && r.pages
                .iter()
                .zip(&pdf_pages)
                .all(|(a, b)| a.jpeg == b.jpeg)
    });
    if !intact {
        return Err(Error::Store("the new PDF didn't pass its check".into()));
    }
    let path = match &existing {
        Some(old) if current.as_deref() == Some(&title) => {
            write_durably(&old.path, &bytes)?;
            old.path.clone()
        }
        Some(old) => {
            let dir = old.path.parent().unwrap_or(Path::new("."));
            let path = save_new(dir, &title, &bytes)?;
            // The new file holds the same pages, so the old name can go.
            if let Err(e) = std::fs::remove_file(&old.path) {
                issues.push(Issue::new(
                    IssueKind::Save,
                    format!("The old copy couldn't be removed: {e}"),
                ));
            }
            path
        }
        None => {
            std::fs::create_dir_all(&cfg.output_dir)?;
            save_new(&cfg.output_dir, &title, &bytes)?
        }
    };
    timings.write_ms = t.elapsed().as_millis() as u64;
    Ok(Saved {
        path,
        title,
        pages: pdf_pages.len(),
        removed_blank: removed,
        issues,
        replaced: existing.map(|e| e.path),
        timings,
    })
}

/// Page analysis that always gives an answer: on failure, the whole frame.
fn analyze(img: &ScannedImage) -> Analysis {
    catch_unwind(|| imaging::analyze(&img.jpeg, img.dpi))
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| {
            let (w, h) = pdf::jpeg_info(&img.jpeg)
                .map_or((2550.0, 3300.0), |i| (i.width as f64, i.height as f64));
            Analysis {
                geometry: PageGeometry::full(w, h, img.dpi),
                blank: false,
                ink: 1.0,
            }
        })
}

/// Cleans up and recognizes a page. If that fails, the page is kept as scanned.
fn process_page(
    img: ScannedImage,
    analysis: &Analysis,
    cfg: &Config,
    engine: &dyn OcrEngine,
) -> Processed {
    let attempt = catch_unwind(AssertUnwindSafe(|| {
        process_one(&img, analysis, cfg, engine)
    }));
    let problem = match attempt {
        Ok(Ok(p)) => return p,
        Ok(Err(e)) => e.to_string(),
        Err(_) => "the page couldn't be processed".to_string(),
    };
    let t = Instant::now();
    let ocr = catch_unwind(AssertUnwindSafe(|| {
        ocr::recognize_page(engine, &img.jpeg, true)
    }))
    .unwrap_or_else(|_| OcrPage::failed("text recognition crashed"));
    Processed {
        geometry: analysis.geometry,
        jpeg: img.jpeg,
        ocr,
        blank: false,
        back: img.back,
        prep_ms: 0,
        ocr_ms: t.elapsed().as_millis() as u64,
        problem: Some(problem),
    }
}

fn process_one(
    img: &ScannedImage,
    analysis: &Analysis,
    cfg: &Config,
    engine: &dyn OcrEngine,
) -> Result<Processed> {
    let skip_ocr = analysis.blank && img.back;
    if !cfg.clean_pages {
        // Keep the scanner's JPEG untouched; crop and deskew happen in the PDF.
        let t = Instant::now();
        let ocr = if skip_ocr {
            OcrPage::default()
        } else {
            ocr::recognize_page(engine, &img.jpeg, !analysis.blank)
        };
        return Ok(Processed {
            jpeg: img.jpeg.clone(),
            geometry: analysis.geometry,
            ocr,
            blank: analysis.blank,
            back: img.back,
            problem: None,
            prep_ms: 0,
            ocr_ms: t.elapsed().as_millis() as u64,
        });
    }
    // Straighten and crop the pixels, clean them up, and OCR the result.
    let debug = std::env::var_os("FEATHER_DEBUG").is_some();
    let t = Instant::now();
    let src = enhance::decode(&img.jpeg)?;
    let t_decode = t.elapsed();
    let mut page = enhance::straighten_crop(&src, &analysis.geometry);
    drop(src);
    let t_crop = t.elapsed();
    enhance::clean(&mut page);
    let t_clean = t.elapsed();
    let dpi = img.dpi.round() as u16;
    let mut jpeg = enhance::encode(&page, dpi)?;
    let t_encode = t.elapsed();
    let mut ocr = if skip_ocr {
        OcrPage::default()
    } else {
        ocr::recognize_page(engine, &jpeg, !analysis.blank)
    };
    if debug {
        eprintln!(
            "page: decode {:?} crop {:?} clean {:?} encode {:?} ocr {:?} upside_down={}",
            t_decode,
            t_crop - t_decode,
            t_clean - t_crop,
            t_encode - t_clean,
            t.elapsed() - t_encode,
            ocr.upside_down
        );
    }
    if ocr.upside_down {
        enhance::rotate180(&mut page);
        jpeg = enhance::encode(&page, dpi)?;
        ocr.flip_180();
    }
    Ok(Processed {
        jpeg,
        geometry: PageGeometry::full(page.w as f64, page.h as f64, img.dpi),
        ocr,
        blank: analysis.blank,
        back: img.back,
        problem: None,
        prep_ms: t_encode.as_millis() as u64,
        ocr_ms: (t.elapsed() - t_encode).as_millis() as u64,
    })
}

/// Writes "title.pdf", or "title (2).pdf" and so on if that exists. The name is
/// claimed first, so two scans finishing together can't overwrite each other.
fn save_new(dir: &Path, title: &str, bytes: &[u8]) -> Result<PathBuf> {
    for i in 1.. {
        let path = dir.join(match i {
            1 => format!("{title}.pdf"),
            _ => format!("{title} ({i}).pdf"),
        });
        match std::fs::File::create_new(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
        if let Err(e) = write_durably(&path, bytes) {
            let _ = std::fs::remove_file(&path);
            return Err(e.into());
        }
        return Ok(path);
    }
    unreachable!()
}
