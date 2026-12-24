//! Text recognition in a fresh process.
//!
//! Vision can stop working inside a long-running app (its model fails to load
//! until the app restarts) while a new process on the same Mac is fine. So a
//! page that fails is tried again in a new copy of this executable, which reads
//! a JPEG on stdin and prints the result as JSON.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::ocr::{self, OcrPage};

const FLAG: &str = "--feather-ocr-helper";
/// Makes recognition in the main process fail, to test the helper.
pub const FAIL_ENV: &str = "FEATHER_OCR_FAIL";
/// The first recognition in a new process can take over 30 s while macOS
/// prepares the model.
const TIMEOUT: Duration = Duration::from_secs(180);

static AVAILABLE: AtomicBool = AtomicBool::new(false);

/// Call first in `main`. In a helper process this does the work and exits.
/// Otherwise it notes that this executable can act as a helper.
pub fn init() {
    if std::env::args().nth(1).as_deref() == Some(FLAG) {
        let mut jpeg = Vec::new();
        let page = match std::io::stdin().read_to_end(&mut jpeg) {
            Ok(_) => ocr::recognize_oriented(&*ocr::helper_engine(), &jpeg),
            Err(e) => OcrPage::failed(e.to_string()),
        };
        println!("\n{}", serde_json::to_string(&page).unwrap_or_default());
        std::process::exit(0);
    }
    AVAILABLE.store(true, Ordering::Relaxed);
}

/// Recognizes a page in a new process; `None` if this executable has no helper.
pub fn recognize(jpeg: &[u8]) -> Option<Result<OcrPage>> {
    AVAILABLE.load(Ordering::Relaxed).then(|| {
        let exe = std::env::current_exe()?;
        let mut cmd = Command::new(exe);
        cmd.arg(FLAG).env_remove(FAIL_ENV);
        run(cmd, jpeg, TIMEOUT)
    })
}

fn run(mut cmd: Command, jpeg: &[u8], timeout: Duration) -> Result<OcrPage> {
    let err = |m: String| Error::Ocr(format!("helper: {m}"));
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| err(e.to_string()))?;
    let mut stdin = child.stdin.take().expect("piped");
    let mut stdout = child.stdout.take().expect("piped");
    let (out, status) = std::thread::scope(|s| {
        // If the helper dies early the write fails; its exit status says why.
        s.spawn(move || stdin.write_all(jpeg));
        let reader = s.spawn(move || {
            let mut v = Vec::new();
            let _ = stdout.read_to_end(&mut v);
            v
        });
        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Ok(st),
                Ok(None) if start.elapsed() < timeout => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                r => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(match r {
                        Err(e) => err(e.to_string()),
                        _ => err(format!("no answer in {} s", timeout.as_secs())),
                    });
                }
            }
        };
        (reader.join().unwrap_or_default(), status)
    });
    let status = status?;
    if !status.success() {
        return Err(err(status.to_string()));
    }
    let text = String::from_utf8_lossy(&out);
    let last = text.trim_end().lines().last().unwrap_or_default();
    let page: OcrPage = serde_json::from_str(last).map_err(|e| err(e.to_string()))?;
    match page.error {
        Some(m) => Err(Error::Ocr(m)),
        None => Ok(page),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        c
    }

    #[test]
    fn reads_result_and_reports_failures() {
        // Larger than a pipe buffer, so both directions must run at once.
        let big = vec![0u8; 1 << 20];
        let ok = r#"cat >/dev/null; echo noise; echo '{"lines":[],"upside_down":true,"confidence":0.5,"error":null}'"#;
        let t = Duration::from_secs(20);
        assert!(run(sh(ok), &big, t).unwrap().upside_down);
        assert!(run(sh("exit 3"), &big, t).is_err());
        assert!(run(sh("echo nonsense"), &big, t).is_err());
        let start = Instant::now();
        let e = run(sh("exec sleep 30"), &big, Duration::from_millis(200)).unwrap_err();
        assert!(e.to_string().contains("no answer"));
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
