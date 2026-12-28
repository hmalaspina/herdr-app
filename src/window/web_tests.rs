// Web pane tests that need a window (included into window.rs's tests).

#[test]
fn web_commands_default_to_the_focused_pane_unless_one_is_passed() {
    use serde_json::json;
    for name in ["web.open", "web.navigate", "web.back", "web.forward", "web.reload", "web.external", "web.eval", "web.click", "web.screenshot", "web.state", "web.cookies.import"] {
        assert!(super::needs_model_pane(name, &json!({})), "{name}");
        assert!(super::needs_model_pane(name, &json!({"pane": null})), "{name}");
        assert!(!super::needs_model_pane(name, &json!({"pane": "explicit-pane"})), "{name}");
    }
}

/// A web engine stub with a fixed view address and page, to drive the page
/// notes without a web view.
struct PageEngine {
    view: usize,
    page: crate::web::WebViewState,
}

impl crate::web::WebEngine for PageEngine {
    fn attach(&mut self, _: &mut gpui::Window, _: &mut gpui::App) -> anyhow::Result<gpui::NativeView> {
        anyhow::bail!("no window in tests")
    }
    fn native_view(&self) -> Option<&gpui::NativeView> {
        None
    }
    fn view_ptr(&self) -> Option<usize> {
        Some(self.view)
    }
    fn navigate(&mut self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn go_back(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn go_forward(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn reload(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn state(&self) -> crate::web::WebViewState {
        self.page.clone()
    }
    fn evaluate_js(&mut self, _: &str) -> anyhow::Result<async_channel::Receiver<anyhow::Result<String>>> {
        anyhow::bail!("no web view in tests")
    }
    fn screenshot_png(&mut self) -> anyhow::Result<async_channel::Receiver<anyhow::Result<Vec<u8>>>> {
        anyhow::bail!("no web view in tests")
    }
    fn set_cookies(&mut self, _: &[crate::web::Cookie]) -> anyhow::Result<async_channel::Receiver<anyhow::Result<()>>> {
        anyhow::bail!("no web view in tests")
    }
}

#[test]
fn web_page_notes_reach_the_model() {
    in_own_process("web_page_notes");
}

/// In the process `in_own_process` started (the page channel is taken once
/// per process): a page note reaches the model through the window's task,
/// and the engine goes once its pane is gone.
#[gpui::test]
fn web_page_notes(cx: &mut gpui::TestAppContext) {
    use crate::layout::{Axis, Content, Node};
    use crate::model::Tab;
    if !running_alone("web_page_notes") {
        return;
    }
    let (view, cx) = open_window(cx, "unused", "export default () => null;", serde_json::json!({ "id": "test", "type": "row", "children": [] }));
    let page = crate::web::WebViewState { url: "https://www.reddit.com/r/x".into(), title: "r/x".into(), loading: false, can_go_back: true, can_go_forward: false };
    cx.update(|window, cx| view.update(cx, |this, cx| {
        let web = Node::block("p-web", Content::Mod { name: "web".into(), props: serde_json::json!({}) });
        let term = crate::model::pane("p-term", "t1");
        let mut tab = Tab::with_pane("tb1", "", term.clone());
        tab.root = Node::container("tb1", Axis::Row, vec![web, term]);
        this.model.add_space("sp1", "", "/tmp", tab);
        crate::web::integrate::with_registry(|registry| {
            registry.insert("p-web".to_owned(), Box::new(PageEngine { view: 0x1000, page: page.clone() }));
        });
        this.sync(window, cx);
    }));
    // An in-page link click, say: the view posts a note.
    crate::web::page_sender().try_send(crate::web::PageNote { view: 0x1000, focus: false, link: None }).unwrap();
    cx.run_until_parked();
    cx.update(|window, cx| view.update(cx, |this, cx| {
        let node = this.model.tab("tb1").unwrap().root.find("p-web").unwrap();
        let Some(Content::Mod { props, .. }) = node.content() else { panic!("web pane") };
        assert_eq!(props, &serde_json::json!({ "pane": "p-web" }), "the pane learned its id; the page stays out of its props");
        let entry = this.web_entry(node, serde_json::json!({}));
        assert_eq!(entry["url"], serde_json::json!("https://www.reddit.com/r/x"), "the window's task applied the note");
        assert_eq!((entry["title"].as_str(), entry["web"]["back"].as_bool()), (Some("r/x"), Some(true)));
        // The pane closes: its engine goes with it at the next sync.
        this.model.remove_pane("p-web");
        this.sync(window, cx);
    }));
    assert!(!crate::web::integrate::with_registry(|registry| registry.contains("p-web")), "the closed pane's engine is dropped");
}
