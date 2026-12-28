//! Embedded web panes: a per-OS [`WebEngine`] over a native web view that
//! GPUI composites into the window through [`NativeView`].
//!
//! - [`integrate`] keeps one engine per pane in a [`Registry`] and renders it
//!   for a mod's gpui-kit `webview(pane, url?)` element;
//! - `window/web.rs` runs the `web.*` commands against those engines and
//!   keeps each pane's page state;
//! - [`cookies`] reads session cookies from Chrome, Safari and Firefox for
//!   [`WebEngine::set_cookies`].
//!
//! Only macOS has a backend ([`macos`]: a `WKWebView` behind a persistent
//! dedicated `WKWebsiteDataStore`); elsewhere no engine is created and the
//! element shows its placeholder.
//!
//! Everything runs on the main thread: engines hold live AppKit/WebKit
//! objects, so neither [`WebEngine`] nor [`Registry`] is `Send`.

#[cfg(target_os = "macos")]
pub mod macos;
pub mod integrate;
pub mod cookies;

use anyhow::Result;
use gpui::{App, NativeView, Window};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The pane a web engine belongs to, by the pane's layout id
/// (`layout::Node::id`).
pub type PaneId = String;

/// A snapshot of what a web view shows, for the `web.state` command and the
/// mod's URL bar. A synchronous poll of the engine; push updates (KVO or a
/// script message handler) can be added when needed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebViewState {
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

/// The same-site policy of a [`Cookie`], as browsers record it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SameSite {
    /// The browser recorded no policy; nothing is injected.
    #[default]
    Unspecified,
    None,
    Lax,
    Strict,
}

/// A session cookie to inject into an engine's website data store.
///
/// The cookies import ([`cookies`]) reads these from Chrome/Safari/Firefox stores: `domain` keeps its leading dot
/// for domain cookies, `expires` is Unix seconds (`None` = session cookie),
/// and partitioned (CHIPS) cookies are dropped by the importer, not here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    #[serde(default = "default_cookie_path")]
    pub path: String,
    #[serde(default)]
    pub expires: Option<f64>,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub http_only: bool,
    #[serde(default)]
    pub same_site: SameSite,
}

fn default_cookie_path() -> String {
    "/".to_owned()
}

impl Cookie {
    /// Whether the cookie can be injected at all.
    pub fn validate(&self) -> Result<()> {
        if self.name.is_empty() {
            anyhow::bail!("cookie name is empty");
        }
        if self.domain.is_empty() {
            anyhow::bail!("cookie {0:?} has an empty domain", self.name);
        }
        if let Some(expires) = self.expires
            && !expires.is_finite()
        {
            anyhow::bail!("cookie {0:?} has a non-finite expiry", self.name);
        }
        Ok(())
    }

    /// Whether the cookie is already expired at `now_unix` (Unix seconds).
    /// Session cookies never expire here; the importer drops expired ones.
    pub fn is_expired(&self, now_unix: f64) -> bool {
        self.expires.is_some_and(|expires| expires <= now_unix)
    }
}

/// Normalizes what a person typed into a navigable URL: trims whitespace,
/// keeps an explicit scheme, and prefixes `https://` to bare hosts
/// (`example.com`), `http://` to local ones (`localhost:3000`). Returns
/// `None` for empty input.
pub fn normalize_url(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("://") {
        return Some(trimmed.to_owned());
    }
    // Non-hierarchical schemes people type directly.
    for scheme in ["about:", "file:", "data:"] {
        if trimmed.starts_with(scheme) {
            return Some(trimmed.to_owned());
        }
    }
    // Local dev servers rarely speak TLS.
    let local = ["localhost", "127.", "[::1]"].iter().any(|host| trimmed.starts_with(host));
    Some(format!("{}://{trimmed}", if local { "http" } else { "https" }))
}

/// A native web view engine, one per web pane. Object-safe so the
/// [`Registry`] can hold any OS backend; the macOS implementation is
/// [`macos::WebEngineMacos`].
///
/// Lifecycle: create the backend (main thread), [`attach`](Self::attach) it
/// to a window once, render the returned [`NativeView`], and destroy the
/// engine by dropping it — the view detaches when the last handle clone
/// drops. Operations that WebKit completes asynchronously ([`evaluate_js`],
/// [`screenshot_png`], [`set_cookies`]) return a receiver to await; they
/// never block the main thread.
///
/// [`evaluate_js`]: Self::evaluate_js
/// [`screenshot_png`]: Self::screenshot_png
/// [`set_cookies`]: Self::set_cookies
pub trait WebEngine {
    /// Attaches the engine's native view to a GPUI window. Called once per
    /// engine: the view must be unparented until GPUI places it, and it
    /// cannot move to another window afterwards.
    fn attach(&mut self, window: &mut Window, cx: &mut App) -> Result<NativeView>;

