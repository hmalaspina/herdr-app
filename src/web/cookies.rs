//! Step 4: import session cookies from the Chrome, Safari and Firefox
//! stores on macOS into a [`WebEngine`]'s website data store
//! (herdr-notes/design-web-panel.md §3(d), facts in
//! herdr-notes/research-cookies.md).
//!
//! [`read_cookies`] reads a browser store and returns shared [`Cookie`]s;
//! [`import_into`] additionally injects them through
//! [`WebEngine::set_cookies`] and awaits the engine's confirmation. Store
//! formats, per browser:
//!
//! - **Firefox**: `~/Library/Application Support/Firefox/Profiles/*/cookies.sqlite`
//!   (profiles from `profiles.ini`), table `moz_cookies`, plaintext
//!   name/value/host/path, expiry in seconds since 1970. Container cookies
//!   (non-empty `originAttributes`, e.g. `^userContextId=1`) are skipped.
//! - **Chrome**: `~/Library/Application Support/Google/Chrome/<Profile>/Network/Cookies`
//!   (older builds: `<Profile>/Cookies`), table `cookies`. `encrypted_value`
//!   blobs tagged `v10`/`v11` are decrypted with the macOS Keychain item
//!   `Chrome Safe Storage` (account `Chrome`): PBKDF2-HMAC-SHA1, salt
//!   `saltysalt`, 1003 iterations, 16-byte key, AES-128-CBC with an IV of 16
//!   spaces, PKCS7 padding. CHIPS-partitioned rows (non-empty
//!   `top_frame_site_key`) are skipped; untagged or empty `encrypted_value`
//!   falls back to the plaintext `value` column. Expiry is microseconds
//!   since 1601-01-01 UTC.
//! - **Safari**: `~/Library/Cookies/Cookies.binarycookies`, hand-parsed
//!   mixed-endian format (no profiles; the `profile` option is ignored).
//!   Expiry is a f64 in the Cocoa epoch (seconds since 2001-01-01; 0 =
//!   session cookie). The format records no SameSite policy.
//!
//! [`ImportOptions::from`] overrides the browser's base directory with a
//! copy of the profile folder placed anywhere (the real browser folders can
//! be unreadable for an unsigned dev binary — macOS TCC): Firefox treats it
//! as the profile directory itself when it holds `cookies.sqlite`, otherwise
//! as the base directory `profiles.ini` discovery runs in; Chrome treats it
//! as the profile directory itself when it holds `Network/Cookies` or
//! `Cookies`, otherwise as the base directory; Safari takes the directory
//! holding `Cookies.binarycookies` or the file itself.
//!
//! Every store is **copied to a temporary directory** (with its `-wal`/`-shm`
//! sidecars) before it is opened: Chrome locks its store while running and
//! Firefox keeps recent writes in the WAL (research-cookies.md §4). Expired
//! cookies are dropped and the [`ImportOptions::domains`] filter is applied
//! after the read. Non-macOS platforms get an `Err` fallback so
//! cross-platform builds still compile.
//!
//! The reads do file I/O and the Chrome path can trigger a macOS Keychain
//! consent prompt, so call them from a background task rather than the UI
//! thread; the injection itself must stay on the main thread, where
//! [`WebEngine`] lives.

use crate::web::{Cookie, WebEngine};

/// The browser whose cookie store [`read_cookies`] reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Browser {
    Chrome,
    Safari,
    Firefox,
}

/// Which cookies to import, and from where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportOptions {
    /// The browser store to read.
    pub browser: Browser,
    /// The profile to read. Chrome: the profile directory name (default
    /// `"Default"`). Firefox: matched against the `Name`, `Path` or
    /// directory name of the `[ProfileN]` sections of `profiles.ini`
    /// (default: the profile marked `Default=1`, else the first). Safari
    /// has no profiles; the option is ignored.
    pub profile: Option<String>,
    /// Keep only cookies whose domain matches at least one entry. Matching
    /// ignores leading dots and case and is a label-boundary suffix match:
    /// the cookie's domain equals the entry or is a subdomain of it, so
    /// `example.com` keeps `example.com`, `.example.com` and
    /// `sub.example.com`, while `badexample.com` never matches
    /// `example.com`. `None` imports every cookie; `Some(vec![])` imports
    /// none.
    pub domains: Option<Vec<String>>,
    /// Read from a copy of the browser's folder at this path instead of the
    /// real browser directory (which macOS TCC can block for an unsigned
    /// binary). Firefox: the profile directory itself when `<from>` holds
    /// `cookies.sqlite`, otherwise the base directory `profiles.ini`
    /// discovery runs in (`profile` still applies). Chrome: the profile
    /// directory itself when `<from>` holds `Network/Cookies` or `Cookies`,
    /// otherwise the base directory (`profile` still applies); Keychain
    /// decryption is unchanged. Safari: the directory holding
    /// `Cookies.binarycookies`, or the file path itself. `None` reads the
    /// real browser directory, exactly as before.
    pub from: Option<String>,
}

/// Reads the session cookies `opts` selects from the browser store.
///
/// Expired cookies are dropped and the domain filter is applied. On
/// non-macOS platforms this returns
/// `Err("cookies import unsupported on this platform")`.
pub fn read_cookies(opts: &ImportOptions) -> Result<Vec<Cookie>, String> {
    platform::read_cookies(opts)
}

/// Reads the cookies `opts` selects and injects them into `engine` through
/// [`WebEngine::set_cookies`], awaiting the engine's confirmation. Returns
/// the number of cookies injected.
///
/// **The caller must await the returned future to completion before any
/// navigation**: the engine confirms the batch asynchronously and a
/// navigation that races it can miss the cookies (research-cookies.md §2).
///
/// Note on the signature: the engine is `&mut dyn WebEngine` because
/// [`WebEngine::set_cookies`] takes `&mut self` (a shared `&dyn WebEngine`
/// cannot call it).
pub async fn import_into(engine: &mut dyn WebEngine, opts: &ImportOptions) -> Result<usize, String> {
    import_into_with(engine, opts, read_cookies).await
}

/// [`import_into`] with an injectable cookie source, so tests can drive the
/// injection path without real browser stores.
async fn import_into_with(
    engine: &mut dyn WebEngine,
    opts: &ImportOptions,
    read: impl FnOnce(&ImportOptions) -> Result<Vec<Cookie>, String>,
) -> Result<usize, String> {
    let cookies = read(opts)?;
    let count = cookies.len();
    let receiver = engine
        .set_cookies(&cookies)
        .map_err(|error| format!("set_cookies failed: {error:#}"))?;
    receiver
        .recv()
        .await
        .map_err(|error| format!("cookie injection channel closed: {error}"))?
        .map_err(|error| format!("cookie injection failed: {error:#}"))?;
    Ok(count)
}

/// The macOS store readers. Everything here is `pub(super)` so the unit
/// tests can drive the parsers with fixtures instead of real browser
/// profiles (and never touch the real Keychain).
#[cfg(target_os = "macos")]
mod platform {
    use super::{Browser, ImportOptions};
    use crate::web::{Cookie, SameSite};
    use rusqlite::Connection;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(super) fn read_cookies(opts: &ImportOptions) -> Result<Vec<Cookie>, String> {
        let home = home_dir()?;
        let now = now_unix()?;
        read_from(&home, opts, now)
    }

    /// The whole import against a given home directory, with the current
    /// time injected: store read, then validation, expired-cookie dropping
    /// and the domain filter.
    pub(super) fn read_from(home: &Path, opts: &ImportOptions, now_unix: f64) -> Result<Vec<Cookie>, String> {
        let cookies = match opts.browser {
            Browser::Firefox => firefox_read(home, opts)?,
            Browser::Chrome => chrome_read(home, opts)?,
            Browser::Safari => safari_read(home, opts)?,
        };
        Ok(filter_cookies(cookies, opts.domains.as_deref(), now_unix))
    }

