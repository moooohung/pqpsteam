//! The way out: every request to the internet leaves from the home tunnel's address, which the
//! server policy-routes through WireGuard `home` onto the home router line. A socket bound to it
//! cannot leave from the Oracle address, so a request fails while the tunnel is down. Pages read
//! like a browser go through `Browser`, which also shows Chrome's TLS and HTTP/2 fingerprint.

use anyhow::{Result, bail};
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

pub const HOME: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 6, 0, 2));

const MAX_REDIRECTS: usize = 10;

/// Cloudflare's challenge page answers some clients with 200. Plain `challenge-platform` is not a
/// marker: Quasarzone's real pages load Cloudflare's `challenge-platform/scripts/jsd` script.
const CHALLENGE_MARKERS: [&str; 4] = [
    "<title>Just a moment",
    "_cf_chl_opt",
    "cf-chl",
    "/cdn-cgi/challenge-platform/h/",
];

fn is_challenge(page: &str) -> bool {
    CHALLENGE_MARKERS.iter().any(|m| page.contains(m))
}

/// A redirect stays on the site it started from: https, to that host or one of its subdomains.
fn stays_on_site(origin: &str, next: &wreq::Uri) -> bool {
    let (origin, host) = (
        origin.to_ascii_lowercase(),
        next.host().unwrap_or_default().to_ascii_lowercase(),
    );
    next.scheme_str() == Some("https") && (host == origin || host.ends_with(&format!(".{origin}")))
}

fn redirect_policy() -> wreq::redirect::Policy {
    wreq::redirect::Policy::custom(|attempt| {
        let origin = attempt
            .previous
            .first()
            .and_then(|u| u.host())
            .unwrap_or_default();
        if attempt.previous.len() > MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if stays_on_site(origin, &attempt.uri) {
            attempt.follow()
        } else {
            let to = attempt.uri.to_string();
            attempt.error(format!("refused a redirect off the site to {to}"))
        }
    })
}

/// An HTTP client builder for API calls, bound to the home address.
pub fn home() -> reqwest::blocking::ClientBuilder {
    bound_to(HOME)
}

fn bound_to(addr: IpAddr) -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .local_address(addr)
}

/// Chrome on the home line, for pages whose sites turn away non-browser clients.
pub struct Browser {
    runtime: tokio::runtime::Runtime,
    http: wreq::Client,
}

impl Browser {
    pub fn new() -> Result<Self> {
        Self::bound_to(HOME)
    }

    pub(crate) fn bound_to(addr: IpAddr) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let http = {
            let _entered = runtime.enter();
            wreq::Client::builder()
                .emulation(wreq_util::Emulation::Chrome149)
                .no_proxy()
                .local_address(addr)
                .redirect(redirect_policy())
                .timeout(Duration::from_secs(30))
                .build()?
        };
        Ok(Self { runtime, http })
    }

    /// The page at `url`, decoded by its declared charset. An answer other than success, a
    /// redirect off the site and a bot challenge in place of the page are errors.
    pub fn get(&self, url: &str, referer: Option<&str>) -> Result<String> {
        let page: Result<String> = self.runtime.block_on(async {
            let mut request = self.http.get(url);
            if let Some(referer) = referer {
                request = request.header(wreq::header::REFERER, referer);
            }
            Ok(request.send().await?.error_for_status()?.text().await?)
        });
        let page = page?;
        if is_challenge(&page) {
            bail!("{url} answered with a bot challenge instead of the page");
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST-NET-1 is never assigned to a host, as the home address is not while the tunnel is down.
    const ABSENT: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));

    #[test]
    fn without_the_home_address_a_request_fails_instead_of_leaving_another_way() {
        let (base, requests) = crate::fake_http::serve(|_, _, _| (200, "ok".into()));
        let api = bound_to(ABSENT)
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .get(&base)
            .send();
        let page = Browser::bound_to(ABSENT).unwrap().get(&base, None);
        assert!(api.is_err(), "the API client reached the server");
        assert!(page.is_err(), "the browser reached the server");
        assert!(requests.lock().unwrap().is_empty());
    }

    #[test]
    fn a_browser_page_is_its_body_and_a_refused_page_is_an_error() {
        let (base, _) = crate::fake_http::serve(|_, target, _| match target {
            "/gone" => (404, "not found".into()),
            _ => (200, "page".into()),
        });
        let browser = Browser::bound_to(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        assert_eq!(
            browser
                .get(&format!("{base}/list"), Some("https://board/"))
                .unwrap(),
            "page"
        );
        assert!(browser.get(&format!("{base}/gone"), None).is_err());
    }

    #[test]
    fn a_redirect_is_followed_only_over_https_to_the_same_site() {
        let uri = |s: &str| s.parse::<wreq::Uri>().unwrap();
        for (to, followed) in [
            ("https://quasarzone.com/messages", true),
            ("https://m.quasarzone.com/bbs/1", true),
            ("https://QuasarZone.com/x", true),
            ("http://quasarzone.com/messages", false),
            ("https://evilquasarzone.com/", false),
            ("https://quasarzone.com.example.net/", false),
            ("https://example.com/", false),
        ] {
            assert_eq!(stays_on_site("quasarzone.com", &uri(to)), followed, "{to}");
        }

        let (base, requests) = crate::fake_http::serve(|_, target, _| match target {
            "/list" => (302, "/next".into()),
            _ => (200, "page".into()),
        });
        let browser = Browser::bound_to(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        let refused = browser.get(&format!("{base}/list"), None);
        assert!(refused.is_err(), "a redirect to plain http was followed");
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_challenge_answered_with_200_is_an_error_and_a_page_with_cloudflares_script_is_not() {
        // Shapes of what Quasarzone, IndieDB and Epic's store sent a plain client on 2026-11-29.
        let challenge = r#"<!DOCTYPE html><html><head><title>Just a moment...</title></head><body><script>(function(){window._cf_chl_opt={cvId:'3'};var a=document.createElement('script');a.src='/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1';})();</script></body></html>"#;
        let untitled = r#"<html><body><script>window._cf_chl_opt={};</script></body></html>"#;
        // Quasarzone's real list page carries Cloudflare's bot-detection script.
        let real = r#"<html><head><title>퀘이사존</title></head><body><a href="/bbs/qb_saleinfo/views/1" class="subject-link">x</a><script>a.src='/cdn-cgi/challenge-platform/scripts/jsd/main.js';</script></body></html>"#;
        let (base, _) = crate::fake_http::serve(move |_, target, _| match target {
            "/challenge" => (200, challenge.into()),
            "/untitled" => (200, untitled.into()),
            _ => (200, real.into()),
        });
        let browser = Browser::bound_to(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        assert!(browser.get(&format!("{base}/challenge"), None).is_err());
        assert!(browser.get(&format!("{base}/untitled"), None).is_err());
        assert_eq!(browser.get(&format!("{base}/list"), None).unwrap(), real);
    }
}