    /// The attached view handle, to render as an element. `None` until
    /// [`attach`](Self::attach) ran.
    fn native_view(&self) -> Option<&NativeView>;

    /// The platform view's address, so asynchronous reports from the page
    /// (its background color, its page notes) can be routed back to this engine.
    /// `None` on platforms without a native view; the macOS backend answers
    /// its `WKWebView` pointer from creation on.
    fn view_ptr(&self) -> Option<usize> {
        None
    }

    /// Rounds the view's corners to `radius` (points) so it stays inside a
    /// rounded pane frame: GPUI's rounded clip does not apply to a native
    /// view. A no-op where there is no native view.
    fn set_corner_radius(&mut self, _radius: f32) {}

    /// Navigates to `url` (normalized with [`normalize_url`]) and records it
    /// as the last URL.
    fn navigate(&mut self, url: &str) -> Result<()>;

    /// Goes back one page; a no-op when there is nowhere to go.
    fn go_back(&mut self) -> Result<()>;

    /// Goes forward one page; a no-op when there is nowhere to go.
    fn go_forward(&mut self) -> Result<()>;

    /// Reloads the current page.
    fn reload(&mut self) -> Result<()>;

    /// A synchronous snapshot of the view's URL, title and loading state.
    fn state(&self) -> WebViewState;

    /// Evaluates `js` in the page's main frame. The receiver resolves with
    /// the result's string description (`"undefined"` when the page produced
    /// no value), or the error.
    fn evaluate_js(&mut self, js: &str) -> Result<async_channel::Receiver<Result<String>>>;

    /// Captures the view as PNG bytes. The receiver resolves once WebKit has
    /// produced the snapshot.
    fn screenshot_png(&mut self) -> Result<async_channel::Receiver<Result<Vec<u8>>>>;

    /// Injects cookies into the engine's website data store — the same store
    /// the view's configuration uses, so the page sees them. The receiver
    /// resolves when WebKit confirms the batch; await it before the first
    /// navigation, or the first requests can go out without them.
    fn set_cookies(&mut self, cookies: &[Cookie]) -> Result<async_channel::Receiver<Result<()>>>;
}

/// Maps pane ids to their web engines: a pane's engine is created when its
/// web view first renders and dropped when the pane is gone; replacing an
/// entry drops the old engine, whose view detaches once its last handle
/// clone drops.
#[derive(Default)]
pub struct Registry {
    engines: HashMap<PaneId, Box<dyn WebEngine>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an engine for a pane, returning any previous one.
    pub fn insert(&mut self, pane: PaneId, engine: Box<dyn WebEngine>) -> Option<Box<dyn WebEngine>> {
        self.engines.insert(pane, engine)
    }

    /// Removes a pane's engine, dropping it and detaching its view.
    pub fn remove(&mut self, pane: &str) -> Option<Box<dyn WebEngine>> {
        self.engines.remove(pane)
    }

    #[cfg(test)]
    pub fn get(&self, pane: &str) -> Option<&dyn WebEngine> {
        self.engines.get(pane).map(Box::as_ref)
    }

    pub fn get_mut(&mut self, pane: &str) -> Option<&mut (dyn WebEngine + 'static)> {
        self.engines.get_mut(pane).map(Box::as_mut)
    }

    pub fn contains(&self, pane: &str) -> bool {
        self.engines.contains_key(pane)
    }

    /// The engine whose platform view is `ptr`, for routing asynchronous
    /// page reports (the background color) back to their engine.
    pub fn by_view_ptr(&self, ptr: usize) -> Option<&dyn WebEngine> {
        self.engines.values().find(|engine| engine.view_ptr() == Some(ptr)).map(Box::as_ref)
    }

    /// The pane id whose engine's platform view is `ptr`, for routing
    /// asynchronous page reports (a finished navigation) back to their pane.
    pub fn pane_by_view_ptr(&self, ptr: usize) -> Option<&str> {
        self.engines.iter().find(|(_, engine)| engine.view_ptr() == Some(ptr)).map(|(pane, _)| pane.as_str())
    }

    /// The panes that have an engine.
    pub fn panes(&self) -> impl Iterator<Item = &str> {
        self.engines.keys().map(String::as_str)
    }
}

/// Something a web view shows changed (a navigation started, committed,
/// finished or failed, or the page retitled itself), the person clicked in
/// it (`focus`: the native view takes the click, so GPUI's pane never sees
/// it), or asked to open a link elsewhere; tagged with the view's address
/// ([`WebEngine::view_ptr`]) so the window can find its pane and read
/// [`WebEngine::state`] again.
pub struct PageNote {
    pub view: usize,
    pub focus: bool,
    pub link: Option<Link>,
}