    /// Drops cookies that fail [`Cookie::validate`] or are expired at
    /// `now_unix`, then applies the domain filter.
    pub(super) fn filter_cookies(cookies: Vec<Cookie>, domains: Option<&[String]>, now_unix: f64) -> Vec<Cookie> {
        cookies
            .into_iter()
            .filter(|cookie| match cookie.validate() {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!("skipping invalid imported cookie: {error:#}");
                    false
                }
            })
            .filter(|cookie| !cookie.is_expired(now_unix))
            .filter(|cookie| domains.is_none_or(|domains| domains.iter().any(|domain| domain_matches(&cookie.domain, domain))))
            .collect()
    }

    /// Domain-suffix match at a label boundary, leading dots and case
    /// ignored: the cookie's domain equals the filter entry or is a
    /// subdomain of it (see [`ImportOptions::domains`]).
    pub(super) fn domain_matches(cookie_domain: &str, filter: &str) -> bool {
        let cookie = cookie_domain.strip_prefix('.').unwrap_or(cookie_domain).to_ascii_lowercase();
        let filter = filter.strip_prefix('.').unwrap_or(filter).to_ascii_lowercase();
        cookie == filter
            || cookie.len() > filter.len()
                && cookie.ends_with(&filter)
                && cookie.as_bytes()[cookie.len() - filter.len() - 1] == b'.'
    }

    fn home_dir() -> Result<PathBuf, String> {
        std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| "HOME is not set; cannot locate browser cookie stores".to_owned())
    }

    fn now_unix() -> Result<f64, String> {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .map_err(|error| format!("system clock is before the Unix epoch: {error}"))
    }

    /// A disposable copy of a browser cookie store. Chrome locks its store
    /// while running and Firefox keeps recent writes in the WAL, so the
    /// store is copied (with its `-wal`/`-shm` sidecars) before it is opened
    /// (research-cookies.md §4). The copy is deleted on drop.
    struct TempCopy {
        dir: PathBuf,
        db: PathBuf,
    }

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    impl TempCopy {
        fn new(source: &Path) -> Result<Self, String> {
            let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("herdr-cookies-{}-{unique}", std::process::id()));
            fs::create_dir_all(&dir).map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
            let file_name = source
                .file_name()
                .ok_or_else(|| format!("{} has no file name", source.display()))?;
            let db = dir.join(file_name);
            fs::copy(source, &db)
                .map_err(|error| format!("cannot copy {} to {}: {error}", source.display(), db.display()))?;
            for sidecar in ["-wal", "-shm"] {
                let mut from = source.as_os_str().to_os_string();
                from.push(sidecar);
                let from = PathBuf::from(from);
                if from.exists() {
                    let mut to = db.as_os_str().to_os_string();
                    to.push(sidecar);
                    let to = PathBuf::from(to);
                    fs::copy(&from, &to)
                        .map_err(|error| format!("cannot copy {} to {}: {error}", from.display(), to.display()))?;
                }
            }
            Ok(Self { dir, db })
        }
    }

    impl Drop for TempCopy {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// Opens a copied store. The copy is opened read-write so SQLite can
    /// replay a copied WAL (a read-only open cannot recover one), then
    /// locked to read-only queries; the copy is disposable either way.
    fn open_copy(db: &Path) -> Result<Connection, String> {
        let connection = Connection::open(db).map_err(|error| format!("cannot open {}: {error}", db.display()))?;
        connection
            .execute_batch("PRAGMA query_only = ON;")
            .map_err(|error| format!("cannot lock {}: {error}", db.display()))?;
        Ok(connection)
    }

    // ------------------------------------------------------------------
    // Firefox
    // ------------------------------------------------------------------

    /// A `[ProfileN]` section of `profiles.ini`.
    pub(super) struct FirefoxProfile {
        pub(super) name: String,
        /// The `Path` value as written in `profiles.ini`.
        pub(super) raw_path: String,
        /// The resolved profile directory.
        pub(super) path: PathBuf,
        pub(super) is_default: bool,
    }

    /// The Firefox base directory: `opts.from` when given (a copy of the
    /// browser folder anywhere), else `~/Library/Application Support/Firefox`.
    fn firefox_base(home: &Path, opts: &ImportOptions) -> PathBuf {
        match opts.from.as_deref() {
            Some(from) => PathBuf::from(from),
            None => home.join("Library").join("Application Support").join("Firefox"),
        }
    }

    /// `~/Library/Application Support/Firefox` (or `opts.from`): profiles
    /// from `profiles.ini`, cookies from the selected profile's
    /// `cookies.sqlite` (plaintext, research-cookies.md §1). A `from`
    /// directory that itself holds `cookies.sqlite` is the profile directory
    /// and skips `profiles.ini` discovery.
    pub(super) fn firefox_read(home: &Path, opts: &ImportOptions) -> Result<Vec<Cookie>, String> {
        let base = firefox_base(home, opts);
        let profile = if opts.from.is_some() && base.join("cookies.sqlite").exists() {
            base.clone()
        } else {
            let ini = base.join("profiles.ini");
            let content = fs::read_to_string(&ini).map_err(|error| format!("cannot read {}: {error}", ini.display()))?;
            let profiles = parse_profiles_ini(&content, &base);
            select_profile(&profiles, opts.profile.as_deref())?.to_path_buf()
        };
        let db = profile.join("cookies.sqlite");
        if !db.exists() {
            return Err(format!("{} does not exist (has Firefox run once?)", db.display()));
        }
        firefox_read_db(&db)
    }

    /// Parses the `[ProfileN]` sections of `profiles.ini`. `IsRelative=1`
    /// paths resolve against the Firefox directory; anything else is
    /// absolute. `[General]` and `[Install…]` sections are ignored.
    pub(super) fn parse_profiles_ini(content: &str, base: &Path) -> Vec<FirefoxProfile> {
        #[derive(Default)]
        struct Section {
            name: String,
            path: String,
            is_relative: bool,
            is_default: bool,
        }
        fn finish(section: Section, base: &Path, profiles: &mut Vec<FirefoxProfile>) {
            if section.path.is_empty() {
                return;
            }
            let path = if section.is_relative {
                base.join(&section.path)
            } else {
                PathBuf::from(&section.path)
            };
            profiles.push(FirefoxProfile {
                name: section.name,
                raw_path: section.path,
                path,
                is_default: section.is_default,
            });
        }

        let mut profiles = Vec::new();
        let mut current: Option<Section> = None;
        for line in content.lines() {
            let line = line.trim();
            if line.starts_with('[') && line.ends_with(']') {
                if let Some(section) = current.take() {
                    finish(section, base, &mut profiles);
                }
                current = line[1..line.len() - 1].starts_with("Profile").then(Section::default);
                continue;
            }
            let Some(section) = current.as_mut() else {
                continue;
            };
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "Name" => section.name = value.trim().to_owned(),
                "Path" => section.path = value.trim().to_owned(),
                "IsRelative" => section.is_relative = value.trim() == "1",
                "Default" => section.is_default = value.trim() == "1",
                _ => {}
            }
        }
        if let Some(section) = current.take() {
            finish(section, base, &mut profiles);
        }
        profiles
    }

    /// Selects the profile `requested` names (by `Name`, by the `Path` as
    /// written in `profiles.ini`, or by directory name), or — when
    /// `requested` is `None` — the default profile (the one marked
    /// `Default=1`, else the first).
    pub(super) fn select_profile<'a>(
        profiles: &'a [FirefoxProfile],
        requested: Option<&str>,
    ) -> Result<&'a Path, String> {
        if profiles.is_empty() {
            return Err("profiles.ini lists no Firefox profiles".to_owned());
        }
        if let Some(requested) = requested {
            return profiles
                .iter()
                .find(|profile| {
                    profile.name == requested
                        || profile.raw_path == requested
                        || profile.path == Path::new(requested)
                        || profile.path.file_name().is_some_and(|name| name == requested)
                })
                .map(|profile| profile.path.as_path())
                .ok_or_else(|| {
                    let available = profiles
                        .iter()
                        .map(|profile| profile.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("no Firefox profile matches {requested:?}; available: {available}")
                });
        }
        profiles
            .iter()
            .find(|profile| profile.is_default)
            .or_else(|| profiles.first())
            .map(|profile| profile.path.as_path())
            .ok_or_else(|| "profiles.ini lists no Firefox profiles".to_owned())
    }

    /// One row of Firefox's `moz_cookies` table.
    struct FirefoxRow {
        name: String,
        value: String,
        host: String,
        path: String,
        expiry: i64,
        is_secure: i64,
        is_http_only: i64,
        same_site: i64,
        origin_attributes: String,
    }

    impl FirefoxRow {
        fn into_cookie(self) -> Cookie {
            Cookie {
                name: self.name,
                value: self.value,
                domain: self.host,
                path: self.path,
                // Firefox records no session flag; an expiry of 0 is treated
                // as a session cookie. Expiry is seconds since 1970.
                expires: (self.expiry > 0).then_some(self.expiry as f64),
                secure: self.is_secure != 0,
                http_only: self.is_http_only != 0,
                same_site: firefox_same_site(self.same_site),
            }
        }
    }

    /// Firefox `moz_cookies.sameSite`: 0 = None, 1 = Lax, 2 = Strict.
    fn firefox_same_site(value: i64) -> SameSite {
        match value {
            0 => SameSite::None,
            1 => SameSite::Lax,
            2 => SameSite::Strict,
            _ => SameSite::Unspecified,
        }
    }

    /// Reads a Firefox `cookies.sqlite` (a copy is made first, WAL
    /// sidecars included). Container/partitioned cookies — any non-empty
    /// `originAttributes`, e.g. `^userContextId=1` — are skipped: they
    /// belong to a container this webview does not have.
    pub(super) fn firefox_read_db(db: &Path) -> Result<Vec<Cookie>, String> {
        let copy = TempCopy::new(db)?;
        let connection = open_copy(&copy.db)?;
        let mut statement = connection
            .prepare(
                "SELECT name, value, host, path, expiry, isSecure, isHttpOnly, sameSite, originAttributes \
                 FROM moz_cookies",
            )
            .map_err(|error| format!("cannot query {}: {error}", db.display()))?;
        let rows = statement
            .query_map([], |row| {
                Ok(FirefoxRow {
                    name: row.get("name")?,
                    value: row.get("value")?,
                    host: row.get("host")?,
                    path: row.get("path")?,
                    expiry: row.get("expiry")?,
                    is_secure: row.get("isSecure")?,
                    is_http_only: row.get("isHttpOnly")?,
                    same_site: row.get("sameSite")?,
                    origin_attributes: row.get("originAttributes")?,
                })
            })
            .map_err(|error| format!("cannot query {}: {error}", db.display()))?;
        let mut cookies = Vec::new();
        for row in rows {
            let row = row.map_err(|error| format!("cannot read a row of {}: {error}", db.display()))?;
            if !row.origin_attributes.is_empty() {
                continue;
            }
            cookies.push(row.into_cookie());
        }
        Ok(cookies)
    }

    // ------------------------------------------------------------------
    // Chrome
    // ------------------------------------------------------------------

    /// One row of Chrome's `cookies` table.
    pub(super) struct ChromeRow {
        pub(super) host: String,
        pub(super) name: String,
        pub(super) value: String,
        pub(super) encrypted_value: Vec<u8>,
        pub(super) path: String,
        pub(super) expires_utc: i64,
        pub(super) has_expires: bool,
        pub(super) is_secure: i64,
        pub(super) is_httponly: i64,
        pub(super) samesite: i64,
        pub(super) top_frame_site_key: String,
    }

    impl ChromeRow {
        /// Whether `encrypted_value` carries a `v10`/`v11`-tagged
        /// ciphertext. Untagged or empty `encrypted_value` means the
        /// plaintext `value` column holds the cookie (research-cookies.md
        /// §4).
        pub(super) fn needs_decryption(&self) -> bool {
            self.encrypted_value.starts_with(b"v10") || self.encrypted_value.starts_with(b"v11")
        }

        /// Converts the row, or `Ok(None)` for a CHIPS-partitioned row (a
        /// non-empty `top_frame_site_key`): partitioned cookies do not
        /// replay in a fresh webview (research-cookies.md §4).
        pub(super) fn to_cookie(&self, secret: Option<&[u8]>) -> Result<Option<Cookie>, String> {
            if !self.top_frame_site_key.is_empty() {
                return Ok(None);
            }
            let value = if self.needs_decryption() {
                let secret = secret.ok_or_else(|| {
                    format!("cookie {}@{}: no secret for an encrypted value", self.name, self.host)
                })?;
                decrypt_chrome_value(&self.encrypted_value, secret)
                    .map_err(|error| format!("cookie {}@{}: {error}", self.name, self.host))?
            } else {
                self.value.clone()
            };
            Ok(Some(Cookie {
                name: self.name.clone(),
                value,
                domain: self.host.clone(),
                path: self.path.clone(),
                // `expires_utc` is microseconds since 1601-01-01 UTC; a row
                // without `has_expires` (or with a zero expiry) is a session
                // cookie.
                expires: (self.has_expires && self.expires_utc > 0)
                    .then_some(chrome_expiry_to_unix(self.expires_utc)),
                secure: self.is_secure != 0,
                http_only: self.is_httponly != 0,
                same_site: chrome_same_site(self.samesite),
            }))
        }
    }

    /// The Chrome cookie store for `opts.profile` (default `Default`):
    /// `<Profile>/Network/Cookies`, falling back to the older
    /// `<Profile>/Cookies`. `opts.from` replaces the base directory
    /// (`~/Library/Application Support/Google/Chrome`); a `from` directory
    /// that itself holds `Network/Cookies` or `Cookies` is the profile
    /// directory and is used directly.
    pub(super) fn chrome_db_path(home: &Path, opts: &ImportOptions) -> Result<PathBuf, String> {
        let profile = opts.profile.as_deref().unwrap_or("Default");
        let base = match opts.from.as_deref() {
            Some(from) => {
                let from = PathBuf::from(from);
                let network = from.join("Network").join("Cookies");
                if network.exists() {
                    return Ok(network);
                }
                let legacy = from.join("Cookies");
                if legacy.exists() {
                    return Ok(legacy);
                }
                from
            }
            None => home.join("Library").join("Application Support").join("Google").join("Chrome"),
        };
        let profile_dir = base.join(profile);
        let network = profile_dir.join("Network").join("Cookies");
        if network.exists() {
            return Ok(network);
        }
        let legacy = profile_dir.join("Cookies");
        if legacy.exists() {
            return Ok(legacy);
        }
        Err(format!(
            "no Chrome cookie store for profile {profile:?} (looked for {} and {})",
            network.display(),
            legacy.display()
        ))
    }

    /// Reads the Chrome store, reading the Keychain secret only when a row
    /// actually needs decryption.
    pub(super) fn chrome_read(home: &Path, opts: &ImportOptions) -> Result<Vec<Cookie>, String> {
        chrome_read_with(home, opts, keychain_secret)
    }

    /// [`chrome_read`] with an injectable secret source, so tests never
    /// touch the real Keychain. `secret` is called at most once, and only
    /// when an imported (non-CHIPS) row carries a `v10`/`v11` value.
    pub(super) fn chrome_read_with(
        home: &Path,
        opts: &ImportOptions,
        secret: impl FnOnce() -> Result<Vec<u8>, String>,
    ) -> Result<Vec<Cookie>, String> {
        let path = chrome_db_path(home, opts)?;
        let rows = chrome_read_rows(&path)?;
        let needs_secret = rows
            .iter()
            .any(|row| row.top_frame_site_key.is_empty() && row.needs_decryption());
        let secret = if needs_secret { Some(secret()?) } else { None };
        let mut cookies = Vec::new();
        for row in &rows {
            if let Some(cookie) = row.to_cookie(secret.as_deref())? {
                cookies.push(cookie);
            }
        }
        Ok(cookies)
    }

    /// The macOS Keychain generic-password item Chrome encrypts cookie
    /// values with: service `Chrome Safe Storage`, account `Chrome`
    /// (research-cookies.md §1). Reading it can trigger a user-consent
    /// prompt; the item is absent if Chrome never ran.
    fn keychain_secret() -> Result<Vec<u8>, String> {
        security_framework::passwords::generic_password(
            security_framework::passwords::PasswordOptions::new_generic_password(
                "Chrome Safe Storage",
                "Chrome",
            ),
        )
        .map_err(|error| {
            format!(
                "cannot read the \"Chrome Safe Storage\" keychain item (has Chrome run once? macOS may ask for consent): {error}"
            )
        })
    }

    /// Reads every row of a Chrome `Cookies` store (a copy is made first).
    pub(super) fn chrome_read_rows(db: &Path) -> Result<Vec<ChromeRow>, String> {
        let copy = TempCopy::new(db)?;
        let connection = open_copy(&copy.db)?;
        let mut statement = connection
            .prepare(
                "SELECT host_key, name, value, encrypted_value, path, expires_utc, has_expires, \
                 is_secure, is_httponly, samesite, top_frame_site_key FROM cookies",
            )
            .map_err(|error| format!("cannot query {}: {error}", db.display()))?;
        let rows = statement
            .query_map([], |row| {
                Ok(ChromeRow {
                    host: row.get("host_key")?,
                    name: row.get("name")?,
                    value: row.get("value")?,
                    encrypted_value: row.get("encrypted_value")?,
                    path: row.get("path")?,
                    expires_utc: row.get("expires_utc")?,
                    has_expires: row.get::<_, i64>("has_expires")? != 0,
                    is_secure: row.get("is_secure")?,
                    is_httponly: row.get("is_httponly")?,
                    samesite: row.get("samesite")?,
                    top_frame_site_key: row.get("top_frame_site_key")?,
                })
            })
            .map_err(|error| format!("cannot query {}: {error}", db.display()))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("cannot read a row of {}: {error}", db.display()))
    }

    /// Microseconds since 1601-01-01 UTC to Unix seconds.
    pub(super) fn chrome_expiry_to_unix(expires_utc: i64) -> f64 {
        expires_utc as f64 / 1_000_000.0 - 11_644_473_600.0
    }

    /// Chrome `cookies.samesite`: -1 unspecified, 0 None, 1 Lax, 2 Strict.
    fn chrome_same_site(value: i64) -> SameSite {
        match value {
            0 => SameSite::None,
            1 => SameSite::Lax,
            2 => SameSite::Strict,
            _ => SameSite::Unspecified,
        }
    }

    /// The AES-128-CBC key Chrome derives on macOS: PBKDF2-HMAC-SHA1 of the
    /// Keychain secret, salt `saltysalt`, 1003 iterations, 16 bytes
    /// (research-cookies.md §1). Takes the secret as a parameter so unit
    /// tests never touch the real Keychain.
    pub(super) fn chrome_key(secret: &[u8]) -> [u8; 16] {
        let mut key = [0u8; 16];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(secret, b"saltysalt", 1003, &mut key);
        key
    }

    /// Decrypts a `v10`/`v11`-tagged `encrypted_value` (some macOS profiles
    /// emit `v11`; it is treated the same). The IV is 16 ASCII spaces and
    /// the padding is PKCS7; a padding error means the secret is wrong — the
    /// check is self-validating (research-cookies.md §4).
    pub(super) fn decrypt_chrome_value(encrypted_value: &[u8], secret: &[u8]) -> Result<String, String> {
        use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
        let ciphertext = encrypted_value
            .strip_prefix(b"v10")
            .or_else(|| encrypted_value.strip_prefix(b"v11"))
            .ok_or_else(|| "unsupported encrypted_value tag (expected v10/v11)".to_owned())?;
        let key = chrome_key(secret);
        let iv = [0x20u8; 16];
        let mut buffer = ciphertext.to_vec();
        let plaintext = cbc::Decryptor::<aes::Aes128>::new((&key).into(), (&iv).into())
            .decrypt_padded_mut::<Pkcs7>(&mut buffer)
            .map_err(|error| format!("decryption failed (wrong Chrome Safe Storage secret?): {error}"))?;
        String::from_utf8(plaintext.to_vec()).map_err(|error| format!("decrypted value is not UTF-8: {error}"))
    }

    // ------------------------------------------------------------------
    // Safari
    // ------------------------------------------------------------------

    /// Safari's `~/Library/Cookies/Cookies.binarycookies` (or `opts.from`).
    /// Safari has no profiles; the `profile` option is ignored.
    pub(super) fn safari_read(home: &Path, opts: &ImportOptions) -> Result<Vec<Cookie>, String> {
        let path = safari_path(home, opts);
        let bytes = fs::read(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        safari_parse(&bytes)
    }

    /// The Safari store path: `opts.from` when given — the directory holding
    /// `Cookies.binarycookies`, or the file path itself — else
    /// `~/Library/Cookies/Cookies.binarycookies`.
    fn safari_path(home: &Path, opts: &ImportOptions) -> PathBuf {
        match opts.from.as_deref() {
            Some(from) => {
                let from = Path::new(from);
                if from.is_dir() {
                    from.join("Cookies.binarycookies")
                } else {
                    from.to_path_buf()
                }
            }
            None => home.join("Library").join("Cookies").join("Cookies.binarycookies"),
        }
    }

    /// Parses the mixed-endian `Cookies.binarycookies` format
    /// (research-cookies.md §1): `cook` magic, big-endian page count and
    /// page sizes; each page holds little-endian records whose string
    /// offsets are relative to the record start. The trailing checksum is
    /// ignored.
    pub(super) fn safari_parse(bytes: &[u8]) -> Result<Vec<Cookie>, String> {
        if bytes.len() < 8 || &bytes[..4] != b"cook" {
            return Err("not a Cookies.binarycookies file (bad magic)".to_owned());
        }
        let page_count = be_u32(bytes, 4)? as usize;
        let mut position = 8;
        let mut page_sizes = Vec::with_capacity(page_count);
        for _ in 0..page_count {
            page_sizes.push(be_u32(bytes, position)? as usize);
            position += 4;
        }
        let mut cookies = Vec::new();
        for size in page_sizes {
            let page = bytes
                .get(position..position + size)
                .ok_or_else(|| "page extends past the end of the file".to_owned())?;
            safari_parse_page(page, &mut cookies)?;
            position += size;
        }
        Ok(cookies)
    }

    fn safari_parse_page(page: &[u8], cookies: &mut Vec<Cookie>) -> Result<(), String> {
        if page.len() < 8 || page[..4] != [0x00, 0x00, 0x01, 0x00] {
            return Err("bad cookie page tag".to_owned());
        }
        let record_count = le_u32(page, 4)? as usize;
        for index in 0..record_count {
            let offset = le_u32(page, 8 + index * 4)? as usize;
            let record = page
                .get(offset..)
                .ok_or_else(|| "record offset past the end of the page".to_owned())?;
            cookies.push(safari_parse_record(record)?);
        }
        Ok(())
    }

    /// One record, all little-endian: u32 size, u32 unknown, u32 flags
    /// (`0x1` Secure, `0x4` HttpOnly), u32 unknown, four u32 string offsets
    /// (domain, name, path, value; relative to the record start), 8 zero
    /// bytes, f64 expiry and f64 creation in the Cocoa epoch (seconds since
    /// 2001-01-01; 0 = session cookie).
    fn safari_parse_record(record: &[u8]) -> Result<Cookie, String> {
        let size = le_u32(record, 0)? as usize;
        let record = record
            .get(..size)
            .ok_or_else(|| "record size past the end of the page".to_owned())?;
        if record.len() < 56 {
            return Err("record smaller than its 56-byte header".to_owned());
        }
        let flags = le_u32(record, 8)?;
        let domain_offset = le_u32(record, 16)? as usize;
        let name_offset = le_u32(record, 20)? as usize;
        let path_offset = le_u32(record, 24)? as usize;
        let value_offset = le_u32(record, 28)? as usize;
        let expiry = le_f64(record, 40)?;
        let string = |offset: usize| -> Result<String, String> {
            let bytes = record
                .get(offset..)
                .ok_or_else(|| "string offset past the end of the record".to_owned())?;
            let end = bytes
                .iter()
                .position(|byte| *byte == 0)
                .ok_or_else(|| "unterminated string in record".to_owned())?;
            String::from_utf8(bytes[..end].to_vec()).map_err(|error| format!("cookie string is not UTF-8: {error}"))
        };
        Ok(Cookie {
            name: string(name_offset)?,
            value: string(value_offset)?,
            domain: string(domain_offset)?,
            path: string(path_offset)?,
            // Cocoa epoch (2001-01-01) to Unix epoch; 0 is a session cookie.
            expires: (expiry != 0.0).then_some(expiry + 978_307_200.0),
            secure: flags & 0x1 != 0,
            http_only: flags & 0x4 != 0,
            // The format records no SameSite policy.
            same_site: SameSite::Unspecified,
        })
    }

    /// Hand-rolled fixed-width reads (no byteorder/nom dependency).
    fn read_array<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], String> {
        let slice = bytes.get(offset..offset + N).ok_or_else(|| {
            format!("read of {N} bytes at offset {offset} past the end ({} bytes)", bytes.len())
        })?;
        let mut array = [0u8; N];
        array.copy_from_slice(slice);
        Ok(array)
    }

    fn be_u32(bytes: &[u8], offset: usize) -> Result<u32, String> {
        Ok(u32::from_be_bytes(read_array(bytes, offset)?))
    }

    fn le_u32(bytes: &[u8], offset: usize) -> Result<u32, String> {
        Ok(u32::from_le_bytes(read_array(bytes, offset)?))
    }

    fn le_f64(bytes: &[u8], offset: usize) -> Result<f64, String> {
        Ok(f64::from_le_bytes(read_array(bytes, offset)?))
    }
}

