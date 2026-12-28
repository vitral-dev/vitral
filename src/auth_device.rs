//! The coarse device summary of a session: a browser family and an OS family, such as
//! `Chrome on macOS`. It is all the engine keeps of a `User-Agent`. The header itself, its version
//! numbers, the device model, and the client address are not stored, logged, or sent to `sendEmail`.
//!
//! [`Device`] holds two closed enums, so a summary is always one of a small, fixed set of texts. A
//! `User-Agent` is whatever the client says it is: the summary helps a user recognize a session and
//! is not proof of anything.

use std::fmt;

use axum::http::{HeaderMap, header};

/// Only this much of the header is read. Real browsers send fewer than 300 bytes.
const MAX_USER_AGENT: usize = 512;

/// The summary when neither the browser nor the OS is recognized, or there is no `User-Agent`.
pub const UNKNOWN: &str = "Unknown";

/// Order matters: every Chromium browser also says `Chrome/`, and almost all of them `Safari/`.
const BROWSERS: &[(&str, Browser)] = &[
    ("Edg/", Browser::Edge),
    ("EdgA/", Browser::Edge),
    ("EdgiOS/", Browser::Edge),
    ("Edge/", Browser::Edge),
    ("OPR/", Browser::Opera),
    ("OPiOS/", Browser::Opera),
    ("OPT/", Browser::Opera),
    ("Opera", Browser::Opera),
    ("SamsungBrowser/", Browser::Samsung),
    ("Firefox/", Browser::Firefox),
    ("FxiOS/", Browser::Firefox),
    ("Chrome/", Browser::Chrome),
    ("Chromium/", Browser::Chrome),
    ("CriOS/", Browser::Chrome),
    ("Safari/", Browser::Safari),
];

