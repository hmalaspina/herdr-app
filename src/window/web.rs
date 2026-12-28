//! Web panes, the window's side: the `web.*` commands, what `panes()` says
//! about a web pane, the page notes that keep it current, and dropping the
//! engines of panes that are gone. The engines themselves live in
//! `crate::web::integrate`'s registry, keyed by pane id; the shipped `web`
//! mod renders them.
//!
//! `window.rs` reaches this module through a handful of one-line hooks, so
//! the feature stays a small, separate patch: `web_dispatch` for every
//! `web.*` name, `WebState::park`/`unpark` around a command, `web_entry` for
//! a mod pane's `panes()` entry, `web_prune` when the model syncs,
//! `web_listen` once at startup, and `root` on the window's root element.
//!
//! What a page shows changes all the time, so it never goes into the pane's
//! mod props (a props change remounts the mod): the window keeps it in
//! [`WebState`] and `panes()` reports it; the web mod saves each pane's last
//! address in its own shared storage to reopen there.

use super::*;
use crate::web::{WebEngine, WebViewState, integrate};

/// Where a link gesture goes when `web.json` doesn't say: Command click and
/// new windows split a web pane beside, Command Shift click opens the default
/// browser.
const LINKS: &[(&str, &str)] = &[
    ("cmd-click", "pane"),
    ("cmd-shift-click", "browser"),
    ("cmd-alt-click", "pane-down"),
    ("middle-click", "pane"),
    ("new-window", "pane"),
];

/// The action `web.json`'s `links` gives a gesture (`pane`, `pane-down`,
/// `tab`, `browser`, `here` or `none`), else the default in [`LINKS`].
fn link_action(config: &str, gesture: &str) -> String {
    serde_json::from_str::<Value>(config)
        .ok()
        .and_then(|config| config.get("links")?.get(gesture)?.as_str().map(str::to_owned))
        .or_else(|| LINKS.iter().find(|(g, _)| *g == gesture).map(|(_, action)| (*action).to_owned()))
        .unwrap_or_else(|| "pane".to_owned())
}

/// The tinted globe a web pane shows where a terminal shows its program.
const GLOBE: &str = "mods/web/globe.svg";

/// The window's web state, beside the model.
#[derive(Default)]
pub(super) struct WebState {
    /// The control socket's reply channel, parked here while a `web.*`
    /// command runs: the asynchronous commands (eval, click, screenshot,
    /// cookie import) take it and answer from their task; the others leave it
    /// and [`WebState::unpark`] hands it back to the caller.
    reply: Option<std::sync::mpsc::Sender<Value>>,
    /// Panes with a cookie import in flight: nothing navigates there until it
    /// landed, so the cookies are in the store before the page asks for them.
    imports: HashSet<String>,
    /// The last state each pane's page reported. Not persisted: history and
    /// loading start over with the engine.
    pages: HashMap<String, WebViewState>,
    /// Registry keys that were panes of the model, so an engine is dropped
    /// once its pane is gone (and only engines that ever had a pane).
    panes: HashSet<String>,
}

impl WebState {
    /// Before a command: a `web.*` command may answer later, so it gets the
    /// caller's reply channel.
    pub(super) fn park(&mut self, name: &str, reply: &mut Option<std::sync::mpsc::Sender<Value>>) {
        if name.starts_with("web.") {
            self.reply = reply.take();
        }
    }

    /// After a command: the channel goes back unless a task took it.
    pub(super) fn unpark(&mut self, reply: &mut Option<std::sync::mpsc::Sender<Value>>) {
        if let Some(taken) = self.reply.take() {
            *reply = Some(taken);
        }
    }
}

