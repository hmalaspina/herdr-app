//! The macOS [`WebEngine`]: a `WKWebView` created with raw objc2 `msg_send`,
//! closely following `vendor/gpui-pre/examples/native_view.rs`, behind a
//! persistent dedicated `WKWebsiteDataStore` (isolated from Safari, shared by
//! the app's web panes, surviving app restarts).
//!
//! Everything here runs on the main thread. Two kinds of report leave a page
//! through process-wide channels, each tagged with its view's address
//! ([`WebEngine::view_ptr`]) so the app can route it back:
//!
//! - [`BackgroundReport`]: the page's background color, once per load, which
//!   the app paints where the native view has not caught up with its element;
//! - [`PageNote`]: something the pane shows changed (a navigation started,
//!   committed, finished or failed, or the page retitled itself); the window
//!   then reads [`WebEngine::state`] again.
//!
//! Asynchronous WebKit APIs (JS evaluation, snapshots, cookie writes) take
//! completion blocks. Each async operation uses a one-shot global block from
//! the [`completion_channel!`] shim below instead of `block2`, so the
//! dependency set stays raw objc2 only; the shim's consequence — one in-flight
//! call per channel, across all engines — is documented there and fine for
//! the app's occasional commands.

use super::{Cookie, PageNote, SameSite, WebEngine, WebViewState, normalize_url, page_sender};
use anyhow::{anyhow, bail, Result};
use gpui::{App, NativeView, Window};
use objc2::{
    class,
    encode::{Encode, Encoding},
    msg_send, sel,
    rc::{Allocated, Retained},
    runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel},
};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    ptr::{self, NonNull},
    sync::{Mutex, OnceLock},
};

#[link(name = "WebKit", kind = "framework")]
unsafe extern "C" {}

/// The CGRect that `initWithFrame:configuration:` takes by value, defined
/// locally instead of enabling objc2-foundation's `NSGeometry` feature:
/// Cargo.toml then stays untouched, so the third-party notices fingerprint
/// (tests/notices.rs) does not change. The layout is CoreGraphics' CGRect —
/// four f64s — and the struct encodings name it as the system does.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct FrameRect {
    origin: FramePoint,
    size: FrameSize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct FramePoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct FrameSize {
    width: f64,
    height: f64,
}

// SAFETY: each repr(C) layout and encoding below matches the CoreGraphics
// struct it names (CGPoint/CGSize: two f64s; CGRect: point + size), which is
// what msg_send passes by value.
unsafe impl Encode for FramePoint {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[Encoding::Double, Encoding::Double]);
}

unsafe impl Encode for FrameSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[Encoding::Double, Encoding::Double]);
}

unsafe impl Encode for FrameRect {
    const ENCODING: Encoding = Encoding::Struct("CGRect", &[FramePoint::ENCODING, FrameSize::ENCODING]);
}

/// The dedicated persistent data store identifier shared by all web panes.
/// `dataStoreForIdentifier:` takes an NSUUID, so this is a UUID string; any
/// fixed UUID works — it names this app's own store, not a Safari one.
pub const DATA_STORE_IDENTIFIER: &str = "48A9E4B0-6C2D-4F1E-9A7B-3D5C8E2F1A04";

// MARK: One-shot completion blocks
//
// WebKit completion handlers are blocks. A block literal is a small struct
// whose isa is a block class; a *global* block (BLOCK_IS_GLOBAL) is never
// copied or released by the runtime, so one leaked literal per channel stays
// valid for the process lifetime and can be handed to WebKit any number of
// times. The ABI below is the stable one from the block runtime's Block.h.

/// `BLOCK_IS_GLOBAL` from Block.h: the block is never copied or released.
const BLOCK_IS_GLOBAL: i32 = 1 << 28;

#[repr(C)]
struct BlockLiteral {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: *const c_void,
    descriptor: *const BlockDescriptor,
}

#[repr(C)]
struct BlockDescriptor {
    reserved: usize,
    size: usize,
}

#[repr(C)]
struct BlockPair {
    literal: BlockLiteral,
    descriptor: BlockDescriptor,
}

unsafe extern "C" {
    /// The block runtime's global block class; only its address is used, as
    /// a global block literal's isa.
    static _NSConcreteGlobalBlock: [usize; 32];
}

/// Leaks one global block literal (with its descriptor) and returns it as an
/// object pointer, ready to pass as a completion handler. Called once per
/// channel; global blocks ignore release, so the leak is one small pair per
/// channel for the whole process.
fn global_block(invoke: *const c_void) -> *mut AnyObject {
    let pair = Box::new(BlockPair {
        literal: BlockLiteral {
            // SAFETY: the address of the block runtime's global block class,
            // which is what a global block literal's isa points at.
            isa: unsafe { &_NSConcreteGlobalBlock as *const _ as *const c_void },
            flags: BLOCK_IS_GLOBAL,
            reserved: 0,
            invoke,
            descriptor: ptr::null(),
        },
        descriptor: BlockDescriptor {
            reserved: 0,
            size: size_of::<BlockLiteral>(),
        },
    });
    let raw = Box::into_raw(pair);
    // SAFETY: `raw` is leaked for the process lifetime, so the descriptor
    // pointer into the same allocation never dangles.
    unsafe {
        (*raw).literal.descriptor = ptr::addr_of!((*raw).descriptor);
        ptr::addr_of_mut!((*raw).literal).cast::<AnyObject>()
    }
}

