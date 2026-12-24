//! Text recognition. On macOS this is Apple's Vision framework, called from Rust.

use crate::error::Result;

/// A recognized word. Box is normalized to the image as OCR saw it
/// (0..1, origin top-left, y down).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Word {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct OcrPage {
    pub lines: Vec<Vec<Word>>,
    /// The page was recognized rotated 180°.
    pub upside_down: bool,
    pub confidence: f64,
    /// Set when recognition failed, as opposed to finding no text.
    pub error: Option<String>,
}

impl OcrPage {
    pub fn failed(error: impl Into<String>) -> OcrPage {
        OcrPage {
            error: Some(error.into()),
            ..Default::default()
        }
    }

    pub fn has_text(&self) -> bool {
        self.lines.iter().any(|l| !l.is_empty())
    }

    pub fn text(&self) -> String {
        self.lines
            .iter()
            .map(|l| {
                l.iter()
                    .map(|w| w.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Boxes as seen on the image after rotating it 180°.
    pub fn flip_180(&mut self) {
        for line in &mut self.lines {
            for w in line.iter_mut() {
                w.x = 1.0 - w.x - w.w;
                w.y = 1.0 - w.y - w.h;
            }
        }
        self.upside_down = false;
    }

    fn score(&self) -> f64 {
        let chars: usize = self
            .lines
            .iter()
            .flatten()
            .map(|w| w.text.chars().count())
            .sum();
        chars as f64 * self.confidence
    }
}

pub trait OcrEngine: Send + Sync {
    /// Recognizes text in a JPEG. `upside_down` asks the engine to treat the image as rotated 180°.
    fn recognize(&self, jpeg: &[u8], upside_down: bool) -> Result<OcrPage>;

    /// Recognizes the page in a new process, where the engine has one.
    fn recognize_fresh(&self, _jpeg: &[u8]) -> Option<Result<OcrPage>> {
        None
    }
}

/// Recognizes a page, trying again in a new process if that failed, or if it
/// found nothing on a page that has ink. A failure ends up in `error`.
pub fn recognize_page(engine: &dyn OcrEngine, jpeg: &[u8], expect_text: bool) -> OcrPage {
    let page = recognize_oriented(engine, jpeg);
    if page.error.is_none() && (page.has_text() || !expect_text) {
        return page;
    }
    match engine.recognize_fresh(jpeg) {
        Some(Ok(p)) => p,
        Some(Err(e)) => OcrPage::failed(match page.error {
            Some(first) => format!("{first}; {e}"),
            None => format!("no text found, and checking again failed: {e}"),
        }),
        None => page,
    }
}

/// Runs OCR upright, and again upside down if the first pass found little.
pub fn recognize_oriented(engine: &dyn OcrEngine, jpeg: &[u8]) -> OcrPage {
    // One retry covers a request cancelled by the watchdog.
    let up = match engine
        .recognize(jpeg, false)
        .or_else(|_| engine.recognize(jpeg, false))
    {
        Ok(p) => p,
        Err(e) => return OcrPage::failed(e.to_string()),
    };
    if up.confidence >= 0.6 && up.score() > 40.0 {
        return up;
    }
    match engine.recognize(jpeg, true) {
        Ok(down) if down.score() > up.score() * 1.5 => down,
        // Nothing upright and no answer upside down: that isn't "no text".
        Err(e) if !up.has_text() => OcrPage::failed(e.to_string()),
        _ => up,
    }
}

/// Engine that finds nothing; used where no OCR is available.
pub struct NoOcr;

impl OcrEngine for NoOcr {
    fn recognize(&self, _: &[u8], _: bool) -> Result<OcrPage> {
        Ok(OcrPage::default())
    }
}

pub fn default_engine() -> std::sync::Arc<dyn OcrEngine> {
    #[cfg(target_os = "macos")]
    {
        std::sync::Arc::new(vision::VisionOcr {
            timeout: std::time::Duration::from_secs(20),
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::sync::Arc::new(NoOcr)
    }
}

/// The engine used inside the helper process: patient, as it starts cold.
pub(crate) fn helper_engine() -> std::sync::Arc<dyn OcrEngine> {
    #[cfg(target_os = "macos")]
    {
        std::sync::Arc::new(vision::VisionOcr {
            timeout: std::time::Duration::from_secs(80),
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::sync::Arc::new(NoOcr)
    }
}

#[cfg(target_os = "macos")]
mod vision {
    use objc2::AnyThread;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2_foundation::{NSArray, NSData, NSDictionary, NSRange, NSString};
    use objc2_image_io::CGImagePropertyOrientation;
    use objc2_vision::{
        VNImageRequestHandler, VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
    };

    use super::{OcrEngine, OcrPage, Word};
    use crate::error::{Error, Result};

    pub struct VisionOcr {
        pub timeout: std::time::Duration,
    }

    #[derive(Clone, Copy)]
    struct SendPtr(*mut VNRecognizeTextRequest);
    // Only used to call `cancel`, which Vision documents as callable from another thread.
    unsafe impl Send for SendPtr {}

    impl OcrEngine for VisionOcr {
        fn recognize(&self, jpeg: &[u8], upside_down: bool) -> Result<OcrPage> {
            if std::env::var_os(crate::helper::FAIL_ENV).is_some() {
                return Err(Error::Ocr("made to fail for testing".into()));
            }
            autoreleasepool(|_| recognize(jpeg, upside_down, self.timeout))
        }

        fn recognize_fresh(&self, jpeg: &[u8]) -> Option<Result<OcrPage>> {
            crate::helper::recognize(jpeg)
        }
    }

    fn recognize(jpeg: &[u8], upside_down: bool, limit: std::time::Duration) -> Result<OcrPage> {
        let data = NSData::with_bytes(jpeg);
        let orientation = if upside_down {
            CGImagePropertyOrientation::Down
        } else {
            CGImagePropertyOrientation::Up
        };
        let options = NSDictionary::new();
        let handler = unsafe {
            VNImageRequestHandler::initWithData_orientation_options(
                VNImageRequestHandler::alloc(),
                &data,
                orientation,
                &options,
            )
        };
        let request = VNRecognizeTextRequest::new();
        request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
        request.setUsesLanguageCorrection(true);
        request.setAutomaticallyDetectsLanguage(true);

        let as_request: Retained<VNRequest> =
            Retained::into_super(Retained::into_super(request.clone()));
        let requests: Retained<NSArray<VNRequest>> = NSArray::from_retained_slice(&[as_request]);
        // Watchdog: Vision can stall when the Neural Engine is busy with
        // system work; cancel a request that takes far too long.
        let done = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let req_ptr = SendPtr(Retained::as_ptr(&request) as *mut VNRecognizeTextRequest);
        let watchdog = {
            let done = done.clone();
            std::thread::spawn(move || {
                let (lock, cv) = &*done;
                let guard = lock.lock().unwrap();
                let (guard, timeout) = cv.wait_timeout_while(guard, limit, |d| !*d).unwrap();
                if timeout.timed_out() && !*guard {
                    let p = req_ptr;
                    // The request outlives this thread: we join it below before releasing it.
                    unsafe { (*p.0).cancel() };
                }
            })
        };
        let result = handler.performRequests_error(&requests);
        {
            let (lock, cv) = &*done;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let _ = watchdog.join();
        result.map_err(|e| Error::Ocr(e.localizedDescription().to_string()))?;

        let mut page = OcrPage {
            upside_down,
            ..Default::default()
        };
        let Some(results) = request.results() else {
            return Ok(page);
        };
        let (mut conf_sum, mut conf_n) = (0.0, 0usize);
        for obs in results.iter() {
            let cands = obs.topCandidates(1);
            let Some(cand) = cands.firstObject() else {
                continue;
            };
            let s: Retained<NSString> = cand.string();
            let text = s.to_string();
            conf_sum += cand.confidence() as f64;
            conf_n += 1;
            let mut line = Vec::new();
            // Word ranges in UTF-16 units, as NSString counts them.
            let utf16: Vec<u16> = text.encode_utf16().collect();
            let mut i = 0;
            while i < utf16.len() {
                if is_space(utf16[i]) {
                    i += 1;
                    continue;
                }
                let start = i;
                while i < utf16.len() && !is_space(utf16[i]) {
                    i += 1;
                }
                let word = String::from_utf16_lossy(&utf16[start..i]);
                let bbox =
                    match unsafe { cand.boundingBoxForRange_error(NSRange::new(start, i - start)) }
                    {
                        Ok(o) => unsafe { o.boundingBox() },
                        Err(_) => unsafe { obs.boundingBox() },
                    };
                line.push(Word {
                    text: word,
                    x: bbox.origin.x,
                    y: 1.0 - bbox.origin.y - bbox.size.height,
                    w: bbox.size.width,
                    h: bbox.size.height,
                });
            }
            if !line.is_empty() {
                page.lines.push(line);
            }
        }
        page.confidence = if conf_n > 0 {
            conf_sum / conf_n as f64
        } else {
            0.0
        };
        Ok(page)
    }

    fn is_space(c: u16) -> bool {
        c == 0x20 || c == 0x09 || c == 0x0a || c == 0x0d || c == 0xa0 || c == 0x3000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (result in this process, result in a new one)
    struct Fake(Option<OcrPage>, Option<OcrPage>);

    impl OcrEngine for Fake {
        fn recognize(&self, _: &[u8], _: bool) -> Result<OcrPage> {
            self.0
                .clone()
                .ok_or_else(|| crate::error::Error::Ocr("boom".into()))
        }
        fn recognize_fresh(&self, _: &[u8]) -> Option<Result<OcrPage>> {
            Some(
                self.1
                    .clone()
                    .ok_or_else(|| crate::error::Error::Ocr("fresh boom".into())),
            )
        }
    }

    fn page(text: &str) -> OcrPage {
        let w = |t: &str| Word {
            text: t.into(),
            x: 0.1,
            y: 0.1,
            w: 0.1,
            h: 0.02,
        };
        OcrPage {
            lines: vec![text.split_whitespace().map(w).collect()],
            confidence: 1.0,
            ..Default::default()
        }
    }

    #[test]
    fn retries_failures_and_empty_pages_in_a_new_process() {
        let run = |a, b, expect| recognize_page(&Fake(a, b), &[], expect);
        assert_eq!(run(None, Some(page("hi")), true).text(), "hi");
        let empty = || Some(OcrPage::default());
        assert_eq!(run(empty(), Some(page("hi")), true).text(), "hi");
        // Agreed: there is no text.
        assert!(run(empty(), empty(), true).error.is_none());
        // Blank page: no second try.
        assert!(run(empty(), None, false).error.is_none());
        let e = run(None, None, true).error.unwrap();
        assert!(e.contains("boom") && e.contains("fresh boom"));
        assert!(run(empty(), None, true).error.is_some());
    }
}