impl AppWindow {
    /// Spawns, once, the task that applies page notes (navigations, title
    /// changes) to the model.
    pub(super) fn web_listen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(notes) = crate::web::take_page_receiver() else { return };
        self._tasks.push(cx.spawn_in(window, async move |this, cx| {
            while let Ok(note) = notes.recv().await {
                let changed = this.update_in(cx, |this, window, cx| match note.link {
                    Some(link) => this.web_link(note.view, link, window, cx),
                    None if note.focus => this.web_clicked(note.view, window, cx),
                    None => this.web_page_changed(note.view, window, cx),
                });
                if changed.is_err() {
                    break;
                }
            }
        }));
    }

    /// A web view says its page changed: read its state and keep it for
    /// `panes()`.
    fn web_page_changed(&mut self, view: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((pane, state)) = integrate::with_registry(|registry| {
            let pane = registry.pane_by_view_ptr(view)?.to_owned();
            let state = registry.get_mut(&pane)?.state();
            Some((pane, state))
        }) else {
            return;
        };
        if self.web.pages.get(&pane) != Some(&state) {
            self.web.pages.insert(pane, state);
            self.sync(window, cx);
        }
    }

    /// The person clicked in a page: its pane becomes the focused one, as a
    /// click on any mod pane does (the native view took the click, so the
    /// pane's own mouse handler never ran).
    fn web_clicked(&mut self, view: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((pane, native)) = integrate::with_registry(|registry| {
            let pane = registry.pane_by_view_ptr(view)?.to_owned();
            let native = registry.get_mut(&pane)?.native_view().cloned();
            Some((pane, native))
        }) else {
            return;
        };
        // Normally GPUI already moved the keyboard to the view; if not, the
        // window would hand it back to the terminal that had it.
        if let Some(native) = native {
            let handle = gpui::Focusable::focus_handle(&native, cx);
            if !handle.is_focused(window) {
                window.focus(&handle, cx);
            }
        }
        let focused = self.focused_pane.as_deref() == Some(pane.as_str()) && self.model.focused_pane().as_deref() == Some(pane.as_str());
        if !focused && self.model.tab_of(&pane).is_some() {
            self.model.focus_pane(&pane);
            self.focused_pane = Some(pane);
            self.publish(cx);
            self.save();
            cx.notify();
        }
    }

    /// A page left a link to the app (a Command click, a middle click, a new
    /// window): open it where `web.json` says for that gesture.
    fn web_link(&mut self, view: usize, link: crate::web::Link, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pane) = integrate::with_registry(|registry| registry.pane_by_view_ptr(view).map(str::to_owned)) else { return };
        let action = link_action(&std::fs::read_to_string(file("web.json")).unwrap_or_default(), &link.gesture);
        let url = link.url;
        let (name, args) = match action.as_str() {
            "none" => return,
            "browser" => return crate::links::open(&crate::links::Target::Url(url)),
            "here" => ("web.navigate", json!({ "pane": pane, "url": url })),
            "pane-down" => ("web.open", json!({ "pane": pane, "url": url, "direction": "down", "new": true })),
            "tab" => ("tab.new", json!({ "mod": "web", "props": { "url": url } })),
            _ => ("web.open", json!({ "pane": pane, "url": url, "new": true })),
        };
        let r = self.run_as(name, args, false, window, cx);
        if let Some(error) = r.get("error").and_then(Value::as_str) {
            tracing::warn!("web link {}: {error}", link.gesture);
        }
    }

    /// Before the model's mods mount: tells each web pane its id (props
    /// `pane`, so its web view knows which engine is its own), and drops the
    /// engines of panes that left the model (closed with their pane, tab or
    /// space); their native views detach with them.
    pub(super) fn web_prune(&mut self) {
        // Inside the pane frame's rounded border, so the page keeps its corners.
        let radius = self.pane_frame().map_or(0., |frame| {
            let border = frame.style.border.as_ref().map_or(0., |line| line.width);
            (f32::from(settings::z(frame.style.radius.unwrap_or(0.))) - f32::from(settings::z(border))).max(0.)
        });
        integrate::set_corner_radius(radius);
        for tab in self.model.spaces.iter_mut().flat_map(|space| space.tabs.iter_mut()) {
            claim(&mut tab.root);
        }
        let keys = integrate::with_registry(|registry| registry.panes().map(str::to_owned).collect::<Vec<_>>());
        for key in keys {
            if self.model.tab_of(&key).is_some() {
                self.web.panes.insert(key);
            } else if self.web.panes.remove(&key) {
                integrate::remove(&key);
                self.web.pages.remove(&key);
                self.web.imports.remove(&key);
            }
        }
    }

    /// A mod pane's `panes()` entry, with what a web pane shows (see [`entry`]).
    pub(super) fn web_entry(&self, p: &Node, entry: Value) -> Value {
        self::entry(p, self.web.pages.get(&p.id), entry)
    }

    /// The pane a web command acts on: the explicit `pane`, else the focused one.
    fn web_pane(&self, a: &Value) -> Result<String, String> {
        Self::owned(a, "pane").or_else(|| self.model.focused_pane()).ok_or_else(|| "no pane: focus one or pass pane".to_owned())
    }

    /// Runs `f` with the pane's engine, on the main thread. Errors when no web
    /// view has been shown there yet. The borrow never crosses an await:
    /// callers take a receiver out and await it after this returns.
    fn with_web_engine<R>(pane: &str, f: impl FnOnce(&mut (dyn WebEngine + 'static)) -> R) -> Result<R, String> {
        integrate::with_registry(|registry| {
            registry.get_mut(pane).map(f).ok_or_else(|| format!("pane {pane:?} has no web engine: open one with web.open"))
        })
    }

    /// Whether the pane shows the shipped web mod.
    fn pane_hosts_web(&self, pane: &str) -> bool {
        self.model
            .tab_of(pane)
            .and_then(|tab| tab.root.find(pane))
            .and_then(Node::content)
            .is_some_and(|content| matches!(content, Content::Mod { name, .. } if name == "web"))
    }

    fn web_importing(&self, pane: &str) -> Result<(), String> {
        if self.web.imports.contains(pane) {
            return Err(format!("a cookie import is running in pane {pane:?}: wait for web.cookies.import to finish before navigating"));
        }
        Ok(())
    }

    /// Delivers an asynchronous web command's outcome: to the `herdr-app do`
    /// caller when one waits, or as an error toast when a person ran it.
    fn web_deliver(&mut self, name: &str, reply: Option<std::sync::mpsc::Sender<Value>>, result: Result<Value, String>, window: &mut Window, cx: &mut Context<Self>) {
        match (reply, result) {
            (Some(reply), result) => {
                let _ = reply.send(result.unwrap_or_else(|error| json!({ "error": error })));
            }
            (None, Ok(_)) => {}
            (None, Err(error)) => self.command_error(name, &error, window, cx),
        }
    }

    /// Awaits a web view's answer in a task and delivers the mapped result.
    fn web_await<T: 'static>(
        &mut self,
        name: &str,
        receiver: async_channel::Receiver<anyhow::Result<T>>,
        map: impl AsyncFnOnce(T, &mut AsyncWindowContext) -> Result<Value, String> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let reply = self.web.reply.take();
        let name = name.to_owned();
        cx.spawn_in(window, async move |this, cx| {
            let result = match receiver.recv().await {
                Ok(Ok(value)) => map(value, cx).await,
                Ok(Err(error)) => Err(format!("{error:#}")),
                Err(error) => Err(format!("the web view answered on a closed channel: {error}")),
            };
            let _ = this.update_in(cx, |this, window, cx| this.web_deliver(&name, reply, result, window, cx));
        })
        .detach();
    }

    /// Every `web.*` command. Errors go through `fail`, like the others.
    pub(super) fn web_dispatch(&mut self, name: &str, a: &Value, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = self.web_command(name, a, window, cx) {
            self.fail(error);
        }
    }

    fn web_command(&mut self, name: &str, a: &Value, window: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        if name == "web.open" {
            return self.web_open(a);
        }
        let pane = self.web_pane(a)?;
        match name {
            "web.navigate" => {
                let url = Self::arg(a, "url").ok_or("web.navigate needs url")?;
                let url = crate::web::normalize_url(url).ok_or("web.navigate url is empty")?;
                self.web_importing(&pane)?;
                Self::with_web_engine(&pane, |engine| engine.navigate(&url))?.map_err(|e| format!("{e:#}"))?;
                self.answer(Ok(json!({ "ok": true, "pane": pane, "url": url })));
            }
            "web.back" | "web.forward" | "web.reload" => {
                self.web_importing(&pane)?;
                Self::with_web_engine(&pane, |engine| match name {
                    "web.back" => engine.go_back(),
                    "web.forward" => engine.go_forward(),
                    _ => engine.reload(),
                })?
                .map_err(|e| format!("{e:#}"))?;
                self.answer(Ok(json!({ "ok": true, "pane": pane })));
            }
            "web.external" => {
                let url = self.web.pages.get(&pane).map(|page| page.url.clone()).filter(|url| !url.is_empty());
                let url = match url {
                    Some(url) => url,
                    None => Self::with_web_engine(&pane, |engine| engine.state().url)?,
                };
                if url.is_empty() {
                    return Err("web.external: the pane shows no page yet".to_owned());
                }
                crate::links::open(&crate::links::Target::Url(url.clone()));
                self.answer(Ok(json!({ "ok": true, "pane": pane, "url": url })));
            }
            "web.eval" | "web.click" => {
                let (js, selector) = if name == "web.eval" {
                    (Self::arg(a, "js").ok_or("web.eval needs js")?.to_owned(), None)
                } else {
                    let selector = Self::arg(a, "selector").ok_or("web.click needs selector")?;
                    (click_js(selector), Some(selector.to_owned()))
                };
                let receiver = Self::with_web_engine(&pane, |engine| engine.evaluate_js(&js))?.map_err(|e| format!("{e:#}"))?;
                self.web_await(
                    name,
                    receiver,
                    async move |result, _| match selector {
                        Some(selector) if result == "null" => Err(format!("no element matches selector {selector:?}")),
                        _ => Ok(json!({ "ok": true, "pane": pane, "result": result })),
                    },
                    window,
                    cx,
                );
            }
            "web.screenshot" => {
                let receiver = Self::with_web_engine(&pane, |engine| engine.screenshot_png())?.map_err(|e| format!("{e:#}"))?;
                let path = Self::owned(a, "path").unwrap_or_else(|| format!("herdr-web-{pane}.png"));
                let path = std::path::absolute(&path).map_err(|e| format!("cannot resolve the screenshot path: {e}"))?;
                self.web_await(
                    name,
                    receiver,
                    async move |bytes, cx| {
                        let display = path.to_string_lossy().into_owned();
                        // The write can be megabytes: off the main thread.
                        match cx.background_executor().spawn(async move { std::fs::write(&path, &bytes) }).await {
                            Ok(()) => Ok(json!({ "ok": true, "pane": pane, "path": display })),
                            Err(error) => Err(format!("cannot write {display}: {error}")),
                        }
                    },
                    window,
                    cx,
                );
            }
            "web.state" => {
                let state = Self::with_web_engine(&pane, |engine| engine.state())?;
                let mut value = serde_json::to_value(state).unwrap_or(Value::Null);
                if let Some(object) = value.as_object_mut() {
                    object.insert("pane".to_owned(), json!(pane));
                }
                self.answer(Ok(value));
            }
            "web.cookies.import" => self.web_import_cookies(pane, a, window, cx)?,
            other => return Err(format!("command {other:?} is listed but not handled")),
        }
        Ok(())
    }

    /// `web.open`: reuse the target pane when it already shows a web view
    /// (navigate it when a url is given, and focus it), else split it.
    fn web_open(&mut self, a: &Value) -> Result<(), String> {
        let axis = match Self::arg(a, "direction") {
            None | Some("right") => Axis::Row,
            Some("down") => Axis::Column,
            Some(other) => return Err(format!("web.open direction is \"right\" or \"down\", not {other:?}")),
        };
        let url = match Self::arg(a, "url") {
            Some(raw) => Some(crate::web::normalize_url(raw).ok_or("web.open url is empty")?),
            None => None,
        };
        let target = Self::owned(a, "pane").or_else(|| self.model.focused_pane()).ok_or("no pane to open a web view in: focus one or pass pane")?;
        if a.get("new").and_then(Value::as_bool) == Some(true) || !self.pane_hosts_web(&target) {
            let props = url.map_or_else(|| json!({}), |url| json!({ "url": url }));
            let r = self.split_mod(Some(target), axis, "web".to_owned(), props);
            self.answer(r);
            return Ok(());
        }
        self.web_importing(&target)?;
        if let Some(url) = url {
            match Self::with_web_engine(&target, |engine| engine.navigate(&url)) {
                Ok(result) => result.map_err(|e| format!("{e:#}"))?,
                // Not shown yet: the mod opens on its props' url.
                Err(_) => set_prop(&mut self.model, &target, "url", &url),
            }
        }
        self.model.focus_pane(&target);
        self.answer(Ok(json!({ "pane": target, "reused": true })));
        Ok(())
    }

    fn web_import_cookies(&mut self, pane: String, a: &Value, window: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        const LIST: &str = "web.cookies.import domains must be a string or a list of strings";
        let browser = browser(Self::arg(a, "browser").ok_or("web.cookies.import needs browser")?)?;
        let profile = Self::owned(a, "profile");
        let domains = match a.get("domains") {
            None | Some(Value::Null) => None,
            Some(Value::String(domain)) => Some(vec![domain.clone()]),
            Some(Value::Array(items)) => Some(items.iter().map(|item| item.as_str().map(str::to_owned).ok_or(LIST)).collect::<Result<_, _>>()?),
            Some(_) => return Err(LIST.to_owned()),
        };
        let from = match a.get("from") {
            None | Some(Value::Null) => None,
            Some(Value::String(from)) => Some(from.clone()),
            Some(_) => return Err("web.cookies.import from must be a string path".to_owned()),
        };
        // Fail now, before the read, when the pane has no engine.
        Self::with_web_engine(&pane, |_| ())?;
        if !self.web.imports.insert(pane.clone()) {
            return Err(format!("a cookie import is already running in pane {pane:?}"));
        }
        let opts = crate::web::cookies::ImportOptions { browser, profile, domains, from };
        let reply = self.web.reply.take();
        let name = "web.cookies.import";
        cx.spawn_in(window, async move |this, cx| {
            // The read does file I/O and can prompt for the Keychain: off the
            // main thread. The injection stays on the main thread, where the
            // engine lives, and no registry borrow crosses an await, so the
            // read, the set_cookies call and the awaited confirmation are
            // separate steps; the imports mark keeps navigation out meanwhile.
            let read = cx.background_executor().spawn(async move { crate::web::cookies::read_cookies(&opts) }).await;
            let result = match read {
                Ok(cookies) => {
                    let count = cookies.len();
                    let injected = this.update_in(cx, |_, _, _| Self::with_web_engine(&pane, |engine| engine.set_cookies(&cookies)));
                    match injected {
                        Ok(Ok(Ok(receiver))) => match receiver.recv().await {
                            Ok(Ok(())) => Ok(json!({ "ok": true, "pane": pane, "cookies": count })),
                            Ok(Err(error)) => Err(format!("cookie injection failed: {error:#}")),
                            Err(error) => Err(format!("the web view answered on a closed channel: {error}")),
                        },
                        Ok(Ok(Err(error))) => Err(format!("{error:#}")),
                        Ok(Err(error)) => Err(error),
                        Err(_) => Err("the window closed during the import".to_owned()),
                    }
                }
                Err(error) => Err(error),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.web.imports.remove(&pane);
                this.web_deliver(name, reply, result, window, cx);
            });
        })
        .detach();
        Ok(())
    }
}