/// Declares a one-shot completion channel: a static global block plus the
/// slot its invoke function routes the result to.
///
/// Only one call per channel may be in flight at a time, across all engines:
/// a second call errors instead of queueing. That is fine for the app's
/// occasional `web.eval` / `web.screenshot` / cookie-import commands; if a
/// later step needs concurrency, per-call captured blocks (the `block2`
/// crate, already in the lock file transitively) replace this shim.
macro_rules! completion_channel {
    ($channel:ident, $result:ty, ($($arg:ident : $arg_ty:ty),* $(,)?), $convert:ident) => {
        mod $channel {
            use super::{BlockLiteral, global_block};
            use anyhow::{Result, anyhow};
            use objc2::{rc::autoreleasepool, runtime::AnyObject};
            use std::{
                ffi::c_void,
                sync::{
                    Mutex, OnceLock,
                    atomic::{AtomicBool, Ordering},
                },
            };

            static BUSY: AtomicBool = AtomicBool::new(false);
            static SLOT: Mutex<Option<async_channel::Sender<Result<$result>>>> = Mutex::new(None);
            /// The leaked block literal's address, as a usize so the static
            /// stays `Sync` (raw pointers are not).
            static BLOCK: OnceLock<usize> = OnceLock::new();

            /// Reserves the channel for one in-flight call.
            pub fn begin(sender: async_channel::Sender<Result<$result>>) -> Result<()> {
                if BUSY.swap(true, Ordering::SeqCst) {
                    return Err(anyhow!("a {} call is already in flight", stringify!($channel)));
                }
                *SLOT.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(sender);
                Ok(())
            }

            /// The completion handler to hand to WebKit for the next call.
            pub fn block() -> *mut AnyObject {
                let address = BLOCK.get_or_init(|| global_block(invoke as *const c_void) as usize);
                *address as *mut AnyObject
            }

            extern "C" fn invoke(_block: *mut BlockLiteral, $($arg: $arg_ty),*) {
                let sender = SLOT.lock().unwrap_or_else(|poison| poison.into_inner()).take();
                BUSY.store(false, Ordering::SeqCst);
                let Some(sender) = sender else {
                    return;
                };
                let convert: unsafe fn($($arg_ty),*) -> Result<$result> = super::$convert;
                // SAFETY: WebKit calls completion handlers on the main thread
                // with live objects; the pool bounds the autoreleased
                // temporaries the conversion creates.
                let outcome = autoreleasepool(|_| unsafe { convert($($arg),*) });
                sender.try_send(outcome).ok();
            }
        }
    };
}

/// The eval channel's conversion: the error's localized description, or the
/// result's `description` (`"undefined"` when the page produced no value).
///
/// # Safety
/// `result` and `error` are the live objects WebKit passed to the completion
/// handler, on the main thread.
unsafe fn convert_eval_result(result: *mut AnyObject, error: *mut AnyObject) -> Result<String> {
    if !error.is_null() {
        // SAFETY: `error` is a live NSError; localizedDescription is an
        // NSString that string_value copies immediately.
        let description = unsafe { string_value(msg_send![error, localizedDescription]) };
        bail!("JavaScript evaluation failed: {description}");
    }
    if result.is_null() {
        return Ok("undefined".to_owned());
    }
    // SAFETY: `result` is a live NSObject from the page (NSString, NSNumber,
    // …); `description` is copied immediately.
    Ok(unsafe { string_value(msg_send![result, description]) })
}

/// The snapshot channel's conversion: encodes the `NSImage` as PNG bytes.
///
/// # Safety
/// `image` and `error` are the live objects WebKit passed to the completion
/// handler, on the main thread.
unsafe fn convert_snapshot(image: *mut AnyObject, error: *mut AnyObject) -> Result<Vec<u8>> {
    if !error.is_null() {
        // SAFETY: as in convert_eval_result.
        let description = unsafe { string_value(msg_send![error, localizedDescription]) };
        bail!("snapshot failed: {description}");
    }
    if image.is_null() {
        bail!("snapshot returned no image");
    }
    // SAFETY: `image` is a live NSImage; each step null-checks the nil-able
    // return before using it, inside the caller's autorelease pool.
    unsafe {
        let tiff: *mut AnyObject = msg_send![image, TIFFRepresentation];
        if tiff.is_null() {
            bail!("the snapshot image has no TIFF representation");
        }
        let rep: *mut AnyObject = msg_send![class!(NSBitmapImageRep), imageRepWithData: tiff];
        if rep.is_null() {
            bail!("the snapshot TIFF data could not be read");
        }
        // NSBitmapImageFileTypePNG.
        const PNG: usize = 4;
        let png: *mut AnyObject =
            msg_send![rep, representationUsingType: PNG, properties: ptr::null::<AnyObject>()];
        if png.is_null() {
            bail!("the snapshot could not be encoded as PNG");
        }
        let length: usize = msg_send![png, length];
        let bytes: *const c_void = msg_send![png, bytes];
        if bytes.is_null() || length == 0 {
            bail!("the snapshot PNG is empty");
        }
        Ok(std::slice::from_raw_parts(bytes.cast::<u8>(), length).to_vec())
    }
}

/// The cookie channel's conversion: `setCookie:` completions carry no value,
/// so a reached completion is simply success.
///
/// # Safety
/// Called on the main thread by the block shim.
unsafe fn convert_cookie_set() -> Result<()> {
    Ok(())
}

completion_channel!(eval, String, (result: *mut AnyObject, error: *mut AnyObject), convert_eval_result);
completion_channel!(snapshot, Vec<u8>, (image: *mut AnyObject, error: *mut AnyObject), convert_snapshot);
completion_channel!(cookie_set, (), (), convert_cookie_set);

