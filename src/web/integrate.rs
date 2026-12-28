//! The app-side wiring that lets a mod's `webview(pane, url?)` element render
//! a real engine from [`super::Registry`].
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
//! The `web.*` commands and the pane lifecycle reach the same registry
//! through [`with_registry`].
//!
//! - **Reserved keys.** A focused page sees keys before GPUI does, so the
//!   app-critical chords — the command palette and the escape hatch — are
//!   bound to the dedicated [`PaletteKey`]/[`EscapeHatchKey`] action types
//!   ([`reserve_critical_keys`], called after every `keys::install`) and
//!   reserved on each attached view. Their bindings then apply before the
//!   page sees the key; every other key goes to the page first.
//! - **Background sync.** Each page reports its background color once per
//!   navigation (the user script in `web::macos`); one detached task applies
//!   it as the native view's catch-up backdrop ([`spawn_background_task`]).
//! - **Focus.** The returned handle renders through
//!   `NativeView::into_element`, which tracks the view's own `FocusHandle`:
//!   GPUI focuses that handle when the page is clicked, and keys dispatch
//!   normally again as soon as focus moves back to a terminal.
//! - **Engine removal.** [`remove`] drops an engine; the window calls it for
//!   every pane that left the model.
//! - **Page notes.** Each engine posts what changes on its page (navigations,
//!   title) to [`super::page_sender`]; the window reads the engine's state
//!   again and reports it in `panes()`.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{App, KeyBinding, KeyBindingContextPredicate, NativeView, OperatingSystem, Window};
use herdr_shell::action::ShellAction;

use super::{Registry, WebEngine};

// The app-critical keys a focused web view must not swallow, as dedicated
// action types. `reserve_action` matches a binding by its action's
// type, and every script command shares the single `ShellAction` type — so
// reserving that would take every key away from the page. These two types
// exist so exactly the palette and the escape hatch can be reserved:
//
// - `PaletteKey`: bound to the palette chord (whatever the loaded keys bind
//   `app.palette` to) and reserved on every web view; the window's root
//   element listens for it and runs `app.palette`.
// - `EscapeHatchKey`: bound to `ctrl-alt-shift-escape` and reserved the same
//   way; the root element runs `app.reset`.
gpui::actions!(web, [PaletteKey, EscapeHatchKey]);

thread_local! {
    /// The app's web engines, keyed by pane id. Main-thread only, like the
    /// engines themselves.
    static REGISTRY: RefCell<Registry> = RefCell::new(Registry::new());
    /// The pane frames' inner corner radius, for every web view.
    static RADIUS: std::cell::Cell<f32> = const { std::cell::Cell::new(0.) };
}

/// Rounds every web view to the pane frames' inner radius (points), now and
/// on the views attached later.
pub fn set_corner_radius(radius: f32) {
    if RADIUS.with(|r| r.replace(radius)) != radius {
        with_registry(|registry| {
            let panes: Vec<String> = registry.panes().map(str::to_owned).collect();
            for pane in panes {
                if let Some(engine) = registry.get_mut(&pane) {
                    engine.set_corner_radius(radius);
                }
            }
        });
    }
}

/// Runs `f` with the app's web engine registry. The plug point for the
/// `web.*` commands and the pane lifecycle.
#[allow(dead_code)] // Used by the provider below; the window calls it directly.
pub fn with_registry<R>(f: impl FnOnce(&mut Registry) -> R) -> R {
    REGISTRY.with(|registry| f(&mut registry.borrow_mut()))
}

/// Removes a pane's engine, dropping it — its native view detaches once the
/// last handle clone drops. The window calls this for panes that left the
/// model. Returns whether an engine was registered for `pane`.
pub fn remove(pane: &str) -> bool {
    with_registry(|registry| registry.remove(pane).is_some())
}

/// Whether a loaded key binding runs the command palette, in either keys.json
/// form: the string action (`"cmd-shift-p": "app.palette"`) or the object
/// form (`{"command": "app.palette"}`).
fn is_palette_binding(binding: &KeyBinding) -> bool {
    let action = binding.action();
    if let Some(shell) = action.as_any().downcast_ref::<ShellAction>() {
        return shell.id() == "app.palette";
    }
    if let Some(command) = action.as_any().downcast_ref::<crate::keys::CommandBinding>() {
        return command.command().is_ok_and(|(name, _)| name == "app.palette");
    }
    false
}

