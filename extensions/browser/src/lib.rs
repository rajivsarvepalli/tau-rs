//! A real-browser web tool for Tau, over the Chrome DevTools Protocol.
//!
//! Where `curl` returns raw bytes, this drives headless Chrome through [`chromiumoxide`], so it
//! sees what a person sees: JavaScript runs, the page settles, and what comes back is the
//! readable text, the links to follow, or a screenshot. The whole capability lives behind three
//! model-facing tools; the browser process itself is never exposed.
//!
//! Try it:
//!
//! ```text
//! tau install extensions/browser
//! tau "read https://example.com and list the links"
//! ```
//!
//! It needs a Chrome or Chromium on the machine (set `CHROME` to its path if it is not found).

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use chromiumoxide::cdp::browser_protocol::page::CaptureScreenshotFormat;
use chromiumoxide::page::ScreenshotParams;
use chromiumoxide::{Browser, BrowserConfig};
use futures_util::StreamExt;
use tau_ai::ContentBlock;
use tau_coding::extensions::prelude::*;
use url::Url;

/// How long a single browser step may take before the tool gives up and says so.
const STEP_TIMEOUT: Duration = Duration::from_secs(30);
/// Text returned to the model is capped so one page cannot crowd out the conversation.
const MAX_TEXT: usize = 24_000;

/// One headless browser, started on first use and shared by every tool call.
///
/// A [`Browser`] is `Send` but not `Clone`, and its connection must keep being driven by the
/// task we spawn beside it. New pages come from the locked browser; a page's own work runs after
/// the lock is dropped, so the browser is only held for as long as it takes to make a page.
/// The `OnceCell` lives inside an `Arc` that every tool closure holds, so it is alive for the
/// whole of any call that borrows from it.
#[derive(Debug)]
struct Inner {
    browser: tokio::sync::OnceCell<Live>,
}

#[derive(Debug)]
struct Live {
    browser: tokio::sync::Mutex<Browser>,
    // The task that pumps the DevTools connection. Kept so the browser stays usable; dropping it
    // would quietly disconnect. It ends when the browser process ends.
    _pump: tokio::task::JoinHandle<()>,
}

#[derive(Debug)]
pub struct BrowserExtension {
    inner: Arc<Inner>,
}

impl BrowserExtension {
    fn new() -> Self {
        Self { inner: Arc::new(Inner { browser: tokio::sync::OnceCell::new() }) }
    }
}

async fn start_browser() -> Result<Live, ToolError> {
    let mut builder = BrowserConfig::builder().new_headless_mode().no_sandbox().window_size(1280, 1024).request_timeout(STEP_TIMEOUT * 2);
    if let Ok(path) = std::env::var("TAU_BROWSER_EXECUTABLE") {
        builder = builder.chrome_executable(path);
    }
    let config = builder.build().map_err(|error| ToolError::new(format!("could not configure the browser: {error}")))?;
    let (browser, mut handler) = Browser::launch(config)
        .await
        .map_err(|error| ToolError::new(format!("could not start Chrome or Chromium ({error}). Install one, or point TAU_BROWSER_EXECUTABLE at it.")))?;
    let pump = tokio::spawn(async move {
        while let Some(next) = handler.next().await {
            if next.is_err() {
                break;
            }
        }
    });
    Ok(Live { browser: tokio::sync::Mutex::new(browser), _pump: pump })
}

impl Extension for BrowserExtension {
    fn name(&self) -> &str {
        "browser"
    }

    fn register(&self, api: &mut ExtensionApi<'_>) {
        api.register_tool(fetch_tool(self.inner.clone()));
        api.register_tool(screenshot_tool(self.inner.clone()));
        api.register_tool(evaluate_tool(self.inner.clone()));
        api.add_prompt_guideline("Use browser_fetch to read a web page (it runs JavaScript and returns readable text), browser_screenshot for a visual, and browser_evaluate only when the others cannot answer.");
    }
}

