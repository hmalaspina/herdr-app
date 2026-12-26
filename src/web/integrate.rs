//! Step 2 of the web panel design (herdr-notes/design-web-panel.md §7): the
//! app-side wiring that lets a mod's `webview(pane, url?)` element render a
//! real engine from [`super::Registry`].
//!
//! herdr-shell cannot depend on this crate, so the shell asks for a view
//! through a provider closure ([`herdr_shell::on_web_view_provider`]) — the
//! same host-hook shape as its exit handler. This module installs that
//! closure once at startup ([`install`], called from `main`); the shell calls
//! it at materialize time, on the main thread, with the window and app it
//! renders into.
//!
//! The registry lives here, thread-local, because engines are main-thread
//! only and the provider closure must reach it from inside herdr-shell.
//! Steps 3-5 (the `web.*` commands, pane open/close lifecycle) reach the same
//! registry through [`with_registry`]; moving it into `AppWindow` later is a
//! mechanical change. Engines are removed when the registry entry is removed
//! — pane-close removal is step 3-5 wiring, so for now an engine lives until
//! the app quits.

use std::cell::RefCell;

use gpui::{App, NativeView, Window};

use super::{Registry, WebEngine};

thread_local! {
    /// The app's web engines, keyed by pane id. Main-thread only, like the
    /// engines themselves.
    static REGISTRY: RefCell<Registry> = RefCell::new(Registry::new());
}

/// Runs `f` with the app's web engine registry. The plug point for the
/// step-3 `web.*` commands and the step-5 pane lifecycle.
#[allow(dead_code)] // Used by the provider below; steps 3-5 call it directly.
pub fn with_registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    REGISTRY.with(|registry| f(&mut registry.borrow_mut()))
}

/// Installs the herdr-shell web view provider backed by this app's registry.
/// Called once at startup; replaces any previous provider.
pub fn install() {
    herdr_shell::on_web_view_provider(provide);
}

/// The provider the shell calls when a mod renders `webview(pane, url)`:
/// create or reuse the pane's engine, attach it to this window exactly once,
/// navigate a freshly attached engine to the script's initial `url`, and
/// return the view handle for the shell to render. `None` when no view can be
/// provided (unsupported platform, creation or attach failure) — the element
/// then renders its placeholder, and the failure is logged here.
fn provide(pane: &str, url: Option<&str>, window: &mut Window, cx: &mut App) -> Option<NativeView> {
    with_registry(|registry| provide_from(registry, pane, url, window, cx))
}

fn provide_from(
    registry: &mut Registry,
    pane: &str,
    url: Option<&str>,
    window: &mut Window,
    cx: &mut App,
) -> Option<NativeView> {
    if !ensure_engine(registry, pane, || create(pane)) {
        return None;
    }
    let engine = registry.get_mut(pane)?;
    // `attach` errors on a second call, so the guard is what makes it
    // exactly-once; a failed attach leaves `native_view` empty and is
    // retried on the next materialize.
    if engine.native_view().is_none() {
        if let Err(error) = engine.attach(window, cx) {
            tracing::error!("webview({pane:?}): cannot attach the web view: {error:#}");
            return None;
        }
        // The initial URL applies to the fresh attachment only: re-renders
        // with the same pane key must not reload the page under the reader.
        if let Some(url) = url
            && let Err(error) = engine.navigate(url)
        {
            tracing::warn!("webview({pane:?}): cannot navigate to {url:?}: {error:#}");
        }
    }
    engine.native_view().cloned()
}

/// Ensures the registry holds an engine for `pane`, creating it with `create`
/// on first use. Returns whether an engine is present afterwards; a failed
/// creation leaves the registry untouched so the next render retries.
fn ensure_engine(
    registry: &mut Registry,
    pane: &str,
    create: impl FnOnce() -> Option<Box<dyn WebEngine>>,
) -> bool {
    if registry.contains(pane) {
        return true;
    }
    let Some(engine) = create() else {
        return false;
    };
    registry.insert(pane.to_owned(), engine);
    true
}

/// Creates the platform engine for a pane. macOS only so far — a WKWebView
/// behind the app's persistent dedicated data store; every other platform
/// answers `None` and the element renders its placeholder (design §4).
#[cfg(target_os = "macos")]
fn create(_pane: &str) -> Option<Box<dyn WebEngine>> {
    match super::create_engine(super::macos::DATA_STORE_IDENTIFIER) {
        Ok(engine) => Some(engine),
        Err(error) => {
            tracing::error!("webview: cannot create the web engine: {error:#}");
            None
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn create(_pane: &str) -> Option<Box<dyn WebEngine>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{Cookie, WebViewState};
    use anyhow::{Result, anyhow};

    /// A no-op engine: drives the registry logic without a window or a web
    /// view, the same role the stub in `web::tests` plays there.
    struct StubEngine;

    impl WebEngine for StubEngine {
        fn attach(&mut self, _: &mut Window, _: &mut App) -> Result<NativeView> {
            Err(anyhow!("no window in tests"))
        }

        fn native_view(&self) -> Option<&NativeView> {
            None
        }

        fn navigate(&mut self, _: &str) -> Result<()> {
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
            WebViewState::default()
        }

        fn evaluate_js(&mut self, _: &str) -> Result<async_channel::Receiver<Result<String>>> {
            Err(anyhow!("no web view in tests"))
        }

        fn screenshot_png(&mut self) -> Result<async_channel::Receiver<Result<Vec<u8>>>> {
            Err(anyhow!("no web view in tests"))
        }

        fn set_cookies(&mut self, _: &[Cookie]) -> Result<async_channel::Receiver<Result<()>>> {
            Err(anyhow!("no web view in tests"))
        }

        fn last_url(&self) -> Option<&str> {
            None
        }

        fn set_last_url(&mut self, _: Option<String>) {}
    }

    #[test]
    fn ensure_engine_creates_once_and_reuses() {
        let mut registry = Registry::new();
        let creations = std::cell::Cell::new(0);
        let mut create = || {
            creations.set(creations.get() + 1);
            Some(Box::new(StubEngine) as Box<dyn WebEngine>)
        };
        assert!(ensure_engine(&mut registry, "pane-1", &mut create));
        assert!(ensure_engine(&mut registry, "pane-1", &mut create));
        assert_eq!(creations.get(), 1, "a second render must reuse the engine");
        assert!(ensure_engine(&mut registry, "pane-2", &mut create));
        assert_eq!(creations.get(), 2);
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn ensure_engine_propagates_creation_failure_and_retries() {
        let mut registry = Registry::new();
        assert!(!ensure_engine(&mut registry, "pane-1", || None));
        assert!(!registry.contains("pane-1"));
        // A later render retries rather than caching the failure.
        assert!(ensure_engine(&mut registry, "pane-1", || {
            Some(Box::new(StubEngine) as Box<dyn WebEngine>)
        }));
        assert!(registry.contains("pane-1"));
    }

    #[test]
    fn install_registers_and_clear_forgets_the_provider() {
        install();
        let installed = herdr_shell::web_view_provider().is_some();
        // Clear before asserting: a panicking assert must not leave a
        // provider installed on a thread later tests reuse.
        herdr_shell::clear_web_view_provider();
        assert!(installed);
        assert!(herdr_shell::web_view_provider().is_none());
    }
}