/// A link the page did not follow itself: `gesture` says how it was asked
/// for (`cmd-click`, `cmd-shift-click`, `cmd-alt-click`,
/// `cmd-alt-shift-click`, `middle-click`, or `new-window` for a
/// `target="_blank"` link or `window.open`), and `web.json` says where it goes.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Link {
    pub url: String,
    pub gesture: String,
}

static PAGE_SENDER: std::sync::OnceLock<async_channel::Sender<PageNote>> = std::sync::OnceLock::new();
static PAGE_RECEIVER: std::sync::OnceLock<std::sync::Mutex<Option<async_channel::Receiver<PageNote>>>> = std::sync::OnceLock::new();

/// The process-wide sender the engines post their page notes to. Created on
/// first use; the window takes the receiver once ([`take_page_receiver`]).
/// Only the macOS engine posts; elsewhere only tests do.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub fn page_sender() -> &'static async_channel::Sender<PageNote> {
    PAGE_SENDER.get_or_init(|| {
        let (sender, receiver) = async_channel::unbounded();
        PAGE_RECEIVER.get_or_init(|| std::sync::Mutex::new(Some(receiver)));
        sender
    })
}

/// The receiving end of the page notes, once; `None` when already taken.
pub fn take_page_receiver() -> Option<async_channel::Receiver<PageNote>> {
    page_sender();
    PAGE_RECEIVER.get()?.lock().unwrap_or_else(|poison| poison.into_inner()).take()
}