/// Order matters: iOS says `like Mac OS X`, and Android says `Linux`.
const SYSTEMS: &[(&str, System)] = &[
    ("Windows", System::Windows),
    ("iPhone", System::Ios),
    ("iPad", System::Ios),
    ("iPod", System::Ios),
    ("Android", System::Android),
    ("CrOS", System::ChromeOs),
    ("Macintosh", System::MacOs),
    ("Mac OS X", System::MacOs),
    ("Linux", System::Linux),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Browser {
    Chrome,
    Edge,
    Firefox,
    Opera,
    Safari,
    Samsung,
}

impl Browser {
    const fn name(self) -> &'static str {
        match self {
            Self::Chrome => "Chrome",
            Self::Edge => "Edge",
            Self::Firefox => "Firefox",
            Self::Opera => "Opera",
            Self::Safari => "Safari",
            Self::Samsung => "Samsung Internet",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum System {
    Android,
    ChromeOs,
    Ios,
    Linux,
    MacOs,
    Windows,
}

impl System {
    const fn name(self) -> &'static str {
        match self {
            Self::Android => "Android",
            Self::ChromeOs => "ChromeOS",
            Self::Ios => "iOS",
            Self::Linux => "Linux",
            Self::MacOs => "macOS",
            Self::Windows => "Windows",
        }
    }
}

/// `Display` is the stored summary: `Chrome on macOS`, only the half that is known (`Chrome`,
/// `Linux`), or [`UNKNOWN`]. The default is unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Device {
    browser: Option<Browser>,
    os: Option<System>,
}

impl Device {
    /// Reads `User-Agent`. A missing header, or one that is not visible ASCII, is unknown.
    pub fn from_headers(headers: &HeaderMap) -> Self {
        headers
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(Self::parse)
            .unwrap_or_default()
    }

    /// Case-sensitive search of fixed tokens in the first [`MAX_USER_AGENT`] bytes.
    pub fn parse(user_agent: &str) -> Self {
        let end = user_agent.floor_char_boundary(MAX_USER_AGENT);
        let text = &user_agent[..end];
        let os = first(SYSTEMS, text);
        // The old Android browser and Android web views say `Safari/`. Safari does not run there.
        let browser = first(BROWSERS, text)
            .filter(|found| !(*found == Browser::Safari && os == Some(System::Android)));
        Self { browser, os }
    }
}

fn first<T: Copy>(table: &[(&str, T)], text: &str) -> Option<T> {
    table
        .iter()
        .find(|(token, _)| text.contains(token))
        .map(|(_, family)| *family)
}

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.browser, self.os) {
            (Some(browser), Some(os)) => write!(f, "{} on {}", browser.name(), os.name()),
            (Some(browser), None) => f.write_str(browser.name()),
            (None, Some(os)) => f.write_str(os.name()),
            (None, None) => f.write_str(UNKNOWN),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(user_agent: &str) -> String {
        Device::parse(user_agent).to_string()
    }

    #[test]
    fn real_browsers() {
        for (user_agent, expected) in [
            (
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
                "Chrome on macOS",
            ),
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
                "Chrome on Windows",
            ),
            (
                "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36",
                "Chrome on Android",
            ),
            (
                "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
                "Chrome on ChromeOS",
            ),
            (
                "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/131.0.6778.73 Mobile/15E148 Safari/604.1",
                "Chrome on iOS",
            ),
            (
                "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1",
                "Safari on iOS",
            ),
            (
                "Mozilla/5.0 (iPad; CPU OS 12_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/12.1.2 Mobile/15E148 Safari/604.1",
                "Safari on iOS",
            ),
            (
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Safari/605.1.15",
                "Safari on macOS",
            ),
            (
                "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0",
                "Firefox on Linux",
            ),
            (
                "Mozilla/5.0 (Android 14; Mobile; rv:132.0) Gecko/132.0 Firefox/132.0",
                "Firefox on Android",
            ),
            (
                "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) FxiOS/132.0 Mobile/15E148 Safari/605.1.15",
                "Firefox on iOS",
            ),
            (
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.2903.51",
                "Edge on Windows",
            ),
            (
                "Mozilla/5.0 (Linux; Android 10; Pixel 3 XL) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36 EdgA/131.0.2903.48",
                "Edge on Android",
            ),
            (
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 OPR/115.0.0.0",
                "Opera on Linux",
            ),
            (
                "Mozilla/5.0 (Linux; Android 13; SAMSUNG SM-S911B) AppleWebKit/537.36 (KHTML, like Gecko) SamsungBrowser/26.0 Chrome/122.0.0.0 Mobile Safari/537.36",
                "Samsung Internet on Android",
            ),
        ] {
            assert_eq!(summary(user_agent), expected, "{user_agent}");
        }
    }

    #[test]
    fn half_known_and_unknown() {
        assert_eq!(summary("Chrome/131.0.0.0"), "Chrome");
        assert_eq!(
            summary("Dalvik/2.1.0 (Linux; U; Android 13; Pixel 7)"),
            "Android"
        );
        // The Android system browser is not Safari.
        assert_eq!(
            summary(
                "Mozilla/5.0 (Linux; U; Android 4.0; en-us) AppleWebKit/534.30 Version/4.0 Mobile Safari/534.30"
            ),
            "Android"
        );
        for user_agent in ["", "curl/8.5.0", "node", "chrome/1 on macos", "ana@x.test"] {
            assert_eq!(summary(user_agent), UNKNOWN, "{user_agent}");
        }
        assert_eq!(Device::default().to_string(), UNKNOWN);
    }

    #[test]
    fn only_the_start_of_the_header_is_read() {
        let late = format!("{}Firefox/132.0", "x".repeat(MAX_USER_AGENT));
        assert_eq!(summary(&late), UNKNOWN);
        // A cut inside a character does not panic.
        assert_eq!(
            summary(&format!("Firefox/1{}", "é".repeat(MAX_USER_AGENT))),
            "Firefox"
        );
    }

    #[test]
    fn a_summary_never_carries_text_from_the_header() {
        let hostile =
            "Mozilla/5.0 (Macintosh; <script>ana@x.test 203.0.113.7) Chrome/131.0.6778.73 secret";
        assert_eq!(summary(hostile), "Chrome on macOS");
    }

    #[test]
    fn headers_without_a_readable_user_agent_are_unknown() {
        let mut headers = HeaderMap::new();
        assert_eq!(Device::from_headers(&headers), Device::default());
        headers.insert(
            header::USER_AGENT,
            header::HeaderValue::from_bytes(b"Firefox/132.0 \xff").unwrap(),
        );
        assert_eq!(Device::from_headers(&headers), Device::default());
        headers.insert(
            header::USER_AGENT,
            header::HeaderValue::from_static("Firefox/132.0"),
        );
        assert_eq!(Device::from_headers(&headers).to_string(), "Firefox");
    }
}