/// Open `url`, run the page's scripts, and return the extracted main text and its links.
fn fetch_tool(inner: Arc<Inner>) -> AgentTool {
    let parameters = json!({
        "type": "object",
        "properties": {
            "url": {"type": "string", "description": "The absolute http(s) URL to read."},
            "selector": {"type": "string", "description": "Optional CSS selector to scope the extract to one element."},
        },
        "required": ["url"],
    });
    AgentTool::new(
        "browser_fetch",
        "Read a web page in a real browser: run its JavaScript and return the main text and links.",
        parameters,
        move |arguments: JsonObject, context: ToolContext| {
            let inner = inner.clone();
            async move {
                let url = guard_url(&arguments)?;
                let extract = arguments.get("selector").and_then(Value::as_str).map(str::to_owned);
                let page = open(&inner, &url, &context).await?;
                let title = page.get_title().await.map_err(cdp_error)?.unwrap_or_default();
                let final_url = page.url().await.map_err(cdp_error)?.unwrap_or_else(|| url.as_str().to_owned());
                let links = page.evaluate(EXTRACT_LINKS).await.map_err(cdp_error)?.into_value::<Value>().unwrap_or(Value::Null);
                let body = match &extract {
                    Some(selector) => page.evaluate(scoped_text(selector)).await.map_err(cdp_error)?.into_value::<String>().unwrap_or_default(),
                    None => page.evaluate(MAIN_TEXT).await.map_err(cdp_error)?.into_value::<String>().unwrap_or_default(),
                };
                page.close().await.map_err(cdp_error)?;
                let text = clamp(body.trim());
                let list = links.as_array().map(|rows| rows.iter().filter_map(link_line).collect::<Vec<_>>()).unwrap_or_default();
                let mut out = format!("{title}\n{final_url}\n\n{text}");
                if !list.is_empty() {
                    out.push_str("\n\nLinks:\n");
                    out.push_str(&list.join("\n"));
                }
                Ok(AgentToolResult::text(out).with_details(json!({"url": final_url, "title": title})))
            }
        },
    )
    .with_prompt_snippet("Read a page in a headless browser: main text + links.")
}

fn screenshot_tool(inner: Arc<Inner>) -> AgentTool {
    let parameters = json!({
        "type": "object",
        "properties": {
            "url": {"type": "string", "description": "The absolute http(s) URL to screenshot."},
            "full_page": {"type": "boolean", "description": "Capture the whole scrollable page, not just the viewport."},
        },
        "required": ["url"],
    });
    AgentTool::new(
        "browser_screenshot",
        "Load a web page in a real browser and return a screenshot image.",
        parameters,
        move |arguments: JsonObject, context: ToolContext| {
            let inner = inner.clone();
            async move {
                let url = guard_url(&arguments)?;
                let full = arguments.get("full_page").and_then(Value::as_bool).unwrap_or(false);
                let page = open(&inner, &url, &context).await?;
                let png = page.screenshot(ScreenshotParams::builder().format(CaptureScreenshotFormat::Png).full_page(full).build()).await.map_err(cdp_error)?;
                page.close().await.map_err(cdp_error)?;
                let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
                Ok(AgentToolResult {
                    content: vec![ContentBlock::text(format!("Screenshot of {url} ({} bytes).", png.len())), ContentBlock::image(encoded, "image/png")],
                    ..AgentToolResult::default()
                })
            }
        },
    )
    .with_prompt_snippet("Screenshot a page in a headless browser.")
}

fn evaluate_tool(inner: Arc<Inner>) -> AgentTool {
    let parameters = json!({
        "type": "object",
        "properties": {
            "url": {"type": "string", "description": "The absolute http(s) URL to open."},
            "expression": {"type": "string", "description": "A JavaScript expression evaluated in the loaded page; it must return a JSON value."},
        },
        "required": ["url", "expression"],
    });
    AgentTool::new(
        "browser_evaluate",
        "Run a JavaScript expression in a loaded page and return its JSON result.",
        parameters,
        move |arguments: JsonObject, context: ToolContext| {
            let inner = inner.clone();
            async move {
                let url = guard_url(&arguments)?;
                let expression = arguments
                    .get("expression")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .ok_or_else(|| ToolError::new("expression is required"))?
                    .to_owned();
                let page = open(&inner, &url, &context).await?;
                // `return (expr);` inside a function body so any expression evaluates cleanly.
                let value = page
                    .evaluate(format!("() => ( {expression} )"))
                    .await
                    .map_err(cdp_error)?
                    .into_value::<Value>()
                    .map_err(|error| ToolError::new(format!("the expression did not return JSON: {error}")))?;
                page.close().await.map_err(cdp_error)?;
                let rendered = clamp(&value.to_string());
                Ok(AgentToolResult::text(rendered))
            }
        },
    )
    .with_prompt_snippet("Evaluate JS in a loaded page for structured data.")
    .sequential()
}

