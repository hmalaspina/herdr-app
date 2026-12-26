// HERDR: embedded native web view. The engine — a live platform web view —
// belongs to the host, which keeps one per pane key and lends the shell its
// `NativeView` through the installed provider (crate::runtime); this module
// only resolves the retained record and renders what the host answers.
use std::rc::Rc;

use gpui::{
    AnyElement, App, InteractiveElement as _, IntoElement as _, Refineable as _, StyleRefinement,
    Styled as _, Window, div,
};

use crate::{
    engine::ShellRuntime,
    entities::EntityHandle,
    materialize::{Behavior, warn_unhonoured_a11y},
};

pub(in crate::materialize) fn webview(
    runtime: &Rc<ShellRuntime>,
    handle: EntityHandle,
    refinement: StyleRefinement,
    behavior: Behavior,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    warn_unhonoured_a11y(&behavior, "webview", &[]);
    // Cloned out so the store borrow ends before the host provider runs: the
    // provider calls back into GPUI, and nothing here may hold a borrow across
    // that call.
    let resolved = runtime.entities().web_view(handle);
    let Some((pane, url)) = resolved else {
        tracing::error!("webview handle {handle} is no longer live");
        return div().into_any_element();
    };
    let view =
        crate::runtime::web_view_provider().and_then(|provide| provide(&pane, url.as_deref(), window, cx));
    match view {
        Some(native_view) => {
            // The handle-based identity keeps the element stable across
            // snapshot rebuilds and sibling reordering, the way the editor's
            // is; the view itself stays attached through the host's engine.
            let mut element = native_view
                .into_element()
                .id(gpui::ElementId::NamedInteger("gpui-shell-webview".into(), handle));
            element.style().refine(&refinement);
            element.into_any_element()
        }
        None => {
            // No provider installed (headless runs, `herdr-app check`) or the
            // host could not attach a view. Render an empty placeholder rather
            // than failing the frame. The host logs its own attach errors, and
            // this stays below WARN on purpose: headless suites fail on shell
            // warnings, and a mod checked without a window must still pass.
            tracing::info!(
                "webview({pane:?}) renders no native view: the host provided none"
            );
            let mut placeholder = div();
            placeholder.style().refine(&refinement);
            placeholder.into_any_element()
        }
    }
}