// MARK: Page background reports
//
// `drawsBackground` is false, so where the native view has not caught up with
// its element during a resize the window would show through. Each page reports
// its own background color once per navigation (the REPORT_BACKGROUND user
// script below), and the app paints that color behind the view meanwhile —
// the mechanism of vendor/gpui-pre/examples/native_view.rs, kept to one
// report per load instead of its per-frame observer.

/// The script injected into every page at document end: once the page has
/// loaded, it posts its computed background color to the `herdrBackground`
/// message handler. `document.body` falls back to the root element, and a
/// transparent color falls back to white, so the report is always a paintable
/// `rgb(...)`/`rgba(...)` string.
const REPORT_BACKGROUND: &str = r#"(function () {
  function report() {
    var transparent = "rgba(0, 0, 0, 0)";
    var root = document.documentElement;
    var body = document.body || root;
    var color = getComputedStyle(body).backgroundColor;
    if (color === transparent && root) { color = getComputedStyle(root).backgroundColor; }
    if (color === transparent) { color = "rgb(255, 255, 255)"; }
    window.webkit.messageHandlers.herdrBackground.postMessage(color);
  }
  if (document.readyState === "complete") { report(); }
  else { window.addEventListener("load", report, { once: true }); }
})();"#;

/// The name of the script message handler the report is posted to.
const BACKGROUND_HANDLER: &str = "herdrBackground";

/// The script injected into every page at document end: it posts to the
/// `herdrTitle` handler whenever `document.title` changes (single-page apps
/// retitle without navigating), so the pane's tab and header follow the page.
const REPORT_TITLE: &str = r#"(function () {
  var last = null;
  function report() {
    if (document.title === last) { return; }
    last = document.title;
    window.webkit.messageHandlers.herdrTitle.postMessage(last);
  }
  report();
  new MutationObserver(report).observe(document.head || document.documentElement, { subtree: true, childList: true, characterData: true });
})();"#;

/// The name of the script message handler title changes are posted to.
const TITLE_HANDLER: &str = "herdrTitle";

/// The script injected into every page at document start: link clicks with
/// Command held, middle clicks, `target="_blank"` links and `window.open` are
/// not followed by the page; each is posted to the `herdrLink` handler as
/// `{url, gesture}`, and the app opens it where `web.json` says. Other clicks
/// are the page's own; each press also tells `herdrFocus`, so the pane
/// becomes the focused one.
const REPORT_LINKS: &str = r#"(function () {
  function post(url, gesture) {
    try { url = new URL(url, location.href).href; } catch (e) { return; }
    if (!/^(https?|file):/i.test(url)) { return; }
    window.webkit.messageHandlers.herdrLink.postMessage(JSON.stringify({ url: url, gesture: gesture }));
  }
  function claim(event, gesture) {
    var link = event.target && event.target.closest ? event.target.closest("a[href]") : null;
    if (!link) { return; }
    if (!gesture && (link.target === "_blank" || link.target === "_new")) { gesture = "new-window"; }
    if (!gesture) { return; }
    event.preventDefault();
    event.stopPropagation();
    post(link.href, gesture);
  }
  document.addEventListener("click", function (event) {
    if (event.button !== 0) { return; }
    var gesture = event.metaKey ? "cmd-" + (event.altKey ? "alt-" : "") + (event.shiftKey ? "shift-" : "") + "click" : null;
    claim(event, gesture);
  }, true);
  document.addEventListener("auxclick", function (event) {
    if (event.button === 1) { claim(event, "middle-click"); }
  }, true);
  // The native view takes the click before GPUI: say so, so its pane becomes the focused one.
  document.addEventListener("pointerdown", function () {
    window.webkit.messageHandlers.herdrFocus.postMessage("");
  }, true);
  window.open = function (url) {
    if (url) { post(url, "new-window"); }
    return null;
  };
})();"#;

/// The name of the script message handler links are posted to.
const LINK_HANDLER: &str = "herdrLink";

/// The name of the script message handler clicks in the page are posted to.
const FOCUS_HANDLER: &str = "herdrFocus";

/// A page's report of its background color, tagged with the web view it came
/// from so the app can route it to the right engine.
pub struct BackgroundReport {
    /// The reporting `WKWebView`'s address, as [`WebEngine::view_ptr`] answers.
    pub view: usize,
    /// The CSS color string (`rgb(...)`/`rgba(...)`) the page computed.
    pub color: String,
}

static BACKGROUND_SENDER: OnceLock<async_channel::Sender<BackgroundReport>> = OnceLock::new();
static BACKGROUND_RECEIVER: OnceLock<Mutex<Option<async_channel::Receiver<BackgroundReport>>>> = OnceLock::new();

/// The process-wide sender every engine's reporter posts to. Created on first
/// use; the receiver side is taken once by the app (see
/// [`take_background_receiver`]), so reports never pile up unbound.
fn background_sender() -> &'static async_channel::Sender<BackgroundReport> {
    BACKGROUND_SENDER.get_or_init(|| {
        let (sender, receiver) = async_channel::unbounded();
        BACKGROUND_RECEIVER.get_or_init(|| Mutex::new(Some(receiver)));
        sender
    })
}

/// The receiving end of the page background reports, once. The app spawns the
/// single task that applies them to the engines' native views; `None` when it
/// was already taken.
pub fn take_background_receiver() -> Option<async_channel::Receiver<BackgroundReport>> {
    background_sender();
    BACKGROUND_RECEIVER.get()?.lock().unwrap_or_else(|poison| poison.into_inner()).take()
}

