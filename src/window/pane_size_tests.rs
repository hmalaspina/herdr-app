#[test]
fn a_pane_hidden_before_first_paint_still_attaches() {
    in_own_process("unpainted_hidden_pane");
}

#[gpui::test]
fn unpainted_hidden_pane(cx: &mut gpui::TestAppContext) {
    if !running_alone("unpainted_hidden_pane") { return; }
    let plain = serde_json::json!({"id": "context", "type": "block", "content": {"tab": "active"}});
    let (view, cx) = open_window(cx, "size-probe", "export default () => null;", plain);
    view.update_in(cx, |this, window, cx| {
        this.folders.retain(|id, _| id == "size-probe");
        this.model = crate::model::Model::default();
        let mut tab = super::Tab::new("tab", "", "a", "probe-a");
        tab.root.split("a", super::Axis::Row, crate::model::pane("b", "probe-b"), "split".into());
        this.model.add_space("space", "test", "/", tab);
        this.sync(window, cx);
        assert!(!this.terms["b"].view.read(cx).lost);
        this.model.tab_mut("tab").unwrap().zoomed = Some("a".into());
        this.sync(window, cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(std::time::Duration::from_millis(100));
    cx.run_until_parked();
    assert!(view.update(cx, |this, cx| this.terms["b"].view.read(cx).lost),
        "the hidden pane must attempt to attach without ever being painted");
}

#[test]
fn a_covered_pane_attaches_without_painting() {
    in_own_process("covered_pane_deadline");
}

#[gpui::test]
fn covered_pane_deadline(cx: &mut gpui::TestAppContext) {
    if !running_alone("covered_pane_deadline") { return; }
    let plain = serde_json::json!({"id": "context", "type": "block", "content": {"tab": "active"}});
    let (view, cx) = open_window(cx, "size-probe", "export default () => null;", plain);
    view.update_in(cx, |this, window, cx| {
        this.folders.retain(|id, _| id == "size-probe");
        this.model = crate::model::Model::default();
        this.model.add_space("space", "test", "/", super::Tab::new("tab", "", "a", "probe-a"));
        this.sync(window, cx);
        this.live.insert("replacement".into(), serde_json::json!({"state": "live"}));
        this.swapped.insert("a".into(), "replacement".into());
        this.sync(window, cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(std::time::Duration::from_millis(100));
    cx.run_until_parked();
    assert!(view.update(cx, |this, cx| this.terms["a"].view.read(cx).lost),
        "a covered original pane must still attempt to attach");
}

#[test]
fn an_agent_only_layout_fits_its_pane_before_attaching() {
    in_own_process("agent_only_first_fit");
}

#[gpui::test]
fn agent_only_first_fit(cx: &mut gpui::TestAppContext) {
    if !running_alone("agent_only_first_fit") { return; }
    let layout = serde_json::json!({"id": "agent", "type": "block", "content": {"agent": "focused"}});
    let (view, cx) = open_window(cx, "size-probe", "export default () => null;", layout);
    view.update_in(cx, |this, window, cx| {
        this.folders.retain(|id, _| id == "size-probe");
        this.model = crate::model::Model::default();
        this.model.add_space("space", "test", "/", super::Tab::new("tab", "", "a", "probe-a"));
        this.live.insert("probe-a".into(), serde_json::json!({"state": "live"}));
        this.agent = Some("probe-a".into());
        this.sync(window, cx);
        assert!(!this.terms["a"].view.read(cx).lost);
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
    view.update(cx, |this, cx| {
        let terminal = this.terms["a"].view.read(cx);
        assert!(terminal.lost, "the drawn agent pane must attach before the deadline");
        assert_ne!(terminal.dimensions(), (120, 40), "replay must use agent-block layout");
    });
}

#[test]
fn initial_pane_size_matches_the_rendered_terminal() {
    in_own_process("initial_pane_size");
}

#[gpui::test]
fn initial_pane_size(cx: &mut gpui::TestAppContext) {
    use serde_json::json;
    use super::Axis::{Column, Row};
    if !running_alone("initial_pane_size") { return; }
    let plain = json!({"id": "context", "type": "block", "content": {"tab": "active"}});
    let framed = json!({"id": "context", "type": "block", "padding": [8, 10],
        "border": {"width": 1, "color": "border"},
        "content": {"tab": "active", "pane": {
            "gap": 6, "border": {"width": 2, "color": "border"},
            "header": {"height": 23, "content": {"mod": "size-probe"}}
        }}
    });
    let main: serde_json::Value = serde_json::from_str(include_str!("../../defaults/layouts/main.json")).unwrap();
    let (view, cx) = open_window(cx, "size-probe", "export default () => null;", plain.clone());
    for (label, layout, steps) in [
        ("lone", plain.clone(), vec![]),
        ("right", plain.clone(), vec![Row]),
        ("down", plain.clone(), vec![Column]),
        ("nested", plain.clone(), vec![Row, Column, Row]),
        ("constrained-max", plain.clone(), vec![Row]),
        ("constrained-min", plain.clone(), vec![Row]),
        ("constrained-mixed", plain.clone(), vec![Row, Row]),
        ("thick-border", json!({"id": "context", "type": "block", "padding": [8, 10],
            "border": {"width": 20, "color": "border"}, "content": {"tab": "active"}}), vec![Row]),
        ("headers-padding", framed, vec![Row, Column]),
        ("main-right", main.clone(), vec![Row]),
        ("main-down", main.clone(), vec![Column]),
        ("main-nested", main, vec![Row, Column, Row]),
    ] {
        let mut root = crate::model::pane("a", "probe-a");
        let mut target = "a".to_owned();
        for (i, &axis) in steps.iter().enumerate().take(steps.len().saturating_sub(1)) {
            let next = format!("p{i}");
            root.split(&target, axis, crate::model::pane(&next, &format!("probe-{next}")), format!("s{i}"));
            target = next;
        }
        view.update_in(cx, |this, window, cx| {
            this.folders.retain(|id, _| id == "size-probe");
            this.chrome = serde_json::from_value(layout).unwrap();
            this.bounds.borrow_mut().clear();
            this.model = crate::model::Model::default();
            let mut tab = super::Tab::new("tab", "", "a", "probe-a");
            tab.root = root.clone();
            tab.focus(&target);
            this.model.add_space("space", "test", "/", tab);
            this.sync(window, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        if let Some(&axis) = steps.last() {
            root.split(&target, axis, crate::model::pane("new", "probe-new"), "last".into());
            target = "new".into();
        }
        match label {
            "constrained-max" => root.find_mut("a").unwrap().max = Some(100.0),
            "constrained-min" => root.find_mut("a").unwrap().min = Some(1000.0),
            "constrained-mixed" => {
                root.find_mut("a").unwrap().min = Some(1100.0);
                root.find_mut("p0").unwrap().max = Some(100.0);
            }
            _ => {}
        }
        let predicted = view.update_in(cx, |this, window, _| this.initial_size(&root, &target, window)).expect(label);
        view.update_in(cx, |this, window, cx| {
            let tab = &mut this.model.spaces[0].tabs[0];
            tab.root = root.clone();
            tab.focus(&target);
            this.sync(window, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let actual = view.update(cx, |this, cx| this.terms[&target].view.read(cx).dimensions());
        let delta = (predicted.0.abs_diff(actual.0), predicted.1.abs_diff(actual.1));
        eprintln!("{label}: initial {predicted:?}, rendered {actual:?}, delta {delta:?} cells");
        assert_eq!(predicted, actual, "{label}: initial size must match the rendered grid exactly");
    }
}

#[test]
fn hidden_tabs_follow_the_window() {
    in_own_process("hidden_tabs_follow");
}

#[gpui::test]
fn hidden_tabs_follow(cx: &mut gpui::TestAppContext) {
    use gpui::{px, size};
    if !running_alone("hidden_tabs_follow") { return; }
    let mut main: serde_json::Value = serde_json::from_str(include_str!("../../defaults/layouts/main.json")).unwrap();
    main["options"] = serde_json::json!({"gap":{"kind":"switch","label":"Wide gap","default":false,
        "set":{"on":{"main":{"content":{"pane":{"gap":120}}}}}}});
    main["children"].as_array_mut().unwrap().push(serde_json::json!({
        "id":"click-target","type":"block","hidden":true,"size":{"px":0},"content":{"mod":"size-probe"}
    }));
    let (view, cx) = open_window(cx, "size-probe", "export default () => null;", main);
    // Tab "a" has two panes side by side; tab "b" is the one shown.
    let mut root = crate::model::pane("a", "probe-a");
    root.split("a", super::Axis::Row, crate::model::pane("a2", "probe-a2"), "s".into());
    view.update_in(cx, |this, window, cx| {
        this.folders.retain(|id, _| id == "size-probe");
        this.model = crate::model::Model::default();
        let mut tab = super::Tab::new("ta", "", "a", "probe-a");
        tab.root = root;
        tab.focus("a2");
        this.model.add_space("space", "test", "/", tab);
        this.model.add_tab("space", super::Tab::new("tb", "", "b", "probe-b"));
        this.sync(window, cx);
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let dims = |cx: &mut gpui::VisualTestContext| view.update(cx, |this, cx| ["a", "a2"].map(|p| this.terms[p].view.read(cx).dimensions()));
    let before = dims(cx);
    cx.simulate_resize(size(px(1400.0), px(900.0)));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    // The first tick after a change waits for the window to settle; the second sizes them.
    view.update_in(cx, |this, window, cx| this.fit_hidden_tabs(window, cx));
    assert_eq!(dims(cx), before, "a tick right after a change must leave hidden tabs alone");
    view.update_in(cx, |this, window, cx| this.fit_hidden_tabs(window, cx));
    let fitted = dims(cx);
    eprintln!("hidden tab: {before:?} before the window grew, {fitted:?} once it settled");
    assert_ne!(fitted, before, "a settled window must size the hidden tab's terminals");
    view.update_in(cx, |this, window, cx| {
        let root = &this.model.tab_of("a").unwrap().root;
        let before_click = this.initial_size(root, "a", window).unwrap();
        this.run("layout.show", serde_json::json!({"id":"click-target"}), window, cx);
        let root = &this.model.tab_of("a").unwrap().root;
        assert_eq!(this.initial_size(root, "a", window), Some(before_click));
    });

    let settings = crate::settings::path();
    std::fs::write(&settings, r#"{"layouts":{"test":{"gap":true}}}"#).unwrap();
    view.update_in(cx, |this, window, cx| {
        this.watched.settings = None;
        this.reload_config(window, cx);
        let root = &this.model.tab_of("a").unwrap().root;
        assert!(this.initial_size(root, "a", window).is_none(), "a new style cannot use old context bounds");
        this.fit_hidden_tabs(window, cx);
    });
    assert_eq!(dims(cx), fitted);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    view.update_in(cx, |this, window, cx| this.fit_hidden_tabs(window, cx));
    assert_eq!(dims(cx), fitted, "the first measured tick must wait");
    view.update_in(cx, |this, window, cx| this.fit_hidden_tabs(window, cx));
    let with_gap = dims(cx);
    assert!(with_gap.iter().zip(fitted).all(|(after, before)| after.0 < before.0 && after.1 == before.1));
    // Shown, the panes draw with the size they were given: nothing changes.
    view.update_in(cx, |this, window, cx| {
        this.model.select_tab("ta");
        this.sync(window, cx);
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert_eq!(dims(cx), with_gap, "hidden tabs must have been sized as their panes draw them");
}

#[test]
fn a_web_pane_frame_mounts_no_header_row() {
    in_own_process("web_pane_no_header");
}

#[gpui::test]
fn web_pane_no_header(cx: &mut gpui::TestAppContext) {
    use gpui::{px, size, Background};
    use serde_json::json;
    if !running_alone("web_pane_no_header") { return; }
    // A framed tab whose pane frame fixes a 32px header row held by a green probe mod.
    let layout = json!({"id": "context", "type": "block", "content": {"tab": "active", "pane": {
        "header": {"height": 32, "content": {"mod": "header-probe"}}
    }}});
    let probe = "import { View, div } from 'gpui-kit'; export default class Probe extends View { render() { return div().size_full().bg('#00ff00'); } }";
    let (view, cx) = open_window(cx, "header-probe", probe, layout);
    // The pane content mod named "web" paints red: the gate keys on the mod name, so
    // this probe stands in for the shipped web panel. Its folder is scanned already
    // (the shipped defaults), and copies read main.js when they load — after this
    // overwrite, like the settings test rewrites frame/settings.
    let web_folder = crate::mods::app_dir().join("mods").join("web");
    std::fs::write(web_folder.join("main.js"), "import { View, div } from 'gpui-kit'; export default class Web extends View { render() { return div().size_full().bg('#ff0000'); } }").unwrap();
    view.update_in(cx, |this, window, cx| {
        this.folders.retain(|id, _| id == "header-probe" || id == "web");
        this.model = crate::model::Model::default();
        let web = crate::layout::Node::block("p-web", crate::layout::Content::Mod { name: "web".into(), props: json!({}) });
        let mut tab = super::Tab::new("tab", "", "p-term", "probe-t");
        tab.root = crate::layout::Node::container("tab", super::Axis::Row, vec![web, crate::model::pane("p-term", "probe-t")]);
        this.model.add_space("space", "test", "/", tab);
        this.sync(window, cx);
    });
    cx.simulate_resize(size(px(800.), px(600.)));
    // Let the mod copies load, then draw until the frame is painted.
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }
    cx.run_until_parked();

    // No header copy is created for the web pane; the terminal pane keeps its own.
    view.update(cx, |this, _| {
        assert!(this.copies.contains_key("p-term#frame"), "the terminal pane keeps its header copy");
        assert!(!this.copies.contains_key("p-web#frame"), "a web pane gets no header copy");
    });

    // Painted output: the green header row exists only over the terminal pane, 32px
    // tall at its top; the red web content fills its whole pane from the very top —
    // no empty band between the tab area and the web panel's own toolbar.
    let (scale, web, term, quads) = cx.update(|window, cx| {
        (
            window.scale_factor(),
            view.read(cx).bounds.borrow().get("p-web").copied(),
            view.read(cx).bounds.borrow().get("p-term").copied(),
            window.painted_quads(),
        )
    });
    let (web, term) = (web.expect("web pane bounds"), term.expect("terminal pane bounds"));
    let green: Background = gpui::rgb(0x00ff00).into();
    let red: Background = gpui::rgb(0xff0000).into();
    let greens: Vec<_> = quads.iter().filter(|q| q.background == green).collect();
    assert!(!greens.is_empty(), "the terminal pane's header row is painted: {quads:?}");
    for q in &greens {
        let x = q.bounds.center().x.as_f32();
        let (left, right) = (f32::from(term.origin.x) * scale, f32::from(term.origin.x + term.size.width) * scale);
        assert!(x >= left && x <= right, "no header row may be painted over the web pane: {q:?}");
        assert_eq!(q.bounds.size.height.as_f32(), 32. * scale, "the terminal header keeps its 32px height: {q:?}");
    }
    let reds: Vec<_> = quads.iter().filter(|q| q.background == red).collect();
    assert!(!reds.is_empty(), "the web content is painted: {quads:?}");
    for q in &reds {
        assert_eq!(q.bounds.origin.y.as_f32(), f32::from(web.origin.y) * scale, "no empty band above the web content: {q:?}");
        assert_eq!(q.bounds.size.height.as_f32(), f32::from(web.size.height) * scale, "the web content takes the whole pane height: {q:?}");
    }
}