/// The root element's listeners for the keys a focused web view reserves:
/// the palette and the escape hatch run their commands, whatever the page.
pub(super) fn root<E: InteractiveElement + ParentElement>(el: E, cx: &mut Context<AppWindow>) -> E {
    let this = cx.entity().downgrade();
    el.on_action(cx.listener(|this, _: &integrate::PaletteKey, w, cx| this.run_action("app.palette", w, cx)))
        .on_action(cx.listener(|this, _: &integrate::EscapeHatchKey, w, cx| this.run_action("app.reset", w, cx)))
        // A divider dragged over a page: the root's mouse-move listener only
        // runs while the root is hovered, and a web view blocks hover, so the
        // drag would stop at the page's edge. This follows it there too.
        .child(gpui::canvas(|_, _, _| (), move |_, (), window, _| {
            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                this.update(cx, |this, cx| {
                    if this.drag.is_none() {
                        return;
                    }
                    if ev.pressed_button != Some(MouseButton::Left) {
                        this.finish_divider_drag(window, cx);
                    } else {
                        this.drag_to(ev.position);
                        cx.notify();
                    }
                })
                .ok();
            });
        }).absolute().size_0())
}

/// A web pane's `panes()` entry: its address, the page title as its title,
/// and a globe "program" named after the site, so tab bars and pane headers
/// label it like a terminal without knowing about web panes. Other mods'
/// entries pass through unchanged.
fn entry(p: &Node, page: Option<&WebViewState>, mut entry: Value) -> Value {
    let Some(Content::Mod { name, props }) = p.content() else { return entry };
    if name != "web" {
        return entry;
    }
    let url = page.map(|s| s.url.as_str()).filter(|u| !u.is_empty()).or_else(|| props.get("url").and_then(Value::as_str));
    let title = page.map(|s| s.title.as_str()).filter(|t| !t.is_empty());
    let site = url.and_then(host);
    entry["url"] = json!(url);
    entry["title"] = json!(title.or(site).unwrap_or("Web"));
    entry["program"] = json!({
        "key": "web", "name": site.unwrap_or("Web"), "icon": GLOBE, "tint": true,
        "tile": null, "color": null, "shell": false, "agent": false,
    });
    entry["web"] = json!({
        "title": title,
        "loading": page.is_some_and(|s| s.loading),
        "back": page.is_some_and(|s| s.can_go_back),
        "forward": page.is_some_and(|s| s.can_go_forward),
    });
    entry
}

