//! Smart file names from an OpenAI-compatible service.

use std::time::Duration;

use serde_json::{Value, json};

use crate::config::LlmConfig;
use crate::error::{Error, Result};

const MAX_TEXT: usize = 12_000;

fn prompt(today: &str) -> String {
    format!(
        "generate a title for this PDF in the format 'YYYY-MM-DD - <descriptive title up to 80 characters>'. \
         Use exactly one date: the document's own date if it has one, otherwise today's date ({today}). \
         Do not use special characters like colons, slashes, commas, apostrophes, or other punctuation, as this is a filename. \
         Dashes and spaces are fine. Reply with the title only."
    )
}

const CHAT: &str = "chat/completions";

/// The URL of `path` (such as `models`) on the service at `base`.
fn endpoint(base: &str, path: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    // Some people paste the full chat address.
    if let Some(root) = base.strip_suffix(CHAT) {
        return format!("{root}{path}");
    }
    // Bare host like https://api.openai.com: assume the usual /v1 prefix.
    let has_path = base
        .split("://")
        .nth(1)
        .is_some_and(|rest| rest.contains('/'));
    if has_path {
        format!("{base}/{path}")
    } else {
        format!("{base}/v1/{path}")
    }
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .build(),
        )
        .http_status_as_error(false)
        .build()
        .into()
}

fn bearer(cfg: &LlmConfig) -> Option<String> {
    let key = cfg.api_key.as_deref()?.trim();
    (!key.is_empty()).then(|| format!("Bearer {key}"))
}

/// The models the service offers for naming scans, newest first.
pub fn models(cfg: &LlmConfig) -> Result<Vec<String>> {
    let mut req = agent(Duration::from_secs(20)).get(&endpoint(&cfg.base_url, "models"));
    if let Some(auth) = bearer(cfg) {
        req = req.header("Authorization", &auth);
    }
    let mut resp = req.call().map_err(|e| Error::Llm(e.to_string()))?;
    let status = resp.status().as_u16();
    let v: std::result::Result<Value, _> = resp.body_mut().read_json();
    if status >= 300 {
        let msg = v
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
            .unwrap_or_else(|| "request failed".into());
        return Err(Error::Llm(format!("HTTP {status}: {msg}")));
    }
    let v = v.map_err(|e| Error::Llm(e.to_string()))?;
    let list = v["data"]
        .as_array()
        .ok_or_else(|| Error::Llm("the service didn't return a list of models".into()))?;
    let models = list
        .iter()
        .filter_map(|m| {
            Some((
                m["created"].as_i64().unwrap_or(0),
                m["id"].as_str()?.to_string(),
            ))
        })
        .collect();
    Ok(pick_models(models, cfg.base_url.contains("api.openai.com")))
}

/// Sorts `(created, id)` pairs newest first. OpenAI lists everything it has, so
/// drop what can't answer a chat request, and dated copies of listed models.
fn pick_models(mut models: Vec<(i64, String)>, openai: bool) -> Vec<String> {
    const OTHER_USES: [&str; 14] = [
        "audio",
        "codex",
        "computer-use",
        "deep-research",
        "embedding",
        "image",
        "instruct",
        "live",
        "moderation",
        "-pro",
        "realtime",
        "search",
        "transcribe",
        "tts",
    ];
    models.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut ids: Vec<String> = models.into_iter().map(|(_, id)| id).collect();
    if openai {
        let all = ids.clone();
        ids.retain(|id| {
            let name = id.strip_prefix("ft:").unwrap_or(id);
            let chat = name.starts_with("gpt-")
                || name.starts_with("chatgpt-")
                || (name.starts_with('o') && name[1..].starts_with(|c: char| c.is_ascii_digit()));
            chat && !OTHER_USES.iter().any(|w| name.contains(w))
                && !undated(id).is_some_and(|base| all.iter().any(|m| m == base))
        });
    }
    ids.dedup();
    ids
}

/// `gpt-x` for `gpt-x-2026-01-31`.
fn undated(id: &str) -> Option<&str> {
    let (base, date) = id.split_at_checked(id.len().checked_sub(11)?)?;
    let date = date.strip_prefix('-')?;
    (date.len() == 10 && starts_with_date(date)).then_some(base)
}

