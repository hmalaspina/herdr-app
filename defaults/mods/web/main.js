// A browser pane: back / forward / reload, the address, and the page itself —
// the gpui-kit `webview()` element, which the app backs with one native web
// engine per pane. Open one from the palette ("Open web page"), with
// `web.open {url}`, `tab.new {mod: "web", props: {url}}` or
// `pane.split {direction, mod: "web", props: {url}}`.
//
// Props: {url?, pane} — url is the first address; the app sets pane to this
// pane's id. The page's live state (address, title, loading, history) comes
// from this pane's panes() entry; the last address of each pane is kept in
// shared("web.pages") so the pane reopens there.
//
// The bar (back / forward / reload / address) stays hidden while a page is
// shown; cmd-l brings it up on the address, and enter, escape or
// a click elsewhere puts it away. A thin line at the top shows a page loading.
//
// Keys, while the pane (its page or its address bar) has the keyboard:
// cmd-l the address, cmd-r reload, cmd-[ / cmd-] back / forward, cmd-shift-o
// the page in the default browser. keys.json's "mod:web" section changes
// them: a key bound there, or a command bound there to another key, replaces
// the default here ("web.address" is this mod's, the others are app commands).
//
// Link clicks (Command click: a new pane, Command Shift click: the default
// browser) are the app's, set in web.json.

import { View, div, svg, webview } from "gpui-kit";
import { v_flex, h_flex, InputState, Input } from "gpui-base";
import { props, run, theme, panes, shared, setShared, keys, focused, nextCommand } from "herdr";

const PAGES = "web.pages";
// The default keys, as keys.json would say them.
const KEYS = [
  ["cmd-l", "web.address"],
  ["cmd-r", "web.reload"],
  ["cmd-shift-r", "web.reload"],
  ["cmd-[", "web.back"],
  ["cmd-]", "web.forward"],
  ["cmd-shift-o", "web.external"],
];

// The defaults keys.json's "mod:web" section leaves alone.
function defaultKeys() {
  const mine = (keys() ?? []).filter((k) => k.section === "mod:web");
  return KEYS.filter(([key, action]) => !mine.some((k) => k.keys === key || k.action === action));
}

// What the address bar's text means: an address (bare hosts get https://,
// local ones http://), or else a search.
function normalize(raw) {
  const trimmed = (raw ?? "").trim();
  if (!trimmed) return null;
  if (trimmed.includes("://") || /^(about|file|data):/.test(trimmed)) return trimmed;
  if (/\s/.test(trimmed) || !/^(localhost|[^/]+\.[^/.]+|\[[^\]]+\])(:\d+)?(\/|$)/.test(trimmed)) {
    return `https://duckduckgo.com/?q=${encodeURIComponent(trimmed)}`;
  }
  // Local dev servers rarely speak TLS.
  return /^(localhost|127\.|\[::1\])/.test(trimmed) ? `http://${trimmed}` : `https://${trimmed}`;
}

export default class Web extends View {
  init(_props, cx) {
    const p = props() ?? {};
    this.pane = typeof p.pane === "string" && p.pane ? p.pane : null;
    // Where the engine starts: the address this pane was on last, else the one it was opened with.
    this.start = (this.pane && shared(PAGES)?.[this.pane]) || normalize(p.url) || null;
    this.editing = false;
    // The bar shows while there is no page yet, or while someone edits the address.
    this.bar = !this.start;
    // The pane's own keyboard target: leaving the address comes back here, so
    // the pane's keys (cmd-l...) keep working without a click in the page.
    this.focus = cx.focus_handle();
    this.shown = this.start ?? "";
    this.input = InputState.new({ value: this.shown, placeholder: "Search or type an address" });
    this.input.on("submit", (_e, cx) => { this.go(); cx.notify(); });
    this.input.on("focus", () => { this.editing = true; });
    this.input.on("blur", (_e, cx) => {
      this.editing = false;
      if (this.start) this.bar = false;
      cx.notify();
    });
    const bindings = defaultKeys().map(([keystroke, action]) => ({ keystroke, action: action.replace(".", "_"), context: "WebPane" }));
    try {
      cx.bind_keys([...bindings, { keystroke: "escape", action: "web_escape", context: "WebPane" }]);
    } catch {}
    // web.address from keys.json: every web pane hears it, the focused one acts.
    cx.spawn(async (cx) => {
      for (;;) {
        const command = await nextCommand();
        if (command === "address" && this.pane && focused()?.pane === this.pane) this.address(cx);
      }
    });
    if (!this.start) this.input.focus();
  }

  me() {
    return panes().find((p) => p.pane === this.pane);
  }

  command(name, args = {}) {
    if (this.pane) run(name, { ...args, pane: this.pane });
  }