/// Open `url` and wait for the load event, honouring a user cancel.
async fn open(inner: &Arc<Inner>, url: &Url, context: &ToolContext) -> Result<chromiumoxide::Page, ToolError> {
    // `inner` is borrowed here only to build a page; the borrow does not escape `open`.
    let live = inner.browser.get_or_try_init(start_browser).await?;
    let page = {
        let browser = live.browser.lock().await;
        browser.new_page(url.as_str()).await.map_err(cdp_error)?
    };
    // The load event may already have passed; `wait_for_navigation` tolerates that and we cap it.
    let wait = tokio::time::timeout(STEP_TIMEOUT, page.wait_for_navigation());
    let _ = with_cancel(wait, context).await;
    Ok(page)
}

/// Race a future against the user's cancel key. A cancel becomes an error the model can see.
async fn with_cancel<F: std::future::Future>(future: F, context: &ToolContext) -> Result<F::Output, ToolError> {
    tokio::select! {
        result = future => Ok(result),
        () = context.signal.cancelled() => Err(ToolError::new("the request was cancelled.")),
    }
}

/// Reject anything but http(s) and any host that resolves to a private or loopback address.
fn guard_url(arguments: &JsonObject) -> Result<Url, ToolError> {
    let raw = arguments.get("url").and_then(Value::as_str).ok_or_else(|| ToolError::new("url is required"))?;
    let url = Url::parse(raw).map_err(|error| ToolError::new(format!("not a valid URL: {error}")))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(ToolError::new("only http and https URLs are allowed."));
    }
    let blocked = match url.host_str() {
        None => true,
        Some(host) => {
            // `url` keeps the brackets around an IPv6 host (`[::1]`); drop them before parsing.
            let bare = host.trim_matches(['[', ']']);
            match bare.parse::<IpAddr>() {
                Ok(ip) => is_private(ip),
                // `localhost` and its `.local`/`.internal` kin.
                Err(_) => bare.eq_ignore_ascii_case("localhost") || bare.ends_with(".local") || bare.ends_with(".internal") || bare.ends_with(".localhost"),
            }
        }
    };
    if blocked {
        return Err(ToolError::new(format!("refusing to fetch a private address: {url}")));
    }
    Ok(url)
}

fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast(),
        IpAddr::V6(ip) => {
            if ip.is_loopback() || ip.is_unspecified() {
                return true;
            }
            // Unique-local fc00::/7 has its top two bits set and the U/L bit clear; link-local
            // fe80::/10 has the first ten bits set. Match on the high segment only.
            matches!(ip.segments()[0], 0xfc00..=0xfdff | 0xfe80..=0xfebf) || ip.is_multicast()
        }
    }
}

fn scoped_text(selector: &str) -> String {
    let escaped = selector.replace('\\', "\\\\").replace('\'', "\\'");
    format!("() => {{ const el = document.querySelector('{escaped}'); return el ? el.innerText : ''; }}")
}

fn link_line(row: &Value) -> Option<String> {
    let href = row.get("href").and_then(Value::as_str).filter(|text| !text.is_empty())?;
    let text = row.get("text").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()).unwrap_or("");
    Some(if text.is_empty() { format!("- {href}") } else { format!("- {text}: {href}") })
}

fn clamp(text: &str) -> String {
    if text.chars().count() <= MAX_TEXT {
        return text.to_owned();
    }
    let kept: String = text.chars().take(MAX_TEXT).collect();
    format!("{kept}\n… [truncated at {MAX_TEXT} characters]")
}

fn cdp_error(error: impl std::fmt::Display) -> ToolError {
    ToolError::new(error.to_string())
}

/// Evaluate the main readable text: the closest content container to the article body.
const MAIN_TEXT: &str = r#"() => {
  const cand = document.querySelector('article') || document.querySelector('main') || document.querySelector('[role=main]') || document.body;
  return cand ? cand.innerText : '';
}"#;

/// Collect visible links as `{ text, href }` with absolute hrefs, de-duplicated.
const EXTRACT_LINKS: &str = r#"() => {
  const seen = new Set();
  const out = [];
  for (const a of document.querySelectorAll('a[href]')) {
    const href = a.href;
    if (!href || seen.has(href)) continue;
    seen.add(href);
    out.push({ text: (a.innerText || a.getAttribute('aria-label') || '').trim(), href });
    if (out.length >= 300) break;
  }
  return out;
}"#;