/// The JS `web.click` evaluates. A JSON string literal is a valid JS string
/// literal, so the selector embeds without escaping bugs. The page returns
/// null when nothing matches and "clicked" otherwise.
fn click_js(selector: &str) -> String {
    let selector = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_owned());
    format!("(() => {{ const el = document.querySelector({selector}); if (!el) return null; el.click(); return \"clicked\"; }})()")
}

/// Gives each web pane under `node` its own id in its props, once.
fn claim(node: &mut Node) {
    for child in node.children_mut().into_iter().flatten() {
        claim(child);
    }
    let id = node.id.clone();
    if let Kind::Block { content: Content::Mod { name, props } } = &mut node.kind
        && name == "web"
        && props.get("pane").and_then(Value::as_str) != Some(id.as_str())
    {
        if !props.is_object() {
            *props = json!({});
        }
        props["pane"] = json!(id);
    }
}

/// Sets one prop of a web pane (a no-op for a missing pane or another mod).
fn set_prop(model: &mut Model, pane: &str, key: &str, value: &str) {
    let node = model.spaces.iter_mut().flat_map(|space| space.tabs.iter_mut()).find_map(|tab| tab.root.find_mut(pane));
    if let Some(Kind::Block { content: Content::Mod { name, props } }) = node.map(|n| &mut n.kind)
        && name == "web"
    {
        if !props.is_object() {
            *props = json!({});
        }
        props[key] = json!(value);
    }
}