/// Non-macOS platforms have no supported cookie store yet; the fallback
/// keeps cross-platform builds compiling.
#[cfg(not(target_os = "macos"))]
mod platform {
    use super::{Cookie, ImportOptions};

    pub(super) fn read_cookies(_opts: &ImportOptions) -> Result<Vec<Cookie>, String> {
        Err("cookies import unsupported on this platform".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{SameSite, WebViewState};
    use anyhow::anyhow;
    use gpui::{App, NativeView, Window};

    /// A minimal `block_on` for the async tests: parks the thread until the
    /// future's waker fires. Avoids pulling an executor crate in for tests.
    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        use std::sync::Arc;
        use std::task::{Context, Poll, Wake, Waker};
        struct ThreadWake(std::thread::Thread);
        impl Wake for ThreadWake {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
        let mut context = Context::from_waker(&waker);
        let mut future = Box::pin(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::park(),
            }
        }
    }

    fn cookie(name: &str) -> Cookie {
        Cookie {
            name: name.to_owned(),
            value: "v".to_owned(),
            domain: ".example.com".to_owned(),
            path: "/".to_owned(),
            expires: None,
            secure: false,
            http_only: false,
            same_site: SameSite::Lax,
        }
    }

    fn opts() -> ImportOptions {
        ImportOptions {
            browser: Browser::Chrome,
            profile: None,
            domains: None,
            from: None,
        }
    }

    /// A fake engine that records the cookies it receives and resolves the
    /// `set_cookies` receiver from a helper thread, so the tests can prove
    /// `import_into` really awaits the engine's confirmation.
    #[derive(Default)]
    struct FakeEngine {
        received: Vec<Cookie>,
        fail_set: Option<String>,
        fail_inject: Option<String>,
        inject_delay_ms: u64,
    }

    impl WebEngine for FakeEngine {
        fn attach(&mut self, _: &mut Window, _: &mut App) -> anyhow::Result<NativeView> {
            Err(anyhow!("no window in tests"))
        }

        fn native_view(&self) -> Option<&NativeView> {
            None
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

        fn state(&self) -> WebViewState {
            WebViewState::default()
        }

        fn evaluate_js(&mut self, _: &str) -> anyhow::Result<async_channel::Receiver<anyhow::Result<String>>> {
            Err(anyhow!("no web view in tests"))
        }

        fn screenshot_png(&mut self) -> anyhow::Result<async_channel::Receiver<anyhow::Result<Vec<u8>>>> {
            Err(anyhow!("no web view in tests"))
        }

        fn set_cookies(&mut self, cookies: &[Cookie]) -> anyhow::Result<async_channel::Receiver<anyhow::Result<()>>> {
            if let Some(message) = &self.fail_set {
                return Err(anyhow!("{message}"));
            }
            self.received = cookies.to_vec();
            let (sender, receiver) = async_channel::unbounded();
            let fail = self.fail_inject.clone();
            let delay = self.inject_delay_ms;
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(delay));
                let result = match fail {
                    Some(message) => Err(anyhow!("{message}")),
                    None => Ok(()),
                };
                sender.try_send(result).ok();
            });
            Ok(receiver)
        }