/// Waits before trying again when the service is briefly unavailable.
const RETRY_AFTER: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];

/// Asks the model for a title, retrying brief outages. Returns a filename-safe
/// title (no extension).
pub fn generate(cfg: &LlmConfig, text: &str, today: &str) -> Result<String> {
    let start = std::time::Instant::now();
    let mut waits = RETRY_AFTER.iter();
    loop {
        match request(cfg, text, today) {
            Err((e, true)) if start.elapsed() < Duration::from_secs(60) => match waits.next() {
                Some(w) => std::thread::sleep(*w),
                None => return Err(e),
            },
            r => return r.map_err(|(e, _)| e),
        }
    }
}

/// One request. The flag on an error says whether trying again soon may help.
fn request(cfg: &LlmConfig, text: &str, today: &str) -> std::result::Result<String, (Error, bool)> {
    let text = text.trim();
    if text.is_empty() {
        return Err((Error::Llm("no text recognized".into()), false));
    }
    let mut cut = text.len().min(MAX_TEXT);
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let body = json!({
        "model": cfg.model,
        "messages": [
            {"role": "system", "content": prompt(today)},
            {"role": "user", "content": &text[..cut]},
        ],
    });
    let mut req = agent(Duration::from_secs(60)).post(&endpoint(&cfg.base_url, CHAT));
    if let Some(auth) = bearer(cfg) {
        req = req.header("Authorization", &auth);
    }
    let mut resp = req
        .send_json(&body)
        .map_err(|e| (Error::Llm(e.to_string()), true))?;
    let status = resp.status().as_u16();
    let busy = status == 429 || status >= 500;
    let v: Value = resp
        .body_mut()
        .read_json()
        .map_err(|e| (Error::Llm(format!("HTTP {status}: {e}")), busy))?;
    if status >= 300 {
        let msg = v["error"]["message"].as_str().unwrap_or("request failed");
        // Out of credit is also a 429, but waiting won't fix it.
        let no_credit = v["error"]["code"] == "insufficient_quota";
        return Err((
            Error::Llm(format!("HTTP {status}: {msg}")),
            busy && !no_credit,
        ));
    }
    let raw = v["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default();
    let title = sanitize(raw, today);
    if title.len() < 12 {
        return Err((Error::Llm(format!("unusable title {raw:?}")), false));
    }
    Ok(title)
}

/// Makes a model reply safe as a file name and makes sure it starts with a date.
pub fn sanitize(raw: &str, today: &str) -> String {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let line = line.trim_matches(|c| c == '"' || c == '\'' || c == '`' || c == '*');
    let line = line.strip_suffix(".pdf").unwrap_or(line);
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        let c = match c {
            '/' | '\\' | ':' | '|' => '-',
            ',' | '\'' | '"' | '?' | '*' | '<' | '>' | ';' | '!' | '`' | '’' | '‘' | '“' | '”' =>
            {
                continue;
            }
            c if c.is_control() => ' ',
            c => c,
        };
        if c == ' ' && out.ends_with(' ') {
            continue;
        }
        out.push(c);
    }
    let mut out = out.trim().trim_matches('.').trim().to_string();
    if !starts_with_date(&out) {
        out = format!("{today} - {out}");
    }
    // Always "YYYY-MM-DD - Title", however the model separated them.
    let rest = out[10..]
        .trim_start_matches([' ', '-', '_', '–', '—'])
        .trim()
        .to_string();
    out = if rest.is_empty() {
        out[..10].to_string()
    } else {
        format!("{} - {rest}", &out[..10])
    };
    // "2026-08-17 - 2026-11-01 - Title": keep only the first date.
    while out.len() > 13 && starts_with_date(&out[13..]) && out[10..13] == *" - " {
        out.replace_range(13..26.min(out.len()), "");
        out = out.replacen("  ", " ", 1);
    }
    // Keep names a sensible length (date + 80 chars of title, plus slack).
    if out.chars().count() > 110 {
        out = out.chars().take(110).collect::<String>().trim().to_string();
    }
    out
}

