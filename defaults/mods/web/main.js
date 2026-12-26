// A browser pane: back / forward / reload, a URL bar (input + Go), and the
// page itself — the gpui-kit `webview()` element, which the app backs with one
// retained native web engine per pane. Open one from the palette ("Open web
// pane", this mod's mod.json entry) or with `web.open`, `tab.new {mod: "web",
// props: {url}}` or `pane.split {direction, mod: "web", props: {url}}`.
// Props: {url?, pane?} — url is the first address (default about:blank);
// pane overrides the discovered pane id.
//
// A mod pane does not get its id in props(): the app lists every pane in
// panes(), mod panes with their `mod` name, so this copy finds itself there —
// the focused web pane first (opening a web pane focuses it), else the only
// one — and keeps the answer for its life (a copy lives in one pane slot).
// The buttons run the web.* commands with that pane id; back/forward/reload
// are page JavaScript through web.eval. run() answers nothing, so the bar
// shows the last address this copy navigated to — in-page link clicks do not
// write back to it.

import { View, div, webview } from "gpui-kit";
import { v_flex, h_flex, InputState, Input } from "gpui-base";
import { props, run, theme, panes, focused } from "herdr";

const START = "about:blank";

// The same normalization web.navigate applies: bare hosts get https://.
function normalize(raw) {
  const trimmed = (raw ?? "").trim();
  if (!trimmed) return null;
  if (trimmed.includes("://") || /^(about|file|data):/.test(trimmed)) return trimmed;
  return `https://${trimmed}`;
}

export default class Web extends View {
  init(_props, cx) {
    const p = props() ?? {};
    this.pane = typeof p.pane === "string" && p.pane ? p.pane : null;
    this.url = normalize(p.url) ?? START;
    this.input = InputState.new({ value: this.url, placeholder: "Address" });
    this.input.on("submit", () => this.go());
  }

  // The pane this copy lives in (see the header comment). props().pane wins;
  // else the focused web pane, else the only web pane; kept once found.
  paneId() {
    if (this.pane) return this.pane;
    const web = panes().filter((p) => p.mod === "web");
    const at = focused()?.pane;
    const found = web.find((p) => p.pane === at) ?? (web.length === 1 ? web[0] : null);
    if (found) this.pane = found.pane;
    return this.pane;
  }

  go() {
    const pane = this.paneId();
    const url = normalize(this.input.value());
    if (!pane || !url) return;
    this.url = url;
    this.input.set_value(url);
    run("web.navigate", { url, pane });
  }

  // back / forward / reload are page JavaScript, evaluated through web.eval.
  page(js) {
    const pane = this.paneId();
    if (pane) run("web.eval", { js, pane });
  }

  button(t, id, label, js) {
    return h_flex()
      .id(id)
      .h(22)
      .px(7)
      .items_center()
      .justify_center()
      .rounded(4)
      .text_size(13)
      .text_color(t.muted)
      .cursor_pointer()
      .hover((s) => s.bg(t.hover).text_color(t.foreground))
      .on_click(() => this.page(js))
      .child(label);
  }

  render() {
    const t = theme();
    const pane = this.paneId();
    return v_flex()
      .id("web")
      .size_full()
      .bg(t.background)
      .child(
        h_flex()
          .id("web-bar")
          .flex_none()
          .h(30)
          .px(6)
          .gap(4)
          .items_center()
          .border_b(1)
          .border_color(t.border)
          .bg(t.chrome)
          .child(this.button(t, "web-back", "‹", "history.back()"))
          .child(this.button(t, "web-forward", "›", "history.forward()"))
          .child(this.button(t, "web-reload", "⟳", "location.reload()"))
          .child(
            h_flex()
              .id("web-url")
              .flex_1()
              .min_w(0)
              .h(22)
              .px(8)
              .items_center()
              .rounded(5)
              .border_1()
              .border_color(t.input)
              .bg(t.background)
              .child(Input.new(this.input).flex_1().h_full().text_size(12).text_color(t.foreground)),
          )
          .child(
            h_flex()
              .id("web-go")
              .h(22)
              .px(10)
              .items_center()
              .justify_center()
              .rounded(4)
              .text_size(12)
              .font_medium()
              .text_color(t.solid_foreground)
              .bg(t.solid)
              .cursor_pointer()
              .hover((s) => s.opacity(0.88))
              .on_click(() => this.go())
              .child("Go"),
          ),
      )
      .when(Boolean(pane), (el) => el.child(webview(pane, this.url).flex_1().min_h(0)))
      .when(!pane, (el) =>
        el.child(
          v_flex().flex_1().items_center().justify_center().text_size(12).text_color(t.dim)
            .child("Open this panel as a pane: web.open, or pane.split {mod: \"web\"}"),
        ),
      );
  }
}