/// Creates the object the page's scripts post to: background colors
/// ([`BACKGROUND_HANDLER`]) and title changes ([`TITLE_HANDLER`]). Stateless —
/// the callback reads the process-wide channels and tags each report with the
/// message's own web view — so one class serves every engine, and each
/// engine's configuration gets its own instance (retained by its user content
/// controller, released with the web view).
fn page_reporter() -> Retained<AnyObject> {
    extern "C" fn received(_this: &AnyObject, _: Sel, _: *mut AnyObject, message: *mut AnyObject) {
        // SAFETY: WebKit calls the handler on the main thread with a live
        // WKScriptMessage; the scripts post only strings, and `webView` is
        // live for the duration of the call (nil maps to view 0, which no
        // engine matches, dropping the report).
        unsafe {
            let name = string_value(msg_send![message, name]);
            if name == TITLE_HANDLER || name == LINK_HANDLER || name == FOCUS_HANDLER {
                let web_view: *mut AnyObject = msg_send![message, webView];
                let link = if name == LINK_HANDLER {
                    match serde_json::from_str(&string_value(msg_send![message, body])) {
                        Ok(link) => Some(link),
                        Err(_) => return,
                    }
                } else {
                    None
                };
                page_sender().try_send(PageNote { view: web_view as usize, focus: name == FOCUS_HANDLER, link }).ok();
                return;
            }
            let body: *mut AnyObject = msg_send![message, body];
            let text: *const c_char = msg_send![body, UTF8String];
            if text.is_null() {
                return;
            }
            let color = CStr::from_ptr(text).to_string_lossy().into_owned();
            let web_view: *mut AnyObject = msg_send![message, webView];
            background_sender().try_send(BackgroundReport { view: web_view as usize, color }).ok();
        }
    }

    static CLASS: OnceLock<&'static AnyClass> = OnceLock::new();
    let class = CLASS.get_or_init(|| {
        let mut builder = ClassBuilder::new(c"HerdrWebBackgroundReporter", class!(NSObject))
            .expect("the class is only registered here");
        // SAFETY: the function matches the signature of
        // `-userContentController:didReceiveScriptMessage:`.
        unsafe {
            builder.add_method(
                sel!(userContentController:didReceiveScriptMessage:),
                received as extern "C" fn(_, _, _, _),
            );
        }
        builder.register()
    });
    // SAFETY: the class was built from `NSObject` above; alloc/init is the
    // plain NSObject creation.
    unsafe {
        let reporter: Allocated<AnyObject> = msg_send![*class, alloc];
        msg_send![reporter, init]
    }
}

// MARK: Page notes
//
// A WKWebView also navigates on its own — in-page link clicks, redirects,
// history swipes — and those never go through [`WebEngine::navigate`]. Each
// engine sets a navigation delegate that posts a note here when a navigation
// starts, commits, finishes or fails; the page's title script posts one too.
// The window drains the channel and reads the view's state again, so the
// pane's address, title, loading mark and history buttons stay true. Same
// shape as the background reports above: a process-wide channel
// ([`page_sender`]), stateless classes, one instance per engine.

/// Creates the object a web view tells about its navigations. Stateless — the
/// callbacks only tag a note with the view's address — so one class serves
/// every engine. `WKWebView` holds its `navigationDelegate` weakly, so each
/// engine retains its own instance ([`WebEngineMacos`]) for exactly as long
/// as the view lives.
fn navigation_delegate() -> Retained<AnyObject> {
    fn note(web_view: *mut AnyObject) {
        if !web_view.is_null() {
            page_sender().try_send(PageNote { view: web_view as usize, focus: false, link: None }).ok();
        }
    }
    extern "C" fn changed(_this: &AnyObject, _: Sel, web_view: *mut AnyObject, _navigation: *mut AnyObject) {
        note(web_view);
    }
    extern "C" fn failed(_this: &AnyObject, _: Sel, web_view: *mut AnyObject, _navigation: *mut AnyObject, _error: *mut AnyObject) {
        note(web_view);
    }

    static CLASS: OnceLock<&'static AnyClass> = OnceLock::new();
    let class = CLASS.get_or_init(|| {
        let mut builder = ClassBuilder::new(c"HerdrWebNavigationDelegate", class!(NSObject))
            .expect("the class is only registered here");
        // SAFETY: each function matches the signature of the
        // WKNavigationDelegate method it is registered for.
        unsafe {
            builder.add_method(sel!(webView:didStartProvisionalNavigation:), changed as extern "C" fn(_, _, _, _));
            builder.add_method(sel!(webView:didCommitNavigation:), changed as extern "C" fn(_, _, _, _));
            builder.add_method(sel!(webView:didFinishNavigation:), changed as extern "C" fn(_, _, _, _));
            builder.add_method(sel!(webView:didFailNavigation:withError:), failed as extern "C" fn(_, _, _, _, _));
            builder.add_method(sel!(webView:didFailProvisionalNavigation:withError:), failed as extern "C" fn(_, _, _, _, _));
        }
        builder.register()
    });
    // SAFETY: the class was built from `NSObject` above; alloc/init is the
    // plain NSObject creation.
    unsafe {
        let delegate: Allocated<AnyObject> = msg_send![*class, alloc];
        msg_send![delegate, init]
    }
}

// MARK: Foundation helpers