/// Creates the platform's web engine. On macOS this is a `WKWebView` with a
/// persistent dedicated data store ([`macos::WebEngineMacos`]). Must run on
/// the main thread, inside the running app.
#[cfg(target_os = "macos")]
pub fn create_engine(data_store_identifier: &str) -> Result<Box<dyn WebEngine>> {
    Ok(Box::new(macos::WebEngineMacos::new(data_store_identifier)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    /// A no-op engine: proves the trait stays object-safe and drives the
    /// registry tests without a window or a web view.
    struct StubEngine {
        state: WebViewState,
        navigations: Vec<String>,
        view: Option<usize>,
    }

    impl StubEngine {
        fn new() -> Self {
            Self {
                state: WebViewState::default(),
                navigations: Vec::new(),
                view: None,
            }
        }
    }

    impl WebEngine for StubEngine {
        fn attach(&mut self, _: &mut Window, _: &mut App) -> Result<NativeView> {
            Err(anyhow!("no window in tests"))
        }

        fn native_view(&self) -> Option<&NativeView> {
            None
        }

        fn view_ptr(&self) -> Option<usize> {
            self.view
        }

        fn navigate(&mut self, url: &str) -> Result<()> {
            let url = normalize_url(url).ok_or_else(|| anyhow!("empty URL"))?;
            self.navigations.push(url);
            Ok(())
        }

        fn go_back(&mut self) -> Result<()> {
            Ok(())
        }

        fn go_forward(&mut self) -> Result<()> {
            Ok(())
        }

        fn reload(&mut self) -> Result<()> {
            Ok(())
        }

        fn state(&self) -> WebViewState {
            self.state.clone()
        }

        fn evaluate_js(&mut self, _: &str) -> Result<async_channel::Receiver<Result<String>>> {
            let (sender, receiver) = async_channel::unbounded();
            sender.try_send(Ok("42".to_owned())).ok();
            Ok(receiver)
        }

        fn screenshot_png(&mut self) -> Result<async_channel::Receiver<Result<Vec<u8>>>> {
            Err(anyhow!("no web view in tests"))
        }

        fn set_cookies(&mut self, _: &[Cookie]) -> Result<async_channel::Receiver<Result<()>>> {
            let (sender, receiver) = async_channel::unbounded();
            sender.try_send(Ok(())).ok();
            Ok(receiver)
        }
    }

    #[test]
    fn normalize_keeps_explicit_schemes() {
        assert_eq!(normalize_url("https://example.com/a?b=c#d"), Some("https://example.com/a?b=c#d".to_owned()));
        assert_eq!(normalize_url("http://localhost:3000"), Some("http://localhost:3000".to_owned()));
        assert_eq!(normalize_url("about:blank"), Some("about:blank".to_owned()));
        assert_eq!(normalize_url("file:///tmp/a.html"), Some("file:///tmp/a.html".to_owned()));
    }

    #[test]
    fn normalize_prefixes_bare_hosts() {
        assert_eq!(normalize_url("example.com"), Some("https://example.com".to_owned()));
        assert_eq!(normalize_url("localhost:3000"), Some("http://localhost:3000".to_owned()));
        assert_eq!(normalize_url("127.0.0.1:8080/x"), Some("http://127.0.0.1:8080/x".to_owned()));
        assert_eq!(normalize_url("  spaced.example.com  "), Some("https://spaced.example.com".to_owned()));
    }

    #[test]
    fn normalize_rejects_empty() {
        assert_eq!(normalize_url(""), None);
        assert_eq!(normalize_url("   "), None);
    }

    fn cookie() -> Cookie {
        Cookie {
            name: "session".to_owned(),
            value: "abc".to_owned(),
            domain: ".example.com".to_owned(),
            path: "/".to_owned(),
            expires: None,
            secure: true,
            http_only: true,
            same_site: SameSite::Lax,
        }
    }

    #[test]
    fn cookie_validate_accepts_a_good_cookie() {
        assert!(cookie().validate().is_ok());
    }

    #[test]
    fn cookie_validate_rejects_empty_name_and_domain() {
        let mut bad = cookie();
        bad.name.clear();
        assert!(bad.validate().is_err());
        let mut bad = cookie();
        bad.domain.clear();
        assert!(bad.validate().is_err());
        let mut bad = cookie();
        bad.expires = Some(f64::NAN);
        assert!(bad.validate().is_err());
    }

    #[test]
    fn cookie_expiry() {
        let mut c = cookie();
        assert!(!c.is_expired(1_000.0));
        c.expires = Some(500.0);
        assert!(c.is_expired(1_000.0));
        assert!(!c.is_expired(400.0));
    }

    #[test]
    fn cookie_serde_defaults() {
        let parsed: Cookie = serde_json::from_str(r#"{"name":"a","value":"b","domain":"example.com"}"#).unwrap();
        assert_eq!(parsed.path, "/");
        assert_eq!(parsed.expires, None);
        assert!(!parsed.secure);
        assert!(!parsed.http_only);
        assert_eq!(parsed.same_site, SameSite::Unspecified);
        let round_tripped: Cookie = serde_json::from_str(&serde_json::to_string(&cookie()).unwrap()).unwrap();
        assert_eq!(round_tripped, cookie());
    }

    #[test]
    fn registry_insert_get_remove() {
        let mut registry = Registry::new();
        assert_eq!(registry.panes().count(), 0);
        assert!(!registry.contains("pane-1"));
        assert!(registry.get("pane-1").is_none());

        registry.insert("pane-1".to_owned(), Box::new(StubEngine::new()));
        registry.insert("pane-2".to_owned(), Box::new(StubEngine::new()));
        assert_eq!(registry.panes().count(), 2);
        assert!(registry.contains("pane-1"));
        assert!(registry.get("pane-1").is_some());
        assert!(registry.get_mut("pane-1").is_some());
        assert!(registry.get("pane-3").is_none());

        // Replacing an entry returns the old engine.
        let old = registry.insert("pane-1".to_owned(), Box::new(StubEngine::new()));
        assert!(old.is_some());
        assert_eq!(registry.panes().count(), 2);

        assert!(registry.remove("pane-1").is_some());
        assert!(!registry.contains("pane-1"));
        assert_eq!(registry.panes().collect::<Vec<_>>(), ["pane-2"]);
        assert!(registry.remove("pane-1").is_none());
    }

    #[test]
    fn registry_engines_are_trait_objects() {
        let mut registry = Registry::new();
        registry.insert("pane-1".to_owned(), Box::new(StubEngine::new()));
        let engine = registry.get_mut("pane-1").unwrap();
        engine.navigate("example.com").unwrap();
        assert_eq!(engine.state(), WebViewState::default());
        let result = engine.evaluate_js("1 + 1").unwrap().try_recv().unwrap().unwrap();
        assert_eq!(result, "42");
    }

    #[test]
    fn registry_routes_a_view_ptr_to_its_engine() {
        let mut registry = Registry::new();
        let mut one = StubEngine::new();
        one.view = Some(0x1000);
        registry.insert("pane-1".to_owned(), Box::new(one));
        registry.insert("pane-2".to_owned(), Box::new(StubEngine::new()));
        assert!(registry.by_view_ptr(0x1000).is_some());
        assert!(registry.by_view_ptr(0x2000).is_none());
        // An engine without a platform view never matches.
        assert!(registry.by_view_ptr(0).is_none());
    }

    #[test]
    fn registry_routes_a_view_ptr_to_its_pane() {
        let mut registry = Registry::new();
        let mut one = StubEngine::new();
        one.view = Some(0x1000);
        registry.insert("pane-1".to_owned(), Box::new(one));
        registry.insert("pane-2".to_owned(), Box::new(StubEngine::new()));
        assert_eq!(registry.pane_by_view_ptr(0x1000), Some("pane-1"));
        assert_eq!(registry.pane_by_view_ptr(0x2000), None);
        // An engine without a platform view never matches.
        assert_eq!(registry.pane_by_view_ptr(0), None);
    }
}