/// The extra bindings that keep the app-critical keys working while a web
/// view has keyboard focus: the escape hatch, always, and the
/// command palette on whatever chord the loaded keys bind it to (so a person
/// who rebinds the palette keeps it working, and one who unbinds it gets no
/// reserved chord). Each carries a dedicated action type, so a web view can
/// reserve exactly those and let every other key through to the page.
///
/// The palette binding takes the `Herdr` context, the same depth the
/// keys.json `global` section binds at, so it shadows only that section's
/// own chord — deeper sections (terminal, mod) keep their say.
pub fn critical_key_bindings(bindings: &[KeyBinding], os: OperatingSystem) -> Vec<KeyBinding> {
    let mut out = vec![KeyBinding::new(crate::keys::ESCAPE_HATCH, EscapeHatchKey, None)];
    for binding in bindings {
        if !is_palette_binding(binding) {
            continue;
        }
        let keystrokes =
            binding.keystrokes().iter().map(|keystroke| keystroke.inner().unparse(os)).collect::<Vec<_>>().join(" ");
        let predicate = Rc::new(KeyBindingContextPredicate::Identifier("Herdr".into()));
        match KeyBinding::load_with_dummy_mapper(&keystrokes, Box::new(PaletteKey), Some(predicate), false, None, os) {
            Ok(reserved) => out.push(reserved),
            Err(error) => tracing::warn!("web: cannot reserve the palette chord {keystrokes:?}: {error}"),
        }
    }
    out
}

/// Binds the app-critical keys to their dedicated action types. Must run
/// after every [`crate::keys::install`], which clears the keymap and would
/// otherwise wipe them; the window's config reload does exactly that.
pub fn reserve_critical_keys(bindings: &[KeyBinding], cx: &mut App) {
    let os = cx.platform_info().os;
    cx.bind_keys(critical_key_bindings(bindings, os));
}

/// Parses the `rgb(r, g, b)` and `rgba(r, g, b, a)` forms computed styles
/// report into a GPUI color. Anything else answers `None` — the report is
/// dropped rather than guessed. macOS only (the report channel is), plus
/// tests, which run everywhere.
#[cfg(any(target_os = "macos", test))]
fn parse_css_color(text: &str) -> Option<gpui::Rgba> {
    let components = text.split_once('(')?.1.strip_suffix(')')?;
    let mut components = components.split(',').map(|component| component.trim());
    let channel = |component: Option<&str>| component?.parse::<f32>().ok();
    let r = channel(components.next())? / 255.;
    let g = channel(components.next())? / 255.;
    let b = channel(components.next())? / 255.;
    // CSS alpha is a 0..1 float; rgb() carries none.
    let a = match components.next() {
        Some(component) => component.parse::<f32>().ok()?,
        None => 1.,
    };
    Some(gpui::Rgba { r, g, b, a })
}

/// Spawns, once per process, the task that applies page background reports to
/// the engines' native views. Detached: it runs until the app quits
/// (the report channel is process-wide), and each report only touches the
/// engine it names, so a report arriving after its pane closed is dropped.
#[cfg(target_os = "macos")]
fn spawn_background_task(cx: &App) {
    use std::cell::Cell;
    thread_local! {
        static SPAWNED: Cell<bool> = const { Cell::new(false) };
    }
    if SPAWNED.with(|spawned| spawned.replace(true)) {
        return;
    }
    let Some(reports) = super::macos::take_background_receiver() else {
        return;
    };
    cx.spawn(async move |app| {
        while let Ok(report) = reports.recv().await {
            app.update(|cx| apply_background(report, cx));
        }
    })
    .detach();
}