/// Foundation's exported cookie property keys and same-site policy values,
/// read as the actual constants so their string values never have to be
/// guessed. Foundation exports no `HttpOnly` key and no `SameSite=None`
/// value; those two use the documented literals in [`ns_http_cookie`].
mod cookie_keys {
    use objc2::runtime::AnyObject;

    /// An exported `NSString * const`; the wrapper only makes the extern
    /// static `Sync`.
    #[repr(transparent)]
    pub struct Key(pub *mut AnyObject);

    // SAFETY: the pointer is never written through and only read on the main
    // thread; Foundation keeps these strings alive for the process lifetime.
    unsafe impl Sync for Key {}

    unsafe extern "C" {
        pub static NSHTTPCookieName: Key;
        pub static NSHTTPCookieValue: Key;
        pub static NSHTTPCookieDomain: Key;
        pub static NSHTTPCookiePath: Key;
        pub static NSHTTPCookieSecure: Key;
        pub static NSHTTPCookieExpires: Key;
        pub static NSHTTPCookieSameSitePolicy: Key;
        pub static NSHTTPCookieSameSiteLax: Key;
        pub static NSHTTPCookieSameSiteStrict: Key;
    }
}

/// Creates an NSString from a Rust string.
///
/// # Errors
/// Fails when the string contains a nul byte, which `UTF8String` cannot
/// represent.
fn ns_string(text: &str) -> Result<Retained<AnyObject>> {
    let text = CString::new(text).map_err(|_| anyhow!("string contains a nul byte"))?;
    // SAFETY: `text` is nul-terminated UTF-8 and NSString copies the bytes;
    // the Option return guards the nil case anyway.
    let string: Option<Retained<AnyObject>> =
        unsafe { msg_send![class!(NSString), stringWithUTF8String: text.as_ptr()] };
    string.ok_or_else(|| anyhow!("NSString could not be created"))
}

/// Copies an NSString into a Rust string; nil maps to "".
///
/// # Safety
/// `obj` must be nil or a live NSString, on the main thread; the copy happens
/// immediately, within the caller's autorelease pool.
unsafe fn string_value(obj: *mut AnyObject) -> String {
    if obj.is_null() {
        return String::new();
    }
    // SAFETY: upheld by the caller; UTF8String stays valid while `obj` is
    // alive, and the caller copies right away.
    unsafe {
        let text: *const c_char = msg_send![obj, UTF8String];
        if text.is_null() {
            String::new()
        } else {
            CStr::from_ptr(text).to_string_lossy().into_owned()
        }
    }
}

/// Borrows an exported Foundation string constant.
///
/// # Safety
/// The constant must be a live NSString — true for every Foundation export —
/// on the main thread.
unsafe fn constant(key: &cookie_keys::Key) -> &AnyObject {
    // SAFETY: upheld by the caller; these exports are never null.
    unsafe { &*key.0 }
}

/// Sets one entry of a cookie property dictionary.
///
/// # Safety
/// `properties` must be an NSMutableDictionary, `key` and `value` live
/// objects, on the main thread.
unsafe fn set_property(properties: &AnyObject, key: &AnyObject, value: &AnyObject) {
    // SAFETY: upheld by the caller; setObject:forKey: retains both.
    unsafe {
        let _: () = msg_send![properties, setObject: value, forKey: key];
    }
}

/// The value for the NSHTTPCookieSecure key: the key marks a cookie secure
/// when present with ANY value, so it is only set for secure cookies.
fn secure_property(cookie: &Cookie) -> Option<&'static str> {
    cookie.secure.then_some("TRUE")
}

/// The value for the "HttpOnly" key, with the same present-means-true rule.
/// Foundation exports no HttpOnly property key; "HttpOnly" is the key
/// `cookieWithProperties:` honors in practice.
fn http_only_property(cookie: &Cookie) -> Option<&'static str> {
    cookie.http_only.then_some("TRUE")
}

/// Whether `s` is a canonical UUID string (8-4-4-4-12 hex digits), as
/// `-[NSUUID initWithUUIDString:]` and `dataStoreForIdentifier:` require.
fn is_uuid_string(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut index = 0;
    for (group, len) in [8usize, 4, 4, 4, 12].iter().enumerate() {
        if group > 0 {
            if bytes.get(index) != Some(&b'-') {
                return false;
            }
            index += 1;
        }
        for _ in 0..*len {
            match bytes.get(index) {
                Some(byte) if byte.is_ascii_hexdigit() => index += 1,
                _ => return false,
            }
        }
    }
    index == bytes.len()
}