  go() {
    const url = normalize(this.input.value());
    if (!url || !this.pane) return;
    this.shown = url;
    this.input.set_value(url);
    if (this.start) this.command("web.navigate", { url });
    // The first address starts the engine itself.
    else this.start = url;
    this.editing = false;
    this.bar = false;
    this.focus.focus();
  }

  // Shows the bar on the address, all of it selected.
  address(cx) {
    this.bar = true;
    this.input.focus();
    this.input.set_selected_range({ start: 0, end: this.input.value().length });
    cx.notify();
  }

  // Escape: back to the page's address, and the bar goes away.
  escape(cx) {
    if (!this.bar || !this.start) return cx.propagate?.();
    this.input.set_value(this.shown);
    this.focus.focus();
    this.bar = false;
    cx.notify();
  }

  // Keeps the bar on the page's address (unless someone is typing there), and
  // remembers it for this pane, dropping panes that are gone.
  follow(me) {
    const url = me?.url;
    if (url && url !== this.shown && !this.editing) {
      this.shown = url;
      this.input.set_value(url);
    }
    const saved = shared(PAGES) ?? {};
    const live = new Set(panes().filter((p) => p.mod === "web").map((p) => p.pane));
    const kept = Object.fromEntries(Object.entries(saved).filter(([pane]) => live.has(pane)));
    let changed = Object.keys(kept).length !== Object.keys(saved).length;
    if (url && url !== "about:blank" && kept[this.pane] !== url) {
      kept[this.pane] = url;
      changed = true;
    }
    if (changed) setShared(PAGES, kept);
  }

  button(t, id, icon, enabled, command) {
    return h_flex()
      .id(id)
      .size(24)
      .flex_none()
      .items_center()
      .justify_center()
      .rounded(5)
      .text_color(enabled ? t.muted : t.dim)
      .when(!enabled, (el) => el.opacity(0.45))
      .when(enabled, (el) => el.cursor_pointer().hover((s) => s.bg(t.hover).text_color(t.foreground)).on_click(() => this.command(command)))
      .child(svg(icon).size(15));
  }

  render() {
    const t = theme();
    const me = this.me();
    this.follow(me);
    const page = me?.web ?? {};
    const secure = (me?.url ?? this.shown).startsWith("https://");
    return v_flex()
      .id("web")
      .key_context("WebPane")
      .track_focus(this.focus)
      .on_action("web_address", (_e, cx) => this.address(cx))
      .on_action("web_escape", (_e, cx) => this.escape(cx))
      .on_action("web_reload", () => this.command("web.reload"))
      .on_action("web_back", () => this.command("web.back"))
      .on_action("web_forward", () => this.command("web.forward"))
      .on_action("web_external", () => this.command("web.external"))
      .size_full()
      .bg(t.background)
      .when(!this.bar && Boolean(page.loading), (el) => el.child(div().flex_none().h(2).w_full().bg(t.working)))
      .when(this.bar, (el) => el.child(
        h_flex()
          .id("web-bar")
          .flex_none()
          .h(34)
          .px(6)
          .gap(2)
          .items_center()
          .border_b(1)
          .border_color(t.border)
          .bg(t.background)
          .child(this.button(t, "web-back", "mods/web/back.svg", Boolean(page.back), "web.back"))
          .child(this.button(t, "web-forward", "mods/web/forward.svg", Boolean(page.forward), "web.forward"))
          .child(
            page.loading
              ? h_flex().size(24).flex_none().items_center().justify_center()
                  .child(svg("mods/workspace-chrome/spinner.svg").size(13).text_color(t.working).spin(900))
              : this.button(t, "web-reload", "mods/web/reload.svg", Boolean(this.start), "web.reload"),
          )
          .child(
            h_flex()
              .id("web-url")
              .flex_1()
              .min_w(0)
              .h(24)
              .ml(4)
              .px(8)
              .gap(6)
              .items_center()
              .rounded(6)
              .border_1()
              .border_color(this.editing ? t.accent : t.input)
              .bg(t.background)
              .child(svg(secure ? "mods/web/lock.svg" : "mods/web/globe.svg").size(12).flex_none().text_color(t.dim))
              .child(Input.new(this.input).flex_1().h_full().text_size(12).text_color(t.foreground)),
          ),
      ))
      .when(Boolean(this.pane && this.start), (el) => el.child(webview(this.pane, this.start).flex_1().min_h(0)))
      .when(!this.start, (el) =>
        el.child(
          v_flex().flex_1().gap(6).items_center().justify_center().text_color(t.dim)
            .child(svg("mods/web/globe.svg").size(28).text_color(t.dim))
            .child(div().text_size(12).child(this.pane ? "Type an address above" : "Open this mod as a pane: web.open")),
        ),
      );
  }
}