/// Applies one page background report: the color becomes the
/// backdrop the native view paints where it has not caught up with its
/// element — resize and catch-up frames — instead of the window showing
/// through (`drawsBackground` is false). Reports for engines that are gone
/// and colors that do not parse are dropped silently.
#[cfg(target_os = "macos")]
fn apply_background(report: super::macos::BackgroundReport, cx: &mut App) {
    let view = with_registry(|registry| {
        registry.by_view_ptr(report.view).and_then(|engine| engine.native_view().cloned())
    });
    let Some(view) = view else {
        return;
    };
    let Some(color) = parse_css_color(&report.color) else {
        return;
    };
    view.set_background(color, cx);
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
    #[cfg(target_os = "macos")]
    spawn_background_task(cx);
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
        // Reserve the app-critical keys on the fresh view. A focused
        // native view sees keys before GPUI does; bindings for reserved
        // actions apply first and their keys never reach the page, so the
        // palette and the escape hatch keep working while the page has
        // keyboard focus. Every other key goes to the page first.
        if let Some(view) = engine.native_view() {
            view.reserve_action::<PaletteKey>();
            view.reserve_action::<EscapeHatchKey>();
        }
        engine.set_corner_radius(RADIUS.with(std::cell::Cell::get));
        // The initial URL applies to the fresh attachment only: re-renders
        // with the same pane key must not reload the page under the reader.
        // On a restored layout this url is the pane's last address, which
        // the web mod keeps.
        if let Some(url) = url
            && let Err(error) = engine.navigate(url)
        {
            tracing::warn!("webview({pane:?}): cannot navigate to {url:?}: {error:#}");
        }
    }
    // The handle renders through `NativeView::into_element`, which
    // tracks the view's own FocusHandle. GPUI hit-tests a click on the page
    // to this view and focuses that handle, so the page takes keyboard input
    // while focused; when focus moves back to a terminal (a click, pane
    // focus), no native view holds the focus and GPUI dispatches keys
    // normally again. Nothing extra is wired here — this comment records the
    // semantics the wiring relies on.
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
/// answers `None` and the element renders its placeholder.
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
    use gpui::Keystroke;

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
        assert_eq!(registry.panes().count(), 2);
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

    #[test]
    fn css_colors_parse_the_computed_style_forms() {
        let white = parse_css_color("rgb(255, 255, 255)").unwrap();
        assert_eq!(white, gpui::Rgba { r: 1., g: 1., b: 1., a: 1. });
        let dark = parse_css_color("rgb(32, 64, 96)").unwrap();
        assert_eq!(dark, gpui::Rgba { r: 32. / 255., g: 64. / 255., b: 96. / 255., a: 1. });
        let half = parse_css_color("rgba(0, 0, 0, 0.5)").unwrap();
        assert_eq!(half.a, 0.5);
        // Anything that is not a computed rgb()/rgba() form is dropped.
        assert_eq!(parse_css_color("transparent"), None);
        assert_eq!(parse_css_color("red"), None);
        assert_eq!(parse_css_color("rgb(1, 2)"), None);
        assert_eq!(parse_css_color("rgb(a, b, c)"), None);
        assert_eq!(parse_css_color(""), None);
    }

    fn binding(keystrokes: &str, action: Box<dyn gpui::Action>, os: OperatingSystem) -> KeyBinding {
        KeyBinding::load_with_dummy_mapper(
            keystrokes,
            action,
            Some(Rc::new(KeyBindingContextPredicate::Identifier("Herdr".into()))),
            false,
            None,
            os,
        )
        .unwrap()
    }

    fn binds(binding: &KeyBinding, keystrokes: &str, os: OperatingSystem) -> bool {
        let keystroke = Keystroke::parse_with_os(keystrokes, os).unwrap();
        binding.match_keystrokes(&[keystroke]) == Some(false)
    }

    #[test]
    fn critical_keys_reserve_the_escape_hatch_and_the_loaded_palette_chord() {
        let os = OperatingSystem::Mac;
        let bindings = vec![
            binding("cmd-shift-p", Box::new(ShellAction::new("app.palette")), os),
            binding("cmd-shift-t", Box::new(ShellAction::new("tab.new")), os),
        ];
        let reserved = critical_key_bindings(&bindings, os);
        // The escape hatch is always reserved, on its fixed chord.
        let hatch = reserved
            .iter()
            .find(|b| b.action().as_any().downcast_ref::<EscapeHatchKey>().is_some())
            .expect("the escape hatch binding");
        assert!(binds(hatch, crate::keys::ESCAPE_HATCH, os));
        // The palette chord follows the loaded binding, under its own type.
        let palette = reserved
            .iter()
            .find(|b| b.action().as_any().downcast_ref::<PaletteKey>().is_some())
            .expect("the palette binding");
        assert!(binds(palette, "cmd-shift-p", os));
        // Nothing else is reserved: tab.new's chord stays the page's.
        assert_eq!(reserved.len(), 2);
    }

    #[test]
    fn critical_keys_follow_a_rebound_palette_and_skip_an_unbound_one() {
        let os = OperatingSystem::Mac;
        let rebound = vec![binding("cmd-p", Box::new(ShellAction::new("app.palette")), os)];
        let reserved = critical_key_bindings(&rebound, os);
        let palette = reserved
            .iter()
            .find(|b| b.action().as_any().downcast_ref::<PaletteKey>().is_some())
            .expect("the palette binding follows the rebind");
        assert!(binds(palette, "cmd-p", os));
        // No palette binding in the loaded keys: only the escape hatch.
        let reserved = critical_key_bindings(&[], os);
        assert_eq!(reserved.len(), 1);
        assert!(reserved[0].action().as_any().downcast_ref::<EscapeHatchKey>().is_some());
    }

    #[test]
    fn critical_keys_accept_the_object_form_of_the_palette_binding() {
        let os = OperatingSystem::Mac;
        let object = binding(
            "cmd-shift-p",
            Box::new(crate::keys::CommandBinding {
                value: serde_json::json!({ "command": "app.palette" }).as_object().unwrap().clone(),
            }),
            os,
        );
        let reserved = critical_key_bindings(&[object], os);
        assert!(
            reserved.iter().any(|b| b.action().as_any().downcast_ref::<PaletteKey>().is_some()),
            "the object form is reserved too"
        );
    }

    #[test]
    fn remove_drops_a_panes_engine_and_answers_whether_one_was_there() {
        // A unique key: the registry is thread-local, shared by the tests on
        // whatever thread they run.
        let pane = format!("test-remove-{}", std::process::id());
        with_registry(|registry| registry.insert(pane.clone(), Box::new(StubEngine)));
        assert!(with_registry(|registry| registry.contains(&pane)));
        assert!(remove(&pane));
        assert!(!with_registry(|registry| registry.contains(&pane)));
        assert!(!remove(&pane), "a second removal answers false");
    }
}