/// Builds an NSHTTPCookie with `cookieWithProperties:`. The domain keeps its
/// leading dot (domain cookie vs host-only), the expiry becomes an NSDate,
/// and session cookies omit it.
///
/// # Errors
/// Fails when a string contains a nul byte or Foundation rejects the
/// properties (it returns nil then).
fn ns_http_cookie(cookie: &Cookie) -> Result<Retained<AnyObject>> {
    // SAFETY: runs on the main thread; every key is a Foundation export or a
    // documented literal, every value a live object, and nil-able returns are
    // handled through Option.
    unsafe {
        let properties: Retained<AnyObject> = msg_send![class!(NSMutableDictionary), dictionary];
        let name = ns_string(&cookie.name)?;
        let value = ns_string(&cookie.value)?;
        let domain = ns_string(&cookie.domain)?;
        let path = ns_string(&cookie.path)?;
        set_property(&properties, constant(&cookie_keys::NSHTTPCookieName), &*name);
        set_property(&properties, constant(&cookie_keys::NSHTTPCookieValue), &*value);
        set_property(&properties, constant(&cookie_keys::NSHTTPCookieDomain), &*domain);
        set_property(&properties, constant(&cookie_keys::NSHTTPCookiePath), &*path);
        if let Some(flag) = secure_property(cookie) {
            let flag = ns_string(flag)?;
            set_property(&properties, constant(&cookie_keys::NSHTTPCookieSecure), &*flag);
        }
        if let Some(flag) = http_only_property(cookie) {
            // No exported key exists; see http_only_property.
            let key = ns_string("HttpOnly")?;
            let flag = ns_string(flag)?;
            set_property(&properties, &key, &*flag);
        }
        if let Some(expires) = cookie.expires {
            let date: Retained<AnyObject> = msg_send![class!(NSDate), dateWithTimeIntervalSince1970: expires];
            set_property(&properties, constant(&cookie_keys::NSHTTPCookieExpires), &date);
        }
        match cookie.same_site {
            SameSite::Unspecified => {}
            SameSite::Lax => set_property(
                &properties,
                constant(&cookie_keys::NSHTTPCookieSameSitePolicy),
                constant(&cookie_keys::NSHTTPCookieSameSiteLax),
            ),
            SameSite::Strict => set_property(
                &properties,
                constant(&cookie_keys::NSHTTPCookieSameSitePolicy),
                constant(&cookie_keys::NSHTTPCookieSameSiteStrict),
            ),
            SameSite::None => {
                // Foundation exports no constant for this value; "None" is
                // the policy string cookieWithProperties: accepts.
                let value = ns_string("None")?;
                set_property(&properties, constant(&cookie_keys::NSHTTPCookieSameSitePolicy), &value);
            }
        }
        let built: Option<Retained<AnyObject>> = msg_send![class!(NSHTTPCookie), cookieWithProperties: &*properties];
        built.ok_or_else(|| anyhow!("NSHTTPCookie rejected the properties for cookie {:?}", cookie.name))
    }
}

// MARK: The engine

/// The macOS web engine: a `WKWebView` built with raw objc2 `msg_send`,
/// following `vendor/gpui-pre/examples/native_view.rs`, with a persistent
/// dedicated `WKWebsiteDataStore`.
///
/// Create on the main thread with [`new`](Self::new), attach once through
/// [`WebEngine::attach`], render the returned [`NativeView`], and drop the
/// engine to destroy it (the view detaches when the last handle clone drops).
pub struct WebEngineMacos {
    web_view: Retained<AnyObject>,
    data_store: Retained<AnyObject>,
    native_view: Option<NativeView>,
    /// Retained only for its lifetime: `WKWebView.navigationDelegate` is
    /// weak, so the engine holds its delegate here, declared after
    /// `web_view` so the view drops first.
    _navigation_delegate: Retained<AnyObject>,
}

impl WebEngineMacos {
    /// Creates a web view whose configuration uses the persistent
    /// `WKWebsiteDataStore` for `data_store_identifier` (a UUID string): the
    /// store is isolated from Safari and other apps, shared by all of this
    /// app's web panes, and survives app restarts. The view starts
    /// unparented; [`WebEngine::attach`] hands it to GPUI.
    ///
    /// On macOS < 14, where `dataStoreForIdentifier:` does not exist, the
    /// app-scoped default store is used instead (still persistent and
    /// isolated from Safari) and a warning is logged.
    ///
    /// Must run on the main thread, inside the running app.
    pub fn new(data_store_identifier: &str) -> Result<Self> {
        if !is_uuid_string(data_store_identifier) {
            bail!("the data store identifier must be a UUID string, got {data_store_identifier:?}");
        }
        // SAFETY: every call below happens on the main thread (engines are
        // created from UI code), the classes come from the linked WebKit and
        // Foundation frameworks, and objc2's msg_send retain semantics keep
        // every returned object alive.
        unsafe {
            let configuration: Retained<AnyObject> = {
                let allocated: Allocated<AnyObject> = msg_send![class!(WKWebViewConfiguration), alloc];
                msg_send![allocated, init]
            };
            let store_class = class!(WKWebsiteDataStore);
            let dedicated: Bool = msg_send![store_class, respondsToSelector: sel!(dataStoreForIdentifier:)];
            let data_store: Retained<AnyObject> = if bool::from(dedicated) {
                let identifier = ns_string(data_store_identifier)?;
                let uuid: Option<Retained<AnyObject>> = {
                    let allocated: Allocated<AnyObject> = msg_send![class!(NSUUID), alloc];
                    msg_send![allocated, initWithUUIDString: &*identifier]
                };
                let uuid = uuid.ok_or_else(|| anyhow!("NSUUID rejected {data_store_identifier:?}"))?;
                msg_send![store_class, dataStoreForIdentifier: &*uuid]
            } else {
                tracing::warn!(
                    "WKWebsiteDataStore dataStoreForIdentifier: is unavailable (macOS < 14); using the default data store"
                );
                msg_send![store_class, defaultDataStore]
            };
            let _: () = msg_send![&*configuration, setWebsiteDataStore: &*data_store];
            // Every page reports its background color once per load, so
            // GPUI can paint that color where the native view is still
            // catching up with its element, its title whenever it changes,
            // and the links it leaves to the app.
            let content_controller: Retained<AnyObject> = msg_send![&*configuration, userContentController];
            // WKUserScriptInjectionTime: AtDocumentStart, AtDocumentEnd.
            const AT_DOCUMENT_START: isize = 0;
            const AT_DOCUMENT_END: isize = 1;
            let reporter = page_reporter();
            let scripts: [(&str, &[&str], isize); 3] = [
                (REPORT_BACKGROUND, &[BACKGROUND_HANDLER], AT_DOCUMENT_END),
                (REPORT_TITLE, &[TITLE_HANDLER], AT_DOCUMENT_END),
                // Before the page's own scripts, so window.open is ours first.
                (REPORT_LINKS, &[LINK_HANDLER, FOCUS_HANDLER], AT_DOCUMENT_START),
            ];
            for (source, handlers, at) in scripts {
                let script: Retained<AnyObject> = {
                    let allocated: Allocated<AnyObject> = msg_send![class!(WKUserScript), alloc];
                    msg_send![
                        allocated,
                        initWithSource: &*ns_string(source)?,
                        injectionTime: at,
                        forMainFrameOnly: Bool::YES
                    ]
                };
                let _: () = msg_send![&*content_controller, addUserScript: &*script];
                for handler in handlers {
                    let _: () = msg_send![
                        &*content_controller,
                        addScriptMessageHandler: &*reporter,
                        name: &*ns_string(handler)?
                    ];
                }
            }
            let web_view: Retained<AnyObject> = {
                let allocated: Allocated<AnyObject> = msg_send![class!(WKWebView), alloc];
                msg_send![allocated, initWithFrame: FrameRect::default(), configuration: &*configuration]
            };
            // A web view fills the area its page has not painted yet with the
            // system's text background, which shows as a sliver while it
            // grows (vendor/gpui-pre/examples/native_view.rs).
            let draws_background: Retained<AnyObject> = msg_send![class!(NSNumber), numberWithBool: Bool::NO];
            let _: () = msg_send![
                &*web_view,
                setValue: &*draws_background,
                forKey: &*ns_string("drawsBackground")?
            ];
            // Every navigation — in-page link clicks and redirects included —
            // is reported (see PageNote), so the pane follows the real page.
            // WKWebView holds the delegate weakly; the engine retains it in a
            // struct field.
            let delegate = navigation_delegate();
            let _: () = msg_send![&*web_view, setNavigationDelegate: &*delegate];
            Ok(Self {
                web_view,
                data_store,
                native_view: None,
                _navigation_delegate: delegate,
            })
        }
    }
}