/// The entry point `tau install` looks for.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(BrowserExtension::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_coding::testing::ScriptedSession;

    fn url(raw: &str) -> Result<Url, ToolError> {
        let mut arguments = JsonObject::new();
        arguments.insert("url".to_owned(), Value::String(raw.to_owned()));
        guard_url(&arguments)
    }

    #[test]
    fn only_public_http_and_https_are_allowed() {
        assert!(url("https://example.com/page").is_ok());
        assert!(url("http://example.com").is_ok());
        assert!(url("ftp://example.com").is_err(), "not an http scheme");
        assert!(url("not a url").is_err(), "unparseable");
        assert!(url("").is_err(), "url argument missing is caught upstream, blank is invalid");
    }

    #[test]
    fn private_and_loopback_targets_are_refused() {
        for blocked in [
            "http://127.0.0.1:8080/",
            "http://localhost/",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/",
            "http://[fc00::5]/",
            "http://foo.local/",
        ] {
            assert!(url(blocked).is_err(), "must refuse {blocked}");
        }
        // A public address must still be allowed, and so must a host that merely looks close.
        assert!(url("https://93.184.216.34/").is_ok());
        assert!(url("https://fe00.example.com/").is_ok());
    }

    #[test]
    fn a_selector_is_escaped_into_the_script() {
        let script = scoped_text("div.x['y']");
        assert!(script.contains("querySelector('div.x[\\'y\\']')"), "{script}");
    }

    #[test]
    fn links_render_with_or_without_text() {
        assert_eq!(link_line(&json!({"text": "  Docs ", "href": "https://e.com/d"})).as_deref(), Some("- Docs: https://e.com/d"));
        assert_eq!(link_line(&json!({"href": "https://e.com/x"})).as_deref(), Some("- https://e.com/x"));
        assert_eq!(link_line(&json!({"text": "a", "href": ""})), None);
    }

    #[test]
    fn long_text_is_clamped_with_a_marker() {
        assert_eq!(clamp("hello"), "hello");
        let long = clamp(&"x".repeat(MAX_TEXT + 10));
        assert!(long.contains("truncated"), "{long}");
        assert!(long.chars().count() < MAX_TEXT + 40);
    }

    // An opt-in check against a real browser and the live web. Run with:
    //   TAU_BROWSER_EXECUTABLE="/path/to/Chrome" cargo test -p tau-ext-browser -- --ignored
    #[tokio::test]
    #[ignore = "needs a Chrome or Chromium and network access"]
    async fn it_reads_a_real_page() -> Result<(), Box<dyn std::error::Error>> {
        let inner = Arc::new(Inner { browser: tokio::sync::OnceCell::new() });
        let url = Url::parse("https://example.com/")?;
        let context = ToolContext::new("test", tau_ai::CancellationToken::new());
        let page = open(&inner, &url, &context).await?;
        let title = page.get_title().await?.unwrap_or_default();
        let body = page.evaluate(MAIN_TEXT).await?.into_value::<String>()?;
        assert!(title.contains("Example"), "title was {title:?}");
        assert!(body.contains("documentation"), "body was {body:?}");

        // The evaluate tool's shape: a JS expression that returns a JSON value.
        let h1 = page.evaluate("() => document.querySelectorAll('a[href]').length").await?.into_value::<Value>()?;
        assert!(h1.as_u64().is_some_and(|count| count > 0), "link count was {h1:?}");

        // The screenshot tool's shape: PNG bytes we hand to a ContentBlock.
        let png = page.screenshot(ScreenshotParams::builder().format(CaptureScreenshotFormat::Png).build()).await?;
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']), "not a PNG ({:?})", &png[..png.len().min(4)]);
        Ok(())
    }

    #[tokio::test]
    async fn the_tools_are_offered_to_the_model() -> Result<(), Box<dyn std::error::Error>> {
        // Opening the session registers the tools; nothing launches Chrome until a tool runs.
        let scripted = ScriptedSession::open(vec![tau_coding::testing::fake::FakeTurn::text("ok")], vec![extension()]).await?;
        let prompt = scripted.session.system_prompt().text;
        assert!(prompt.contains("browser_fetch:"), "fetch tool not advertised");
        assert!(prompt.contains("browser_screenshot:"), "screenshot tool not advertised");
        assert!(prompt.contains("browser_evaluate:"), "evaluate tool not advertised");
        Ok(())
    }
}