fn starts_with_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 10
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests {
    #[test]
    fn needs_a_key_for_openai_only() {
        let mut cfg = crate::config::LlmConfig::default();
        assert!(!cfg.should_request(), "default: OpenAI without a key");
        cfg.api_key = Some("  ".into());
        assert!(!cfg.should_request(), "blank key");
        cfg.api_key = Some("sk-test".into());
        assert!(cfg.should_request());
        cfg.enabled = false;
        assert!(!cfg.should_request(), "turned off");
        cfg.enabled = true;
        cfg.api_key = None;
        cfg.base_url = "http://localhost:11434/v1".into();
        assert!(cfg.should_request(), "local server without a key");
    }

    use super::*;

    #[test]
    fn sanitizes() {
        assert_eq!(
            sanitize(
                "\"2026-10-15 - Electric Bill: Acme Power, Account 123\"\n",
                "2026-11-01"
            ),
            "2026-10-15 - Electric Bill- Acme Power Account 123"
        );
        assert_eq!(
            sanitize("Electric bill", "2026-11-01"),
            "2026-11-01 - Electric bill"
        );
        assert_eq!(
            sanitize("2026-08-17 - 2026-11-01 - Tax notice", "2026-11-01"),
            "2026-08-17 - Tax notice"
        );
    }

    #[test]
    fn endpoints() {
        assert_eq!(
            endpoint("https://api.openai.com/v1", CHAT),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            endpoint("https://api.openai.com", CHAT),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            endpoint("http://localhost:11434/v1/", CHAT),
            "http://localhost:11434/v1/chat/completions"
        );
        assert_eq!(
            endpoint("https://ai.example/v1/chat/completions", "models"),
            "https://ai.example/v1/models"
        );
    }

    #[test]
    fn lists_only_models_that_can_name_scans() {
        let all = |ids: &[(i64, &str)]| ids.iter().map(|(t, id)| (*t, id.to_string())).collect();
        let openai = all(&[
            (1, "gpt-4o-mini"),
            (5, "gpt-5.6-luna-2026-05-01"),
            (5, "gpt-5.6-luna"),
            (9, "gpt-6-luna"),
            (9, "gpt-6-pro"),
            (9, "gpt-image-3"),
            (8, "gpt-realtime"),
            (7, "omni-moderation-latest"),
            (7, "text-embedding-3-small"),
            (6, "gpt-4o-2024-08-06"),
            (2, "o3"),
        ]);
        // A dated model stays when the plain name isn't offered.
        assert_eq!(
            pick_models(openai, true),
            [
                "gpt-6-luna",
                "gpt-4o-2024-08-06",
                "gpt-5.6-luna",
                "o3",
                "gpt-4o-mini"
            ]
        );
        // Other services: whatever they list.
        let local = all(&[(0, "qwen3-instruct"), (0, "llama4")]);
        assert_eq!(pick_models(local, false), ["llama4", "qwen3-instruct"]);
    }

    /// Answers one request and returns what was asked.
    fn serve(status: u16, body: &'static str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", l.local_addr().unwrap());
        let t = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut req = Vec::new();
            let mut buf = [0; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = c.read(&mut buf).unwrap();
                req.extend_from_slice(&buf[..n]);
            }
            write!(
                c,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            String::from_utf8_lossy(&req).to_lowercase()
        });
        (url, t)
    }

    #[test]
    fn asks_the_service_for_its_models() {
        let mut cfg = LlmConfig {
            api_key: Some(" sk-Test\n".into()),
            ..Default::default()
        };
        let (url, t) = serve(200, r#"{"data":[{"id":"a"},{"id":"b","created":3}]}"#);
        cfg.base_url = url;
        assert_eq!(models(&cfg).unwrap(), ["b", "a"]);
        let req = t.join().unwrap();
        assert!(req.starts_with("get /v1/models "), "{req}");
        assert!(req.contains("authorization: bearer sk-test\r\n"), "{req}");

        let (url, t) = serve(401, r#"{"error":{"message":"Incorrect API key"}}"#);
        cfg.base_url = url;
        let e = models(&cfg).unwrap_err().to_string();
        assert!(e.contains("401") && e.contains("Incorrect API key"), "{e}");
        t.join().unwrap();
    }
}