impl WebEngine for WebEngineMacos {
    fn attach(&mut self, window: &mut Window, cx: &mut App) -> Result<NativeView> {
        if self.native_view.is_some() {
            bail!("this web engine is already attached to a window");
        }
        // SAFETY: `web_view` is a live WKWebView (an NSView subclass) that has
        // never been added to a view hierarchy, and this runs on the main
        // thread from window code. GPUI retains and places it from here on.
        let view = unsafe { NativeView::new(NonNull::from(&*self.web_view).cast(), window, cx) }?;
        self.native_view = Some(view.clone());
        Ok(view)
    }

    fn native_view(&self) -> Option<&NativeView> {
        self.native_view.as_ref()
    }

    fn view_ptr(&self) -> Option<usize> {
        Some(Retained::as_ptr(&self.web_view) as usize)
    }

    fn set_corner_radius(&mut self, radius: f32) {
        // GPUI keeps the pane painted outside these corners.
        if let Some(view) = &self.native_view {
            view.set_corner_radius(gpui::px(radius));
        }
        // SAFETY: main thread; a live WKWebView, which is layer-backed once
        // wantsLayer is set.
        unsafe {
            let _: () = msg_send![&*self.web_view, setWantsLayer: Bool::YES];
            let layer: Option<Retained<AnyObject>> = msg_send![&*self.web_view, layer];
            if let Some(layer) = layer {
                let _: () = msg_send![&*layer, setCornerRadius: f64::from(radius)];
                let _: () = msg_send![&*layer, setMasksToBounds: Bool::from(radius > 0.)];
            }
        }
    }

    fn navigate(&mut self, url: &str) -> Result<()> {
        let url = normalize_url(url).ok_or_else(|| anyhow!("cannot navigate to an empty URL"))?;
        // SAFETY: main thread; live web view; nil-able returns are handled
        // through Option.
        let request: Retained<AnyObject> = unsafe {
            let ns_url: Option<Retained<AnyObject>> = msg_send![class!(NSURL), URLWithString: &*ns_string(&url)?];
            let ns_url = ns_url.ok_or_else(|| anyhow!("invalid URL: {url:?}"))?;
            msg_send![class!(NSURLRequest), requestWithURL: &*ns_url]
        };
        // SAFETY: main thread; live web view. loadRequest: returns a
        // WKNavigation token, null when the load was rejected.
        let navigation: *mut AnyObject = unsafe { msg_send![&*self.web_view, loadRequest: &*request] };
        if navigation.is_null() {
            bail!("the web view rejected the navigation to {url:?}");
        }
        Ok(())
    }

    fn go_back(&mut self) -> Result<()> {
        // SAFETY: main thread; live web view. goBack is a no-op when there is
        // nowhere to go back to; the returned WKNavigation is unused.
        unsafe {
            let _: *mut AnyObject = msg_send![&*self.web_view, goBack];
        }
        Ok(())
    }

    fn go_forward(&mut self) -> Result<()> {
        // SAFETY: as in go_back.
        unsafe {
            let _: *mut AnyObject = msg_send![&*self.web_view, goForward];
        }
        Ok(())
    }

    fn reload(&mut self) -> Result<()> {
        // SAFETY: as in go_back; reload returns a WKNavigation, unused.
        unsafe {
            let _: *mut AnyObject = msg_send![&*self.web_view, reload];
        }
        Ok(())
    }