        fn last_url(&self) -> Option<&str> {
            None
        }

        fn set_last_url(&mut self, _: Option<String>) {}
    }

    #[test]
    fn import_into_awaits_set_cookies_and_returns_the_count() {
        // `import_into` itself delegates to `import_into_with` with
        // `read_cookies`; the injectable reader lets the test drive the same
        // code path without a real browser store.
        let cookies = vec![cookie("a"), cookie("b")];
        let mut engine = FakeEngine {
            inject_delay_ms: 50,
            ..FakeEngine::default()
        };
        let start = std::time::Instant::now();
        let count = block_on(import_into_with(&mut engine, &opts(), |_| Ok(cookies.clone()))).unwrap();
        assert_eq!(count, 2);
        assert_eq!(engine.received, cookies);
        assert!(
            start.elapsed() >= std::time::Duration::from_millis(50),
            "import_into returned before the engine confirmed the batch"
        );
    }

    #[test]
    fn import_into_propagates_read_errors_without_touching_the_engine() {
        let mut engine = FakeEngine::default();
        let error = block_on(import_into_with(&mut engine, &opts(), |_| Err("no store".to_owned()))).unwrap_err();
        assert!(error.contains("no store"));
        assert!(engine.received.is_empty());
    }

    #[test]
    fn import_into_propagates_set_cookies_errors() {
        let mut engine = FakeEngine {
            fail_set: Some("cookie channel busy".to_owned()),
            ..FakeEngine::default()
        };
        let error = block_on(import_into_with(&mut engine, &opts(), |_| Ok(vec![cookie("a")]))).unwrap_err();
        assert!(error.contains("cookie channel busy"));
    }

    #[test]
    fn import_into_propagates_injection_failures() {
        let mut engine = FakeEngine {
            fail_inject: Some("webkit rejected the batch".to_owned()),
            ..FakeEngine::default()
        };
        let error = block_on(import_into_with(&mut engine, &opts(), |_| Ok(vec![cookie("a")]))).unwrap_err();
        assert!(error.contains("webkit rejected the batch"));
        assert_eq!(engine.received.len(), 1);
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn non_macos_platforms_are_unsupported() {
        assert_eq!(
            read_cookies(&opts()).unwrap_err(),
            "cookies import unsupported on this platform"
        );
    }

    // ------------------------------------------------------------------
    // macOS store fixtures
    // ------------------------------------------------------------------

    #[cfg(target_os = "macos")]
    use std::path::{Path, PathBuf};
    #[cfg(target_os = "macos")]
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 2027-01-15, the "now" the fixture expiries are compared against.
    #[cfg(target_os = "macos")]
    const NOW: f64 = 1_800_000_000.0;
    /// 2030-01-01T00:00:00Z, a future expiry in Unix seconds.
    #[cfg(target_os = "macos")]
    const FUTURE: f64 = 1_893_456_000.0;

    #[cfg(target_os = "macos")]
    static FIXTURE_COUNTER: AtomicU64 = AtomicU64::new(0);

    #[cfg(target_os = "macos")]
    fn fixture_dir(name: &str) -> PathBuf {
        let unique = FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("herdr-cookies-test-{}-{unique}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(target_os = "macos")]
    fn macos_opts(browser: Browser) -> ImportOptions {
        ImportOptions {
            browser,
            profile: None,
            domains: None,
            from: None,
        }
    }

    // ----- Firefox -----

    #[cfg(target_os = "macos")]
    const PROFILES_INI: &str = "[General]\nStartWithLastProfile=1\nVersion=2\n\n[Profile0]\nName=default\nIsRelative=1\nPath=Profiles/abc123.default-release\nDefault=1\n\n[Profile1]\nName=other\nIsRelative=1\nPath=Profiles/zzz.other\n\n[InstallABC]\nDefault=Profiles/abc123.default-release\nLocked=1\n";

    #[cfg(target_os = "macos")]
    fn firefox_fixture_home(dir: &Path) -> PathBuf {
        let home = dir.join("home");
        let firefox = home.join("Library/Application Support/Firefox");
        std::fs::create_dir_all(firefox.join("Profiles/abc123.default-release")).unwrap();
        std::fs::create_dir_all(firefox.join("Profiles/zzz.other")).unwrap();
        std::fs::write(firefox.join("profiles.ini"), PROFILES_INI).unwrap();
        home
    }

    #[cfg(target_os = "macos")]
    type FirefoxFixtureRow = (&'static str, &'static str, &'static str, &'static str, &'static str, i64, i64, i64, i64);

    #[cfg(target_os = "macos")]
    fn create_firefox_db(path: &Path, rows: &[FirefoxFixtureRow]) {
        let connection = rusqlite::Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE moz_cookies (
                    id INTEGER PRIMARY KEY,
                    originAttributes TEXT NOT NULL DEFAULT '',
                    name TEXT, value TEXT, host TEXT, path TEXT,
                    expiry INTEGER, lastAccessed INTEGER, creationTime INTEGER,
                    isSecure INTEGER, isHttpOnly INTEGER, sameSite INTEGER,
                    rawSameSite INTEGER, schemeMap INTEGER
                );",
            )
            .unwrap();
        for (origin, name, value, host, cookie_path, expiry, secure, http_only, same_site) in rows {
            connection
                .execute(
                    "INSERT INTO moz_cookies (originAttributes, name, value, host, path, expiry, isSecure, isHttpOnly, sameSite)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    rusqlite::params![origin, name, value, host, cookie_path, expiry, secure, http_only, same_site],
                )
                .unwrap();
        }
    }

    /// The standard Firefox fixture: a future Lax cookie on `.example.com`,
    /// a session cookie (expiry 0) with SameSite=None, a container cookie,
    /// an expired cookie and a Strict cookie on a subdomain.
    #[cfg(target_os = "macos")]
    fn firefox_fixture_rows() -> Vec<FirefoxFixtureRow> {
        vec![
            ("", "session", "abc", ".example.com", "/", FUTURE as i64, 1, 1, 1),
            ("", "plain", "v", "example.com", "/account", 0, 0, 0, 0),
            ("^userContextId=1", "container", "x", "example.com", "/", FUTURE as i64, 0, 0, 0),
            ("", "expired", "x", "example.com", "/", 1_000, 0, 0, 2),
            ("", "strict", "s", "sub.example.com", "/", FUTURE as i64, 0, 0, 2),
        ]
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn profiles_ini_parsing_and_selection() {
        let base = Path::new("/firefox");
        let profiles = platform::parse_profiles_ini(PROFILES_INI, base);
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[0].name, "default");
        assert_eq!(profiles[0].raw_path, "Profiles/abc123.default-release");
        assert_eq!(profiles[0].path, Path::new("/firefox/Profiles/abc123.default-release"));
        assert!(profiles[0].is_default);
        assert_eq!(profiles[1].name, "other");
        assert!(!profiles[1].is_default);

        // No explicit profile: the Default=1 profile wins.
        assert_eq!(
            platform::select_profile(&profiles, None).unwrap(),
            Path::new("/firefox/Profiles/abc123.default-release")
        );
        // Explicit selection by Name, by raw Path and by directory name.
        assert_eq!(
            platform::select_profile(&profiles, Some("other")).unwrap(),
            Path::new("/firefox/Profiles/zzz.other")
        );
        assert_eq!(
            platform::select_profile(&profiles, Some("Profiles/zzz.other")).unwrap(),
            Path::new("/firefox/Profiles/zzz.other")
        );
        assert_eq!(
            platform::select_profile(&profiles, Some("abc123.default-release")).unwrap(),
            Path::new("/firefox/Profiles/abc123.default-release")
        );
        // An unknown profile lists the available names.
        let error = platform::select_profile(&profiles, Some("nope")).unwrap_err();
        assert!(error.contains("default") && error.contains("other"), "{error}");
        // Absolute paths are kept as-is; empty profiles.ini lists nothing.
        let absolute = platform::parse_profiles_ini("[Profile0]\nName=abs\nIsRelative=0\nPath=/abs/path\n", base);
        assert_eq!(absolute[0].path, Path::new("/abs/path"));
        assert!(platform::parse_profiles_ini("[General]\nVersion=2\n", base).is_empty());
        assert!(platform::select_profile(&[], None).is_err());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn firefox_reads_plaintext_cookies_and_skips_containers() {
        let dir = fixture_dir("firefox");
        let home = firefox_fixture_home(&dir);
        create_firefox_db(
            &home.join("Library/Application Support/Firefox/Profiles/abc123.default-release/cookies.sqlite"),
            &firefox_fixture_rows(),
        );
        let cookies = platform::read_from(&home, &macos_opts(Browser::Firefox), NOW).unwrap();
        // The container row and the expired row are gone.
        assert_eq!(cookies.len(), 3, "{cookies:?}");

        let session = cookies.iter().find(|c| c.name == "session").unwrap();
        assert_eq!(session.value, "abc");
        assert_eq!(session.domain, ".example.com"); // leading dot preserved
        assert_eq!(session.path, "/");
        assert_eq!(session.expires, Some(FUTURE));
        assert!(session.secure && session.http_only);
        assert_eq!(session.same_site, SameSite::Lax);

        let plain = cookies.iter().find(|c| c.name == "plain").unwrap();
        assert_eq!(plain.expires, None); // expiry 0 = session cookie
        assert_eq!(plain.path, "/account");
        assert_eq!(plain.same_site, SameSite::None); // Firefox 0 = None
        assert!(!plain.secure && !plain.http_only);

        let strict = cookies.iter().find(|c| c.name == "strict").unwrap();
        assert_eq!(strict.same_site, SameSite::Strict);
        assert_eq!(strict.domain, "sub.example.com");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn firefox_profile_option_selects_the_store() {
        let dir = fixture_dir("firefox-profile");
        let home = firefox_fixture_home(&dir);
        let firefox = home.join("Library/Application Support/Firefox");
        create_firefox_db(&firefox.join("Profiles/abc123.default-release/cookies.sqlite"), &firefox_fixture_rows());
        create_firefox_db(&firefox.join("Profiles/zzz.other/cookies.sqlite"), &[]);

        // Default profile when `profile` is None.
        let cookies = platform::read_from(&home, &macos_opts(Browser::Firefox), NOW).unwrap();
        assert_eq!(cookies.len(), 3);

        // Explicit profile by name reads the other (empty) store.
        let mut options = macos_opts(Browser::Firefox);
        options.profile = Some("other".to_owned());
        let cookies = platform::read_from(&home, &options, NOW).unwrap();
        assert!(cookies.is_empty());

        // Unknown profile: error naming the available profiles.
        options.profile = Some("nope".to_owned());
        let error = platform::read_from(&home, &options, NOW).unwrap_err();
        assert!(error.contains("available"), "{error}");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn firefox_from_reads_a_profile_directory_copy() {
        // `from` is the profile directory itself: it holds cookies.sqlite,
        // so profiles.ini discovery is skipped and the real home is unused.
        let dir = fixture_dir("firefox-from-profile");
        let profile = dir.join("profile-copy");
        std::fs::create_dir_all(&profile).unwrap();
        create_firefox_db(&profile.join("cookies.sqlite"), &firefox_fixture_rows());
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut options = macos_opts(Browser::Firefox);
        options.from = Some(profile.to_string_lossy().into_owned());
        let cookies = platform::read_from(&home, &options, NOW).unwrap();
        assert_eq!(cookies.len(), 3, "{cookies:?}");
        let session = cookies.iter().find(|c| c.name == "session").unwrap();
        assert_eq!(session.value, "abc");
        assert_eq!(session.domain, ".example.com");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn firefox_from_reads_a_base_directory_copy() {
        // `from` is the base directory: the usual profiles.ini discovery
        // runs inside it and the profile option still applies.
        let dir = fixture_dir("firefox-from-base");
        let base = dir.join("firefox-copy");
        std::fs::create_dir_all(base.join("Profiles/abc123.default-release")).unwrap();
        std::fs::create_dir_all(base.join("Profiles/zzz.other")).unwrap();
        std::fs::write(base.join("profiles.ini"), PROFILES_INI).unwrap();
        create_firefox_db(&base.join("Profiles/abc123.default-release/cookies.sqlite"), &firefox_fixture_rows());
        create_firefox_db(&base.join("Profiles/zzz.other/cookies.sqlite"), &[]);
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut options = macos_opts(Browser::Firefox);
        options.from = Some(base.to_string_lossy().into_owned());

        // No explicit profile: the Default=1 profile of the copy wins.
        let cookies = platform::read_from(&home, &options, NOW).unwrap();
        assert_eq!(cookies.len(), 3, "{cookies:?}");

        // The profile option still selects inside the copied base directory.
        options.profile = Some("other".to_owned());
        let cookies = platform::read_from(&home, &options, NOW).unwrap();
        assert!(cookies.is_empty());

        // A `from` directory with neither cookies.sqlite nor profiles.ini
        // fails on the missing profiles.ini inside the copy.
        let empty = dir.join("empty-copy");
        std::fs::create_dir_all(&empty).unwrap();
        options.profile = None;
        options.from = Some(empty.to_string_lossy().into_owned());
        let error = platform::read_from(&home, &options, NOW).unwrap_err();
        assert!(error.contains("profiles.ini"), "{error}");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn firefox_reads_wal_rows_from_the_copy() {
        let dir = fixture_dir("firefox-wal");
        let db = dir.join("cookies.sqlite");
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE moz_cookies (
                    id INTEGER PRIMARY KEY, originAttributes TEXT NOT NULL DEFAULT '',
                    name TEXT, value TEXT, host TEXT, path TEXT, expiry INTEGER,
                    lastAccessed INTEGER, creationTime INTEGER,
                    isSecure INTEGER, isHttpOnly INTEGER, sameSite INTEGER,
                    rawSameSite INTEGER, schemeMap INTEGER
                 );",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO moz_cookies (name, value, host, path, expiry, isSecure, isHttpOnly, sameSite)
                 VALUES ('wal', 'row', 'example.com', '/', 1893456000, 0, 0, 1)",
                [],
            )
            .unwrap();
        // The source connection stays open and un-checkpointed: the row
        // lives only in the -wal sidecar, which the copy must include.
        let mut wal = db.as_os_str().to_os_string();
        wal.push("-wal");
        assert!(PathBuf::from(wal).exists());
        let cookies = platform::firefox_read_db(&db).unwrap();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].name, "wal");
        assert_eq!(cookies[0].value, "row");
        drop(connection);
    }

    // ----- Chrome -----

    #[cfg(target_os = "macos")]
    struct ChromeFixture {
        host: &'static str,
        name: &'static str,
        value: &'static str,
        encrypted_value: Vec<u8>,
        path: &'static str,
        expires_utc: i64,
        has_expires: i64,
        is_secure: i64,
        is_httponly: i64,
        samesite: i64,
        top_frame_site_key: &'static str,
    }

    #[cfg(target_os = "macos")]
    fn chrome_fixture_home(dir: &Path, profile: &str) -> PathBuf {
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("Library/Application Support/Google/Chrome").join(profile)).unwrap();
        home
    }

    #[cfg(target_os = "macos")]
    fn chrome_db(home: &Path, profile: &str, network: bool) -> PathBuf {
        let base = home.join("Library/Application Support/Google/Chrome").join(profile);
        if network {
            std::fs::create_dir_all(base.join("Network")).unwrap();
            base.join("Network/Cookies")
        } else {
            base.join("Cookies")
        }
    }

    #[cfg(target_os = "macos")]
    fn create_chrome_db(path: &Path, rows: &[ChromeFixture]) {
        let connection = rusqlite::Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE cookies (
                    creation_utc INTEGER, host_key TEXT, top_frame_site_key TEXT,
                    name TEXT, value TEXT, encrypted_value BLOB, path TEXT,
                    expires_utc INTEGER, is_secure INTEGER, is_httponly INTEGER,
                    last_access_utc INTEGER, has_expires INTEGER, is_persistent INTEGER,
                    priority INTEGER, samesite INTEGER, source_scheme INTEGER,
                    source_port INTEGER, is_same_party INTEGER
                );",
            )
            .unwrap();
        for row in rows {
            connection
                .execute(
                    "INSERT INTO cookies (host_key, name, value, encrypted_value, path, expires_utc,
                        has_expires, is_secure, is_httponly, samesite, top_frame_site_key)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    rusqlite::params![
                        row.host, row.name, row.value, row.encrypted_value, row.path, row.expires_utc,
                        row.has_expires, row.is_secure, row.is_httponly, row.samesite, row.top_frame_site_key
                    ],
                )
                .unwrap();
        }
    }

    /// Encrypts a plaintext the way Chrome does on macOS, through the
    /// module's own key derivation, so the fixture round-trips through the
    /// real decrypt path. `tag` is `b"v10"` or `b"v11"`.
    #[cfg(target_os = "macos")]
    fn encrypt_chrome_value(plaintext: &str, secret: &[u8], tag: &[u8]) -> Vec<u8> {
        use cbc::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
        let key = platform::chrome_key(secret);
        let iv = [0x20u8; 16];
        let mut buffer = vec![0u8; plaintext.len() + 16];
        buffer[..plaintext.len()].copy_from_slice(plaintext.as_bytes());
        let ciphertext = cbc::Encryptor::<aes::Aes128>::new((&key).into(), (&iv).into())
            .encrypt_padded_mut::<Pkcs7>(&mut buffer, plaintext.len())
            .unwrap();
        let mut blob = tag.to_vec();
        blob.extend_from_slice(ciphertext);
        blob
    }

    /// 2030-01-01T00:00:00Z in microseconds since 1601-01-01 UTC.
    #[cfg(target_os = "macos")]
    const FUTURE_UTC: i64 = 13_537_929_600_000_000;

    #[cfg(target_os = "macos")]
    fn chrome_fixture(secret: &[u8]) -> Vec<ChromeFixture> {
        vec![
            ChromeFixture {
                host: ".example.com",
                name: "session",
                value: "",
                encrypted_value: encrypt_chrome_value("abc", secret, b"v10"),
                path: "/",
                expires_utc: FUTURE_UTC,
                has_expires: 1,
                is_secure: 1,
                is_httponly: 1,
                samesite: 1,
                top_frame_site_key: "",
            },
            ChromeFixture {
                host: "example.com",
                name: "plain",
                value: "visible",
                encrypted_value: Vec::new(),
                path: "/",
                expires_utc: 0,
                has_expires: 0,
                is_secure: 0,
                is_httponly: 0,
                samesite: -1,
                top_frame_site_key: "",
            },
            ChromeFixture {
                host: "example.com",
                name: "v11",
                value: "",
                encrypted_value: encrypt_chrome_value("second", secret, b"v11"),
                path: "/",
                expires_utc: FUTURE_UTC,
                has_expires: 1,
                is_secure: 0,
                is_httponly: 0,
                samesite: 2,
                top_frame_site_key: "",
            },
            ChromeFixture {
                host: "example.com",
                name: "legacy",
                value: "legacy-value",
                encrypted_value: b"un-tagged".to_vec(),
                path: "/",
                expires_utc: FUTURE_UTC,
                has_expires: 1,
                is_secure: 0,
                is_httponly: 0,
                samesite: 0,
                top_frame_site_key: "",
            },
            ChromeFixture {
                host: "example.com",
                name: "chips",
                value: "",
                encrypted_value: encrypt_chrome_value("partitioned", secret, b"v10"),
                path: "/",
                expires_utc: FUTURE_UTC,
                has_expires: 1,
                is_secure: 1,
                is_httponly: 1,
                samesite: 1,
                top_frame_site_key: "https://top.example",
            },
        ]
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn chrome_decrypts_values_and_skips_chips_rows() {
        let secret = b"test-safe-storage-secret";
        let dir = fixture_dir("chrome");
        let home = chrome_fixture_home(&dir, "Default");
        create_chrome_db(&chrome_db(&home, "Default", true), &chrome_fixture(secret));

        let cookies = platform::chrome_read_with(&home, &macos_opts(Browser::Chrome), || Ok(secret.to_vec())).unwrap();
        // The CHIPS-partitioned row is skipped.
        assert_eq!(cookies.len(), 4, "{cookies:?}");
        assert!(cookies.iter().all(|c| c.name != "chips"));

        let session = cookies.iter().find(|c| c.name == "session").unwrap();
        assert_eq!(session.value, "abc"); // decrypted round-trip
        assert_eq!(session.domain, ".example.com");
        assert_eq!(session.expires, Some(FUTURE)); // µs since 1601 → Unix s
        assert!(session.secure && session.http_only);
        assert_eq!(session.same_site, SameSite::Lax);

        let plain = cookies.iter().find(|c| c.name == "plain").unwrap();
        assert_eq!(plain.value, "visible"); // empty encrypted_value → value column
        assert_eq!(plain.expires, None); // has_expires = 0 → session cookie
        assert_eq!(plain.same_site, SameSite::Unspecified); // -1

        let v11 = cookies.iter().find(|c| c.name == "v11").unwrap();
        assert_eq!(v11.value, "second"); // v11 treated like v10
        assert_eq!(v11.same_site, SameSite::Strict);

        let legacy = cookies.iter().find(|c| c.name == "legacy").unwrap();
        assert_eq!(legacy.value, "legacy-value"); // untagged → plaintext column
        assert_eq!(legacy.same_site, SameSite::None); // Chrome 0 = None
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn chrome_only_reads_the_keychain_when_a_row_is_encrypted() {
        let dir = fixture_dir("chrome-plain");
        let home = chrome_fixture_home(&dir, "Default");
        create_chrome_db(
            &chrome_db(&home, "Default", true),
            &[ChromeFixture {
                host: "example.com",
                name: "plain",
                value: "v",
                encrypted_value: Vec::new(),
                path: "/",
                expires_utc: FUTURE_UTC,
                has_expires: 1,
                is_secure: 0,
                is_httponly: 0,
                samesite: 1,
                top_frame_site_key: "",
            }],
        );
        // A plaintext-only store never calls the secret source.
        let cookies = platform::chrome_read_with(&home, &macos_opts(Browser::Chrome), || {
            Err("keychain must not be touched".to_owned())
        })
        .unwrap();
        assert_eq!(cookies.len(), 1);

        // A store whose only encrypted row is CHIPS-partitioned also skips it.
        let dir = fixture_dir("chrome-chips-only");
        let home = chrome_fixture_home(&dir, "Default");
        create_chrome_db(
            &chrome_db(&home, "Default", true),
            &[ChromeFixture {
                host: "example.com",
                name: "chips",
                value: "",
                encrypted_value: encrypt_chrome_value("partitioned", b"secret", b"v10"),
                path: "/",
                expires_utc: FUTURE_UTC,
                has_expires: 1,
                is_secure: 1,
                is_httponly: 1,
                samesite: 1,
                top_frame_site_key: "https://top.example",
            }],
        );
        let cookies = platform::chrome_read_with(&home, &macos_opts(Browser::Chrome), || {
            Err("keychain must not be touched".to_owned())
        })
        .unwrap();
        assert!(cookies.is_empty());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn chrome_wrong_secret_and_malformed_values_fail() {
        let secret = b"test-safe-storage-secret";
        let dir = fixture_dir("chrome-wrong-secret");
        let home = chrome_fixture_home(&dir, "Default");
        create_chrome_db(&chrome_db(&home, "Default", true), &chrome_fixture(secret));
        let error = platform::chrome_read_with(&home, &macos_opts(Browser::Chrome), || {
            Ok(b"wrong-secret".to_vec())
        })
        .unwrap_err();
        assert!(error.contains("decryption failed"), "{error}");

        // A ciphertext that is not block-aligned fails deterministically.
        let error = platform::decrypt_chrome_value(b"v10short", secret).unwrap_err();
        assert!(error.contains("decryption failed"), "{error}");
        // An unknown tag is rejected.
        let error = platform::decrypt_chrome_value(b"v20something", secret).unwrap_err();
        assert!(error.contains("unsupported encrypted_value tag"), "{error}");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn chrome_prefers_network_cookies_and_falls_back_to_legacy() {
        let dir = fixture_dir("chrome-path");
        let home = chrome_fixture_home(&dir, "Default");
        std::fs::write(chrome_db(&home, "Default", true), b"").unwrap();
        std::fs::write(chrome_db(&home, "Default", false), b"").unwrap();
        assert_eq!(
            platform::chrome_db_path(&home, &macos_opts(Browser::Chrome)).unwrap(),
            chrome_db(&home, "Default", true)
        );

        // Legacy-only profile falls back to <Profile>/Cookies.
        let dir = fixture_dir("chrome-legacy");
        let home = chrome_fixture_home(&dir, "Default");
        std::fs::write(chrome_db(&home, "Default", false), b"").unwrap();
        assert_eq!(
            platform::chrome_db_path(&home, &macos_opts(Browser::Chrome)).unwrap(),
            chrome_db(&home, "Default", false)
        );

        // The profile option selects another profile; a missing store errors.
        let mut options = macos_opts(Browser::Chrome);
        options.profile = Some("Profile 2".to_owned());
        let error = platform::chrome_db_path(&home, &options).unwrap_err();
        assert!(error.contains("Profile 2"), "{error}");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn chrome_from_reads_a_profile_directory_copy() {
        // `from` is the profile directory itself: it holds Network/Cookies,
        // so it is used directly and the real home is unused.
        let secret = b"test-safe-storage-secret";
        let dir = fixture_dir("chrome-from-profile");
        let profile = dir.join("Default");
        std::fs::create_dir_all(profile.join("Network")).unwrap();
        create_chrome_db(&profile.join("Network/Cookies"), &chrome_fixture(secret));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut options = macos_opts(Browser::Chrome);
        options.from = Some(profile.to_string_lossy().into_owned());
        let cookies = platform::chrome_read_with(&home, &options, || Ok(secret.to_vec())).unwrap();
        assert_eq!(cookies.len(), 4, "{cookies:?}");
        let session = cookies.iter().find(|c| c.name == "session").unwrap();
        assert_eq!(session.value, "abc"); // decrypted round-trip still works

        // The legacy <Profile>/Cookies layout is recognized too.
        let dir = fixture_dir("chrome-from-profile-legacy");
        let profile = dir.join("Default");
        std::fs::create_dir_all(&profile).unwrap();
        create_chrome_db(&profile.join("Cookies"), &chrome_fixture(secret));
        options.from = Some(profile.to_string_lossy().into_owned());
        let cookies = platform::chrome_read_with(&home, &options, || Ok(secret.to_vec())).unwrap();
        assert_eq!(cookies.len(), 4, "{cookies:?}");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn chrome_from_reads_a_base_directory_copy() {
        // `from` is the base directory: <from>/<Profile>/Network/Cookies and
        // the profile option still applies inside the copy.
        let secret = b"test-safe-storage-secret";
        let dir = fixture_dir("chrome-from-base");
        let base = dir.join("chrome-copy");
        std::fs::create_dir_all(base.join("Default/Network")).unwrap();
        std::fs::create_dir_all(base.join("Profile 2/Network")).unwrap();
        create_chrome_db(&base.join("Default/Network/Cookies"), &chrome_fixture(secret));
        create_chrome_db(&base.join("Profile 2/Network/Cookies"), &[]);
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut options = macos_opts(Browser::Chrome);
        options.from = Some(base.to_string_lossy().into_owned());

        let cookies = platform::chrome_read_with(&home, &options, || Ok(secret.to_vec())).unwrap();
        assert_eq!(cookies.len(), 4, "{cookies:?}");

        options.profile = Some("Profile 2".to_owned());
        let cookies = platform::chrome_read_with(&home, &options, || Ok(secret.to_vec())).unwrap();
        assert!(cookies.is_empty());

        // A missing store inside the copy errors, naming the profile.
        options.profile = Some("Nope".to_owned());
        let error = platform::chrome_read_with(&home, &options, || Ok(secret.to_vec())).unwrap_err();
        assert!(error.contains("no Chrome cookie store"), "{error}");
        assert!(error.contains("Nope"), "{error}");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn chrome_expiry_conversion() {
        assert_eq!(platform::chrome_expiry_to_unix(11_644_473_600_000_000), 0.0); // 1970-01-01
        assert_eq!(platform::chrome_expiry_to_unix(FUTURE_UTC), FUTURE); // 2030-01-01
    }

    // ----- Safari -----

    #[cfg(target_os = "macos")]
    struct SafariFixtureRecord {
        domain: &'static str,
        name: &'static str,
        path: &'static str,
        value: &'static str,
        flags: u32,
        /// Cocoa-epoch expiry (seconds since 2001-01-01); 0 = session cookie.
        expiry: f64,
    }

    /// Builds a `Cookies.binarycookies` file with one page holding
    /// `records`, following the mixed-endian layout the parser expects.
    #[cfg(target_os = "macos")]
    fn build_binarycookies(records: &[SafariFixtureRecord]) -> Vec<u8> {
        // Record layout (all LE): size u32, unknown u32, flags u32, unknown
        // u32, domain/name/path/value offsets u32×4, 8 zero bytes, expiry
        // f64, creation f64, then the null-terminated strings.
        const HEADER: usize = 56;
        let mut record_blobs = Vec::new();
        for record in records {
            let strings = [record.domain, record.name, record.path, record.value];
            let size = HEADER + strings.iter().map(|s| s.len() + 1).sum::<usize>();
            let mut blob = Vec::with_capacity(size);
            blob.extend_from_slice(&(size as u32).to_le_bytes());
            blob.extend_from_slice(&0u32.to_le_bytes());
            blob.extend_from_slice(&record.flags.to_le_bytes());
            blob.extend_from_slice(&0u32.to_le_bytes());
            let mut offset = HEADER;
            for string in strings {
                blob.extend_from_slice(&(offset as u32).to_le_bytes());
                offset += string.len() + 1;
            }
            blob.extend_from_slice(&[0u8; 8]);
            blob.extend_from_slice(&record.expiry.to_le_bytes());
            blob.extend_from_slice(&0f64.to_le_bytes());
            for string in strings {
                blob.extend_from_slice(string.as_bytes());
                blob.push(0);
            }
            debug_assert_eq!(blob.len(), size);
            record_blobs.push(blob);
        }
        // Page: tag, LE record count, LE offsets (relative to page start),
        // records, footer.
        let mut page = Vec::new();
        page.extend_from_slice(&[0x00, 0x00, 0x01, 0x00]);
        page.extend_from_slice(&(records.len() as u32).to_le_bytes());
        let mut offset = 8 + 4 * records.len();
        for blob in &record_blobs {
            page.extend_from_slice(&(offset as u32).to_le_bytes());
            offset += blob.len();
        }
        for blob in &record_blobs {
            page.extend_from_slice(blob);
        }
        page.extend_from_slice(&[0u8; 4]);
        // File: magic, BE page count, BE page sizes, pages, 8-byte checksum
        // (ignored by the parser).
        let mut file = Vec::new();
        file.extend_from_slice(b"cook");
        file.extend_from_slice(&1u32.to_be_bytes());
        file.extend_from_slice(&(page.len() as u32).to_be_bytes());
        file.extend_from_slice(&page);
        file.extend_from_slice(&[0u8; 8]);
        file
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn safari_parses_binarycookies_records() {
        // 2030-01-01T00:00:00Z in the Cocoa epoch.
        let cocoa_future = FUTURE - 978_307_200.0;
        let bytes = build_binarycookies(&[
            SafariFixtureRecord {
                domain: ".example.com",
                name: "session",
                path: "/",
                value: "abc",
                flags: 0x1 | 0x4,
                expiry: cocoa_future,
            },
            SafariFixtureRecord {
                domain: "example.com",
                name: "plain",
                path: "/account",
                value: "v",
                flags: 0x0,
                expiry: 0.0,
            },
        ]);
        let cookies = platform::safari_parse(&bytes).unwrap();
        assert_eq!(cookies.len(), 2);

        let session = &cookies[0];
        assert_eq!(session.name, "session");
        assert_eq!(session.value, "abc");
        assert_eq!(session.domain, ".example.com");
        assert_eq!(session.path, "/");
        assert_eq!(session.expires, Some(FUTURE)); // Cocoa → Unix
        assert!(session.secure);
        assert!(session.http_only);
        assert_eq!(session.same_site, SameSite::Unspecified); // none recorded

        let plain = &cookies[1];
        assert_eq!(plain.expires, None); // expiry 0 = session cookie
        assert!(!plain.secure && !plain.http_only);
        assert_eq!(plain.path, "/account");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn safari_rejects_malformed_files() {
        assert!(platform::safari_parse(b"nope").is_err());
        assert!(platform::safari_parse(b"cook").is_err()); // truncated header
        assert!(platform::safari_parse(b"cook\x00\x00\x00\x01").is_err()); // page size past the end
        let mut bad_page = build_binarycookies(&[SafariFixtureRecord {
            domain: "example.com",
            name: "a",
            path: "/",
            value: "b",
            flags: 0,
            expiry: 0.0,
        }]);
        bad_page[12] = 0xff; // corrupt the page tag
        assert!(platform::safari_parse(&bad_page).is_err());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn safari_reads_the_home_store_and_filters() {
        let dir = fixture_dir("safari");
        let home = dir.join("home");
        std::fs::create_dir_all(home.join("Library/Cookies")).unwrap();
        let cocoa_future = FUTURE - 978_307_200.0;
        let cocoa_past = 1_577_836_800.0 - 978_307_200.0; // 2020-01-01
        std::fs::write(
            home.join("Library/Cookies/Cookies.binarycookies"),
            build_binarycookies(&[
                SafariFixtureRecord {
                    domain: ".example.com",
                    name: "keep",
                    path: "/",
                    value: "v",
                    flags: 0x1,
                    expiry: cocoa_future,
                },
                SafariFixtureRecord {
                    domain: "example.com",
                    name: "expired",
                    path: "/",
                    value: "v",
                    flags: 0,
                    expiry: cocoa_past,
                },
                SafariFixtureRecord {
                    domain: "other.test",
                    name: "other",
                    path: "/",
                    value: "v",
                    flags: 0,
                    expiry: cocoa_future,
                },
            ]),
        )
        .unwrap();

        // No filter: the expired cookie is dropped, the rest kept.
        let cookies = platform::read_from(&home, &macos_opts(Browser::Safari), NOW).unwrap();
        let names: Vec<&str> = cookies.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["keep", "other"]);

        // Domain filter: only the example.com cookie remains.
        let mut options = macos_opts(Browser::Safari);
        options.domains = Some(vec!["example.com".to_owned()]);
        let cookies = platform::read_from(&home, &options, NOW).unwrap();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].name, "keep");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn safari_from_reads_a_directory_or_file_copy() {
        // `from` may be the directory holding Cookies.binarycookies or the
        // file path itself; the real home is unused either way.
        let dir = fixture_dir("safari-from");
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let cocoa_future = FUTURE - 978_307_200.0;
        let bytes = build_binarycookies(&[SafariFixtureRecord {
            domain: ".example.com",
            name: "keep",
            path: "/",
            value: "v",
            flags: 0x1,
            expiry: cocoa_future,
        }]);
        let copy = dir.join("cookies-copy");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::write(copy.join("Cookies.binarycookies"), &bytes).unwrap();
        let mut options = macos_opts(Browser::Safari);

        // from = the directory holding the store.
        options.from = Some(copy.to_string_lossy().into_owned());
        let cookies = platform::read_from(&home, &options, NOW).unwrap();
        assert_eq!(cookies.len(), 1, "{cookies:?}");
        assert_eq!(cookies[0].name, "keep");
        assert_eq!(cookies[0].expires, Some(FUTURE));

        // from = the file itself.
        options.from = Some(copy.join("Cookies.binarycookies").to_string_lossy().into_owned());
        let cookies = platform::read_from(&home, &options, NOW).unwrap();
        assert_eq!(cookies.len(), 1, "{cookies:?}");
        assert_eq!(cookies[0].name, "keep");
    }

    // ----- Shared filter -----

    #[test]
    #[cfg(target_os = "macos")]
    fn domain_matching_is_a_label_boundary_suffix_match() {
        use platform::domain_matches;
        assert!(domain_matches("example.com", "example.com"));
        assert!(domain_matches(".example.com", "example.com")); // leading dot ignored
        assert!(domain_matches("example.com", ".example.com"));
        assert!(domain_matches("sub.example.com", "example.com")); // cookie below the filter
        assert!(domain_matches("sub.example.com", ".example.com"));
        assert!(!domain_matches(".example.com", "sub.example.com")); // parent domain is not a suffix
        assert!(domain_matches("EXAMPLE.com", "example.COM")); // case-insensitive
        assert!(!domain_matches("badexample.com", "example.com")); // label boundary
        assert!(!domain_matches("example.com", "badexample.com"));
        assert!(!domain_matches("other.test", "example.com"));
        assert!(!domain_matches("example.com.au", "example.com"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn filter_drops_expired_and_invalid_cookies() {
        let valid = |name: &str, domain: &str, expires: Option<f64>| Cookie {
            name: name.to_owned(),
            value: "v".to_owned(),
            domain: domain.to_owned(),
            path: "/".to_owned(),
            expires,
            secure: false,
            http_only: false,
            same_site: SameSite::Unspecified,
        };
        let cookies = vec![
            valid("future", "example.com", Some(FUTURE)),
            valid("expired", "example.com", Some(1_000.0)),
            valid("session", "example.com", None),
            Cookie {
                name: String::new(),
                ..valid("bad", "example.com", None)
            },
        ];
        let kept = platform::filter_cookies(cookies, None, NOW);
        let names: Vec<&str> = kept.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["future", "session"]);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn filter_applies_the_domain_list() {
        let valid = |name: &str, domain: &str| Cookie {
            name: name.to_owned(),
            value: "v".to_owned(),
            domain: domain.to_owned(),
            path: "/".to_owned(),
            expires: None,
            secure: false,
            http_only: false,
            same_site: SameSite::Unspecified,
        };
        let cookies = || {
            vec![
                valid("apex", "example.com"),
                valid("domain", ".example.com"),
                valid("sub", "sub.example.com"),
                valid("other", "other.test"),
            ]
        };
        let kept = platform::filter_cookies(cookies(), Some(&["example.com".to_owned()]), NOW);
        let names: Vec<&str> = kept.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["apex", "domain", "sub"]);

        // A subdomain filter keeps only that subdomain's cookies.
        let kept = platform::filter_cookies(cookies(), Some(&["sub.example.com".to_owned()]), NOW);
        let names: Vec<&str> = kept.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["sub"]);

        // An empty list keeps nothing; None keeps everything.
        assert!(platform::filter_cookies(cookies(), Some(&[]), NOW).is_empty());
        assert_eq!(platform::filter_cookies(cookies(), None, NOW).len(), 4);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn missing_stores_are_errors() {
        let dir = fixture_dir("missing");
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let error = platform::read_from(&home, &macos_opts(Browser::Firefox), NOW).unwrap_err();
        assert!(error.contains("profiles.ini"), "{error}");
        let error = platform::read_from(&home, &macos_opts(Browser::Chrome), NOW).unwrap_err();
        assert!(error.contains("no Chrome cookie store"), "{error}");
        let error = platform::read_from(&home, &macos_opts(Browser::Safari), NOW).unwrap_err();
        assert!(error.contains("Cookies.binarycookies"), "{error}");
    }
}