/// The bare host of an address ("https://www.example.com:8080/x" ->
/// "example.com"), or `None` when it has none (about:blank, data:, file:).
fn host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if authority.starts_with('[') {
        authority.split_inclusive(']').next()?
    } else {
        authority.split(':').next()?
    };
    let host = host.strip_prefix("www.").unwrap_or(host);
    (!host.is_empty()).then_some(host)
}

/// The browser store `web.cookies.import` reads, or an error naming the valid ones.
fn browser(name: &str) -> Result<crate::web::cookies::Browser, String> {
    match name {
        "chrome" => Ok(crate::web::cookies::Browser::Chrome),
        "safari" => Ok(crate::web::cookies::Browser::Safari),
        "firefox" => Ok(crate::web::cookies::Browser::Firefox),
        other => Err(format!("web.cookies.import browser is \"chrome\", \"safari\" or \"firefox\", not {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{GLOBE, browser, claim, click_js, entry, host, link_action, set_prop};
    use crate::layout::{Axis, Content, Node};
    use crate::model::{Model, Tab};
    use crate::web::WebViewState;
    use serde_json::{Value, json};

    #[test]
    fn link_gestures_go_where_web_json_says_else_to_the_defaults() {
        assert_eq!(link_action("", "cmd-click"), "pane");
        assert_eq!(link_action("", "cmd-shift-click"), "browser");
        assert_eq!(link_action("not json", "middle-click"), "pane");
        let config = r#"{"links": {"cmd-click": "tab", "new-window": "browser"}}"#;
        assert_eq!(link_action(config, "cmd-click"), "tab");
        assert_eq!(link_action(config, "new-window"), "browser");
        assert_eq!(link_action(config, "cmd-shift-click"), "browser");
        assert_eq!(link_action(config, "cmd-alt-shift-click"), "pane");
    }

    #[test]
    fn click_js_embeds_the_selector_as_a_js_string_literal() {
        assert_eq!(
            click_js("#save"),
            "(() => { const el = document.querySelector(\"#save\"); if (!el) return null; el.click(); return \"clicked\"; })()"
        );
        // Quotes and backslashes in the selector cannot break out of the string.
        let js = click_js("a\"b\\c");
        assert!(js.contains("document.querySelector(\"a\\\"b\\\\c\")"), "{js}");
    }

    #[test]
    fn browser_accepts_only_the_three_stores() {
        use crate::web::cookies::Browser;
        assert_eq!(browser("chrome"), Ok(Browser::Chrome));
        assert_eq!(browser("safari"), Ok(Browser::Safari));
        assert_eq!(browser("firefox"), Ok(Browser::Firefox));
        let error = browser("edge").unwrap_err();
        assert!(error.contains("\"chrome\", \"safari\" or \"firefox\"") && error.contains("\"edge\""), "{error}");
    }

    #[test]
    fn host_is_the_bare_site_of_an_address() {
        assert_eq!(host("https://www.reddit.com/r/herdr?x=1"), Some("reddit.com"));
        assert_eq!(host("http://user:pw@example.com:8080/#top"), Some("example.com"));
        assert_eq!(host("http://[::1]:3000/"), Some("[::1]"));
        assert_eq!(host("http://localhost:5173"), Some("localhost"));
        assert_eq!(host("about:blank"), None);
        assert_eq!(host("file:///tmp/x.html"), None);
    }

    /// A model with one tab holding web panes beside another mod and a terminal.
    fn web_model() -> Model {
        let mut model = Model::default();
        let web = Node::block("p-web", Content::Mod { name: "web".into(), props: json!({ "url": "https://old.example", "keep": 1 }) });
        let bare = Node::block("p-bare", Content::Mod { name: "web".into(), props: Value::Null });
        let other = Node::block("p-other", Content::Mod { name: "editor".into(), props: json!({}) });
        let term = crate::model::pane("p-term", "t1");
        let mut tab = Tab::with_pane("tab", "", term.clone());
        tab.root = Node::container("tab", Axis::Row, vec![web, bare, other, term]);
        model.add_space("space", "", "/work", tab);
        model
    }

    fn props(model: &Model, pane: &str) -> Value {
        let node = model.tab("tab").unwrap().root.find(pane).unwrap();
        let Some(Content::Mod { props, .. }) = node.content() else { panic!("{pane} is a mod pane") };
        props.clone()
    }

    #[test]
    fn web_panes_learn_their_id_and_other_panes_are_left_alone() {
        let mut model = web_model();
        for tab in model.spaces.iter_mut().flat_map(|s| s.tabs.iter_mut()) {
            claim(&mut tab.root);
        }
        assert_eq!(props(&model, "p-web"), json!({ "url": "https://old.example", "keep": 1, "pane": "p-web" }));
        assert_eq!(props(&model, "p-bare"), json!({ "pane": "p-bare" }));
        assert_eq!(props(&model, "p-other"), json!({}));
        set_prop(&mut model, "p-bare", "url", "https://new.example");
        set_prop(&mut model, "p-other", "url", "https://no.example");
        assert_eq!(props(&model, "p-bare")["url"], json!("https://new.example"));
        assert_eq!(props(&model, "p-other"), json!({}));
    }

    #[test]
    fn a_web_panes_entry_reads_like_a_program() {
        let model = web_model();
        let node = |id| model.tab("tab").unwrap().root.find(id).unwrap().clone();
        let base = || json!({ "pane": "x", "terminal": null, "mod": "web", "title": "web" });
        // Before the page reports: the saved address, labelled by its site.
        let e = entry(&node("p-web"), None, base());
        assert_eq!((e["url"].as_str(), e["title"].as_str()), (Some("https://old.example"), Some("old.example")));
        assert_eq!((e["program"]["name"].as_str(), e["program"]["icon"].as_str()), (Some("old.example"), Some(GLOBE)));
        assert_eq!(e["web"], json!({ "title": null, "loading": false, "back": false, "forward": false }));
        // The page's own state wins.
        let page = WebViewState { url: "https://www.reddit.com/r/x".into(), title: "r/x".into(), loading: true, can_go_back: true, can_go_forward: false };
        let e = entry(&node("p-web"), Some(&page), base());
        assert_eq!((e["url"].as_str(), e["title"].as_str(), e["program"]["name"].as_str()), (Some("https://www.reddit.com/r/x"), Some("r/x"), Some("reddit.com")));
        assert_eq!(e["web"], json!({ "title": "r/x", "loading": true, "back": true, "forward": false }));
        // Nothing yet: "Web".
        let e = entry(&node("p-bare"), None, base());
        assert_eq!((e["url"].clone(), e["title"].as_str()), (Value::Null, Some("Web")));
        // Another mod's entry is unchanged.
        assert_eq!(entry(&node("p-other"), None, base()), base());
    }
}