    fn state(&self) -> WebViewState {
        // SAFETY: main thread; live web view; every nil-able getter goes
        // through string_value's null check.
        unsafe {
            let ns_url: *mut AnyObject = msg_send![&*self.web_view, URL];
            let url = if ns_url.is_null() {
                String::new()
            } else {
                string_value(msg_send![ns_url, absoluteString])
            };
            let title = string_value(msg_send![&*self.web_view, title]);
            let loading: Bool = msg_send![&*self.web_view, isLoading];
            let can_go_back: Bool = msg_send![&*self.web_view, canGoBack];
            let can_go_forward: Bool = msg_send![&*self.web_view, canGoForward];
            WebViewState {
                url,
                title,
                loading: loading.into(),
                can_go_back: can_go_back.into(),
                can_go_forward: can_go_forward.into(),
            }
        }
    }

    fn evaluate_js(&mut self, js: &str) -> Result<async_channel::Receiver<Result<String>>> {
        // Build the string first, so a failure cannot leave the channel busy.
        let js = ns_string(js)?;
        let (sender, receiver) = async_channel::unbounded();
        eval::begin(sender)?;
        // SAFETY: main thread; live web view. The completion handler is the
        // channel's static one-shot global block (see completion_channel!),
        // which WebKit may copy and calls on the main thread.
        unsafe {
            let _: () = msg_send![
                &*self.web_view,
                evaluateJavaScript: &*js,
                completionHandler: eval::block()
            ];
        }
        Ok(receiver)
    }

    fn screenshot_png(&mut self) -> Result<async_channel::Receiver<Result<Vec<u8>>>> {
        let (sender, receiver) = async_channel::unbounded();
        snapshot::begin(sender)?;
        // SAFETY: main thread; live web view. A null snapshot configuration
        // takes the default; takeSnapshot's completion handler is not
        // nullable, hence the channel's one-shot global block.
        unsafe {
            let _: () = msg_send![
                &*self.web_view,
                takeSnapshotWithConfiguration: ptr::null::<AnyObject>(),
                completionHandler: snapshot::block()
            ];
        }
        Ok(receiver)
    }

    fn set_cookies(&mut self, cookies: &[Cookie]) -> Result<async_channel::Receiver<Result<()>>> {
        for cookie in cookies {
            cookie.validate()?;
        }
        // Build every cookie first, so a rejected property set cannot leave
        // the completion channel busy.
        let built: Vec<Retained<AnyObject>> = cookies.iter().map(ns_http_cookie).collect::<Result<_>>()?;
        let (sender, receiver) = async_channel::unbounded();
        if built.is_empty() {
            sender.try_send(Ok(())).ok();
            return Ok(receiver);
        }
        cookie_set::begin(sender)?;
        // SAFETY: main thread; the data store and its cookie store are live.
        // All but the last setCookie: get a null completion handler (the
        // parameter is nullable); the last one signals the channel, and
        // WebKit's cookie store serializes its work, so the signal means
        // every cookie of the batch landed.
        unsafe {
            let store: Retained<AnyObject> = msg_send![&*self.data_store, httpCookieStore];
            let last = built.len() - 1;
            for (index, cookie) in built.iter().enumerate() {
                let handler = if index == last {
                    cookie_set::block()
                } else {
                    ptr::null_mut()
                };
                let _: () = msg_send![&*store, setCookie: &**cookie, completionHandler: handler];
            }
        }
        Ok(receiver)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn data_store_identifier_is_a_uuid() {
        assert!(is_uuid_string(DATA_STORE_IDENTIFIER));
    }

    #[test]
    fn background_script_posts_to_the_registered_handler() {
        assert!(REPORT_BACKGROUND.contains(&format!("messageHandlers.{BACKGROUND_HANDLER}.postMessage")));
        assert!(REPORT_BACKGROUND.contains("getComputedStyle"));
        // One report per navigation: a load listener, no observer loop.
        assert!(REPORT_BACKGROUND.contains("addEventListener(\"load\""));
        assert!(!REPORT_BACKGROUND.contains("MutationObserver"));
    }

    #[test]
    fn uuid_validation() {
        assert!(is_uuid_string("48A9E4B0-6C2D-4F1E-9A7B-3D5C8E2F1A04"));
        assert!(is_uuid_string("48a9e4b0-6c2d-4f1e-9a7b-3d5c8e2f1a04"));
        assert!(!is_uuid_string("dev.herdr.app.web-panel"));
        assert!(!is_uuid_string("48A9E4B06C2D4F1E9A7B3D5C8E2F1A04"));
        assert!(!is_uuid_string("48A9E4B0-6C2D-4F1E-9A7B-3D5C8E2F1A0"));
        assert!(!is_uuid_string("48A9E4B0-6C2D-4F1E-9A7B-3D5C8E2F1A04F"));
        assert!(!is_uuid_string("G8A9E4B0-6C2D-4F1E-9A7B-3D5C8E2F1A04"));
        assert!(!is_uuid_string(""));
    }

    #[test]
    fn secure_and_http_only_are_present_means_true() {
        let mut cookie = cookie();
        assert_eq!(secure_property(&cookie), Some("TRUE"));
        assert_eq!(http_only_property(&cookie), Some("TRUE"));
        cookie.secure = false;
        cookie.http_only = false;
        assert_eq!(secure_property(&cookie), None);
        assert_eq!(http_only_property(&cookie), None);
    }
}
