//! Epic Games account access without a browser: the owner approves a device code once, and the
//! device auth it yields signs every later run in. All Epic calls go out through the home address.

use crate::net::Browser;
use crate::{Offer, Status, StoreRun};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

const ACCOUNT: &str = "https://account-public-service-prod.ol.epicgames.com/account/api";
const ENTITLEMENTS: &str =
    "https://entitlement-public-service-prod08.ol.epicgames.com/entitlement/api/account";
const ORDERS: &str = "https://orderprocessor-public-service-ecomprod01.ol.epicgames.com/orderprocessor/api/shared/accounts";
const PROMOTIONS: &str =
    "https://store-site-backend-static-ipv4.ak.epicgames.com/freeGamesPromotions";
// The desktop promotions feed leaves the mobile giveaways out.
const MOBILE: &str = "https://egs-platform-service.store.epicgames.com/api/v2/public/discover/home";
// store.epicgames.com sits behind a Cloudflare challenge; these two answer plain clients.
const STORE_CONTENT: &str =
    "https://store-content-ipv4.ak.epicgames.com/api/en-US/content/products";
const CATALOG: &str =
    "https://catalog-public-service-prod06.ol.epicgames.com/catalog/api/shared/namespace";
const PRODUCT_URL: &str = "https://store.epicgames.com/en-US/p/";
// Epic's launcher client: the order and entitlement services take its token.
const LAUNCHER_CLIENT: (&str, &str) = (
    "34a02cf8f4414e29b15921876da36f9a",
    "daafbccc737745039dffe53d94fc76cf",
);
// Epic's Switch client starts device-code sign-ins, but it grants neither exchange_code nor
// device_auth, and its user token may not create a device auth.
const SWITCH_CLIENT: (&str, &str) = (
    "98f7e42c2e3a4f86a74eb43fbb41ed39",
    "0a2449a2-001a-451e-afec-3e812901c4d7",
);
// Epic's Fortnite Android client grants exchange_code and device_auth, so it owns the device auth;
// a device auth signs in only through the client that created it.
const ANDROID_CLIENT: (&str, &str) = (
    "3f69e56c7649492c8cc29f1af08a8a12",
    "b51ee9cb12234f50a69efa67ef53812e",
);
pub const DEVICE_AUTH_FILE: &str = "epic-device-auth.json";

#[derive(Serialize, Deserialize)]
pub struct DeviceAuth {
    #[serde(rename = "accountId")]
    account_id: String,
    #[serde(rename = "deviceId")]
    device_id: String,
    secret: String,
}

#[derive(Deserialize)]
pub struct Token {
    pub access_token: String,
    #[serde(default)]
    pub account_id: String,
    #[serde(rename = "displayName", default)]
    pub display_name: String,
    #[serde(default)]
    pub country: String,
}

#[derive(Deserialize)]
struct Entitlement {
    namespace: String,
    #[serde(rename = "catalogItemId", default)]
    catalog_item_id: String,
    #[serde(default)]
    status: String,
}

/// Catalog items the account holds, as (namespace, item id).
pub type Owned = HashSet<(String, String)>;

/// One free Epic offer, from the weekly PC promotion, a mobile giveaway or a free-to-play page.
#[derive(Debug, PartialEq)]
pub struct FreeOffer {
    pub slug: String,
    pub title: String,
    pub namespace: String,
    pub offer_id: String,
    pub item_ids: Vec<String>,
    pub ends: Option<String>,
}

impl FreeOffer {
    fn url(&self) -> String {
        format!("{PRODUCT_URL}{}", self.slug)
    }

    fn owned_in(&self, owned: &Owned) -> bool {
        self.item_ids
            .iter()
            .chain([&self.offer_id])
            .any(|id| owned.contains(&(self.namespace.clone(), id.clone())))
    }
}

#[derive(Debug, PartialEq)]
pub enum Claim {
    Claimed,
    Owned,
    /// Epic sent the order to its web checkout, where a captcha or payment step waits for a person.
    Checkout,
    /// The order service refused the order, with Epic's reason code.
    Rejected(String),
    /// The order service answered, but the library did not show the game.
    Unconfirmed(String),
    /// A dry run stopped before the order.
    DryRun,
}

const MOBILE_PLATFORMS: [(&str, &str); 2] = [("android", "Android"), ("ios", "iOS")];

fn item_ids(offer: &Value) -> Vec<String> {
    offer["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| i["id"].as_str().map(String::from))
        .collect()
}

fn iso(v: &Value) -> Option<u64> {
    v.as_str().and_then(crate::sites::parse_iso_utc)
}

/// The weekly PC giveaways: offers whose 100%-off promotion is running at `now`.
pub fn parse_promotions(doc: &Value, now: u64) -> Vec<FreeOffer> {
    let mut out: Vec<FreeOffer> = Vec::new();
    let elements = doc
        .pointer("/data/Catalog/searchStore/elements")
        .and_then(Value::as_array);
    for e in elements.into_iter().flatten() {
        let running = e
            .pointer("/promotions/promotionalOffers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .flat_map(|g| g["promotionalOffers"].as_array().into_iter().flatten())
            .find(|p| {
                p.pointer("/discountSetting/discountPercentage")
                    .and_then(Value::as_u64)
                    == Some(0)
                    && matches!((iso(&p["startDate"]), iso(&p["endDate"])), (Some(s), Some(end)) if s <= now && now < end)
            });
        let Some(promo) = running else { continue };
        let home = |path: &str| {
            e.pointer(path)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|m| m["pageType"] == "productHome")
                .and_then(|m| m["pageSlug"].as_str())
        };
        let slug = home("/catalogNs/mappings")
            .or_else(|| home("/offerMappings"))
            .or_else(|| {
                e["productSlug"]
                    .as_str()
                    .map(|s| s.trim_end_matches("/home"))
            })
            .or_else(|| e["urlSlug"].as_str())
            .filter(|s| !s.is_empty());
        let (Some(slug), Some(namespace), Some(offer_id)) =
            (slug, e["namespace"].as_str(), e["id"].as_str())
        else {
            continue;
        };
        if out.iter().any(|o| o.slug == slug) {
            continue;
        }
        out.push(FreeOffer {
            slug: slug.into(),
            title: e["title"].as_str().unwrap_or(slug).into(),
            namespace: namespace.into(),
            offer_id: offer_id.into(),
            item_ids: e["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|i| i["id"].as_str().map(String::from))
                .collect(),
            ends: promo["endDate"].as_str().map(String::from),
        });
    }
    out
}

/// Offers of one mobile platform listing that an account claims at a price of zero, from the
/// giveaway section only or from every section. Their item ids come from the catalog: the
/// listing's own `catalogItemId` is not what the library records.
pub fn parse_mobile(doc: &Value, label: &str, giveaways_only: bool) -> Vec<FreeOffer> {
    let mut out = Vec::new();
    let sections = doc["data"].as_array().into_iter().flatten();
    for o in sections
        .filter(|s| !giveaways_only || s["type"] == "freeGame")
        .flat_map(|s| s["offers"].as_array().into_iter().flatten())
    {
        let c = &o["content"];
        let claim = c["purchase"].as_array().into_iter().flatten().find(|p| {
            p["purchaseType"] == "Claim"
                && p.pointer("/price/decimalPrice").and_then(Value::as_f64) == Some(0.0)
        });
        let (Some(claim), Some(slug), Some(namespace), Some(offer_id)) = (
            claim,
            c.pointer("/mapping/slug").and_then(Value::as_str),
            o["sandboxId"].as_str(),
            o["offerId"].as_str(),
        ) else {
            continue;
        };
        out.push(FreeOffer {
            slug: slug.into(),
            title: format!("{} ({label})", c["title"].as_str().unwrap_or(slug)),
            namespace: namespace.into(),
            offer_id: offer_id.into(),
            item_ids: Vec::new(),
            ends: claim
                .pointer("/discount/discountEndDate")
                .and_then(Value::as_str)
                .map(String::from),
        });
    }
    out
}

fn offer_of(offer: &FreeOffer, claim: Claim) -> Offer {
    let (status, detail) = match claim {
        Claim::Claimed => (
            Status::Claimed,
            "Epic 주문 API로 받음 · 라이브러리에서 확인".to_string(),
        ),
        Claim::Owned => (Status::Owned, "이미 Epic 라이브러리에 있음".to_string()),
        Claim::Checkout => (
            Status::NeedsYou,
            "Epic이 웹 결제(캡차) 단계를 요구 · 링크에서 직접 받기".to_string(),
        ),
        Claim::Rejected(reason) if reason.ends_with("region_blocked") => (
            Status::RegionLocked,
            "Epic: 한국 계정에서 받을 수 없는 지역 제한".to_string(),
        ),
        Claim::Rejected(reason) => (Status::Failed, format!("Epic이 주문 거절: {reason}")),
        Claim::Unconfirmed(answer) => (
            Status::Failed,
            format!("주문 응답 {answer} · 라이브러리에 안 보여 다음 확인 때 다시 시도"),
        ),
        Claim::DryRun => (
            Status::NeedsYou,
            "dry run: 무료 확인만 하고 주문하지 않음".to_string(),
        ),
    };
    let mut out = Offer::new(
        format!("epic:{}", offer.slug),
        "Epic Games",
        offer.title.clone(),
        offer.url(),
        status,
        detail,
    );
    out.ends = offer.ends.clone();
    out
}

fn signin(detail: String) -> Offer {
    Offer::new(
        "signin:epic".into(),
        "Epic Games",
        "Epic Games 로그인 필요".into(),
        "https://www.epicgames.com/activate".into(),
        Status::NeedsYou,
        detail,
    )
}

/// One Epic pass: every free PC game, and with `mobile` every free mobile game, is claimed unless
/// the state already settled it.
pub fn hunt(auth_path: &Path, settled: &HashSet<String>, mobile: bool) -> StoreRun {
    let mut run = StoreRun::default();
    if let Err(e) = hunt_into(auth_path, settled, mobile, &mut run) {
        run.errors.push(format!("Epic Games: {e:#}"));
    }
    run
}

/// The mobile platforms a pass lists: none while `pqpsteam.stores.epic_mobile` is off.
fn mobile_platforms(mobile: bool) -> &'static [(&'static str, &'static str)] {
    if mobile { &MOBILE_PLATFORMS } else { &[] }
}

fn hunt_into(
    auth_path: &Path,
    settled: &HashSet<String>,
    mobile: bool,
    run: &mut StoreRun,
) -> Result<()> {
    let Some(auth) = load_device_auth(auth_path)? else {
        run.offers.push(signin(
            "서버에서 `pqpsteam epic-login`을 실행해 승인해 주세요".into(),
        ));
        return Ok(());
    };
    let epic = Epic::new()?;
    let android = match epic.device_auth_token(&auth)? {
        Ok(token) => token,
        Err(code) => {
            run.offers.push(signin(format!(
                "저장된 Epic 로그인이 거부됨({code}) · `pqpsteam epic-login` 다시 실행"
            )));
            return Ok(());
        }
    };
    let session = epic.launcher(&android)?;
    let country = android.country.as_str();
    let (offers, errors) = epic.free_offers(country, mobile);
    run.errors.extend(errors);
    let mut owned = epic.entitlements(&session)?;
    for mut offer in offers {
        if settled.contains(&format!("epic:{}", offer.slug)) {
            continue;
        }
        match epic.claim(&session, country, &mut offer, &mut owned, false) {
            Ok(claim) => run.offers.push(offer_of(&offer, claim)),
            Err(e) => run.errors.push(format!("Epic {}: {e:#}", offer.title)),
        }
    }
    Ok(())
}

/// Claims the free offer on one Epic store page, such as a free-to-play game; a dry run stops
/// before the order.
pub fn claim_page(auth_path: &Path, slug: &str, dry_run: bool) -> Result<Offer> {
    let auth = load_device_auth(auth_path)?
        .context("no Epic sign-in is stored; run pqpsteam epic-login first")?;
    let epic = Epic::new()?;
    let android = epic.sign_in(&auth)?;
    let session = epic.launcher(&android)?;
    let country = android.country.as_str();
    let mut offer = epic.offer_on_page(&session, slug, country)?;
    let mut owned = epic.entitlements(&session)?;
    let claim = epic.claim(&session, country, &mut offer, &mut owned, dry_run)?;
    Ok(offer_of(&offer, claim))
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri_complete: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Deserialize)]
struct Exchange {
    code: String,
}

#[derive(Deserialize)]
struct EpicError {
    #[serde(rename = "errorCode", default)]
    error_code: String,
}

pub struct Epic {
    http: reqwest::blocking::Client,
    /// The mobile listings answer 403 to clients that do not look like a browser.
    browser: Browser,
    account: String,
}

/// Epic's launcher refuses to order the 2026 holiday giveaways (My Time at Sandrock, PlateUp!,
/// Graveyard Keeper from 2026-12-18) with this code, while their store pages offer Get.
const LAUNCHER_REFUSED: &str =
    "errors.com.epicgames.ecommerce.orderprocessor.invalid_offers_code_redemption_only";

/// What a launcher order Epic answered with an error says about the offer: one the launcher may
/// not order is left to the store page's own checkout, as a `CHECKOUT` answer is.
fn refused_order(code: &str) -> Option<Claim> {
    (code == LAUNCHER_REFUSED).then_some(Claim::Checkout)
}

fn error_code(resp: reqwest::blocking::Response) -> String {
    let status = resp.status();
    resp.json::<EpicError>()
        .map(|e| e.error_code)
        .unwrap_or_else(|_| format!("HTTP {status}"))
}

pub fn load_device_auth(path: &Path) -> Result<Option<DeviceAuth>> {
    match std::fs::read_to_string(path) {
        Ok(raw) => Ok(Some(
            serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn save_device_auth(path: &Path, auth: &DeviceAuth) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    std::io::Write::write_all(&mut opts.open(&tmp)?, &serde_json::to_vec(auth)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn mask_name(name: &str) -> String {
    let first: String = name.chars().take(1).collect();
    format!("{first}***")
}

impl Epic {
    pub fn new() -> Result<Self> {
        Ok(Self {
            http: crate::net::home()
                .timeout(Duration::from_secs(30))
                .build()?,
            browser: Browser::new()?,
            account: ACCOUNT.into(),
        })
    }

    fn token(
        &self,
        client: (&str, &str),
        form: &[(&str, &str)],
    ) -> Result<reqwest::blocking::Response> {
        Ok(self
            .http
            .post(format!("{}/oauth/token", self.account))
            .basic_auth(client.0, Some(client.1))
            .form(form)
            .send()?)
    }

    /// Epic's answer to the stored device auth: a token, or the error code it refused it with.
    fn device_auth_token(&self, auth: &DeviceAuth) -> Result<std::result::Result<Token, String>> {
        let resp = self.token(
            ANDROID_CLIENT,
            &[
                ("grant_type", "device_auth"),
                ("account_id", &auth.account_id),
                ("device_id", &auth.device_id),
                ("secret", &auth.secret),
            ],
        )?;
        Ok(if resp.status().is_success() {
            Ok(resp.json()?)
        } else {
            Err(error_code(resp))
        })
    }

    /// Signs in with the stored device auth.
    pub fn sign_in(&self, auth: &DeviceAuth) -> Result<Token> {
        self.device_auth_token(auth)?
            .map_err(|code| anyhow!("Epic refused the stored device auth: {code}"))
    }

    fn exchange_code(&self, bearer: &str) -> Result<String> {
        let exchange: Exchange = self
            .http
            .get(format!("{}/oauth/exchange", self.account))
            .bearer_auth(bearer)
            .send()?
            .error_for_status()?
            .json()?;
        Ok(exchange.code)
    }

    /// Trades a signed-in token for the launcher client's.
    fn launcher(&self, signed_in: &Token) -> Result<Token> {
        let code = self.exchange_code(&signed_in.access_token)?;
        let resp = self.token(
            LAUNCHER_CLIENT,
            &[("grant_type", "exchange_code"), ("exchange_code", &code)],
        )?;
        if !resp.status().is_success() {
            bail!("Epic refused the launcher sign-in: {}", error_code(resp));
        }
        Ok(resp.json()?)
    }

    fn entitlements(&self, session: &Token) -> Result<Owned> {
        const PAGE: usize = 1000;
        let mut owned = Owned::new();
        let mut start = 0;
        loop {
            let page: Vec<Entitlement> = self
                .http
                .get(format!(
                    "{ENTITLEMENTS}/{}/entitlements?start={start}&count={PAGE}",
                    session.account_id
                ))
                .bearer_auth(&session.access_token)
                .send()?
                .error_for_status()?
                .json()?;
            let full = page.len() == PAGE;
            owned.extend(
                page.into_iter()
                    .filter(|e| e.status != "REVOKED")
                    .map(|e| (e.namespace, e.catalog_item_id)),
            );
            if !full {
                return Ok(owned);
            }
            start += PAGE;
        }
    }

    fn get_json(&self, url: &str) -> Result<Value> {
        Ok(self.http.get(url).send()?.error_for_status()?.json()?)
    }

    /// This week's free PC games and, with `mobile`, the free Android and iOS games, each listed once.
    fn free_offers(&self, country: &str, mobile: bool) -> (Vec<FreeOffer>, Vec<String>) {
        let mut offers: Vec<FreeOffer> = Vec::new();
        let mut errors = Vec::new();
        match self.get_json(&format!(
            "{PROMOTIONS}?locale=en-US&country={country}&allowCountries={country}"
        )) {
            Ok(doc) => offers.extend(parse_promotions(&doc, crate::now())),
            Err(e) => errors.push(format!("Epic 무료 게임 목록: {e:#}")),
        }
        for &(platform, label) in mobile_platforms(mobile) {
            match self.mobile_listing(country, platform) {
                Ok(doc) => {
                    for offer in parse_mobile(&doc, label, true) {
                        if !offers.iter().any(|o| o.slug == offer.slug) {
                            offers.push(offer);
                        }
                    }
                }
                Err(e) => errors.push(format!("Epic {label} 무료 게임 목록: {e:#}")),
            }
        }
        (offers, errors)
    }

    fn mobile_listing(&self, country: &str, platform: &str) -> Result<Value> {
        let page = self.browser.get(
            &format!(
                "{MOBILE}?count=10&country={country}&locale=en&platform={platform}&start=0&store=EGS"
            ),
            None,
        )?;
        Ok(serde_json::from_str(&page)?)
    }

    fn catalog_offer(
        &self,
        session: &Token,
        namespace: &str,
        offer_id: &str,
        country: &str,
    ) -> Result<Value> {
        Ok(self
            .http
            .get(format!(
                "{CATALOG}/{namespace}/offers/{offer_id}?country={country}&locale=en-US"
            ))
            .bearer_auth(&session.access_token)
            .send()?
            .error_for_status()?
            .json()?)
    }

    /// The offer behind a store page, refused unless it costs nothing right now. A mobile game has
    /// no desktop page; its offer is looked up on the mobile listings instead.
    fn offer_on_page(&self, session: &Token, slug: &str, country: &str) -> Result<FreeOffer> {
        let resp = self.http.get(format!("{STORE_CONTENT}/{slug}")).send()?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            for (platform, label) in MOBILE_PLATFORMS {
                let listing = self.mobile_listing(country, platform)?;
                if let Some(offer) = parse_mobile(&listing, label, false)
                    .into_iter()
                    .find(|o| o.slug == slug)
                {
                    return Ok(offer);
                }
            }
            bail!("Epic lists no free offer on page {slug}");
        }
        let content: Value = resp.error_for_status()?.json()?;
        let home = content["pages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| p["type"] == "productHome");
        let (Some(namespace), Some(offer_id)) = (
            home.and_then(|p| p["offer"]["namespace"].as_str()),
            home.and_then(|p| p["offer"]["id"].as_str()),
        ) else {
            bail!("Epic has no store page {slug}");
        };
        let o = self.catalog_offer(session, namespace, offer_id, country)?;
        if o["currentPrice"].as_u64() != Some(0) {
            bail!("{slug} is not free on Epic right now");
        }
        Ok(FreeOffer {
            slug: slug.into(),
            title: o["title"].as_str().unwrap_or(slug).into(),
            namespace: namespace.into(),
            offer_id: offer_id.into(),
            item_ids: item_ids(&o),
            ends: None,
        })
    }

    /// Orders a free offer through Epic's launcher purchase service; only the library proves it.
    fn claim(
        &self,
        session: &Token,
        country: &str,
        offer: &mut FreeOffer,
        owned: &mut Owned,
        dry_run: bool,
    ) -> Result<Claim> {
        if offer.item_ids.is_empty() {
            offer.item_ids = item_ids(&self.catalog_offer(
                session,
                &offer.namespace,
                &offer.offer_id,
                country,
            )?);
        }
        if offer.owned_in(owned) {
            return Ok(Claim::Owned);
        }
        if dry_run {
            return Ok(Claim::DryRun);
        }
        let resp = self
            .http
            .post(format!(
                "{ORDERS}/{}/orders/quickPurchase?country={country}&locale=en-US",
                session.account_id
            ))
            .bearer_auth(&session.access_token)
            .json(&json!({
                "salesChannel": "Launcher-purchase-client",
                "entitlementSource": "Launcher-purchase-client",
                "returnSplitPaymentItems": false,
                "lineOffers": [{ "offerId": offer.offer_id, "quantity": 1, "namespace": offer.namespace }],
            }))
            .send()?;
        let status = resp.status();
        if !status.is_success() {
            let code = error_code(resp);
            if let Some(claim) = refused_order(&code) {
                return Ok(claim);
            }
            bail!("quickPurchase {status}: {code}");
        }
        let answer: Value = resp.json()?;
        let outcome = answer["quickPurchaseStatus"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        match outcome.as_str() {
            "CHECKOUT" => return Ok(Claim::Checkout),
            "REJECTED" => {
                return Ok(Claim::Rejected(
                    answer["reasonCode"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                ));
            }
            _ => {}
        }
        // The order service answers before the library catches up.
        for pause in [0, 3, 5, 8] {
            std::thread::sleep(Duration::from_secs(pause));
            *owned = self.entitlements(session)?;
            if offer.owned_in(owned) {
                return Ok(Claim::Claimed);
            }
        }
        Ok(Claim::Unconfirmed(outcome))
    }

    /// The owner approves a device code at Epic's activation page; the device auth it yields is stored.
    pub fn login(&self, path: &Path) -> Result<()> {
        let http = &self.http;
        let resp = self.token(SWITCH_CLIENT, &[("grant_type", "client_credentials")])?;
        if !resp.status().is_success() {
            bail!("Epic client sign-in failed: {}", error_code(resp));
        }
        let client_token: Token = resp.json()?;
        let code: DeviceCode = http
            .post(format!("{}/oauth/deviceAuthorization", self.account))
            .bearer_auth(&client_token.access_token)
            .form(&[("prompt", "login")])
            .send()?
            .error_for_status()?
            .json()?;
        println!(
            "Open {} and approve code {} within {} minutes.",
            code.verification_uri_complete,
            code.user_code,
            code.expires_in / 60
        );

        let deadline = Instant::now() + Duration::from_secs(code.expires_in);
        let mut interval = code.interval.max(1);
        let switch: Token = loop {
            if Instant::now() >= deadline {
                bail!("the code expired before it was approved; run epic-login again");
            }
            std::thread::sleep(Duration::from_secs(interval));
            let resp = self.token(
                SWITCH_CLIENT,
                &[
                    ("grant_type", "device_code"),
                    ("device_code", &code.device_code),
                ],
            )?;
            if resp.status().is_success() {
                break resp.json()?;
            }
            match error_code(resp).as_str() {
                "errors.com.epicgames.account.oauth.authorization_pending" => {}
                "errors.com.epicgames.account.oauth.slow_down" => interval += 5,
                other => bail!("Epic refused the sign-in: {other}"),
            }
        };

        let exchange = self.exchange_code(&switch.access_token)?;
        let resp = self.token(
            ANDROID_CLIENT,
            &[
                ("grant_type", "exchange_code"),
                ("exchange_code", &exchange),
            ],
        )?;
        if !resp.status().is_success() {
            bail!(
                "Epic refused the exchange to the device-auth client: {}",
                error_code(resp)
            );
        }
        let token: Token = resp.json()?;
        let auth: DeviceAuth = http
            .post(format!(
                "{}/public/account/{}/deviceAuth",
                self.account, token.account_id
            ))
            .bearer_auth(&token.access_token)
            .send()?
            .error_for_status()?
            .json()?;
        save_device_auth(path, &auth)?;
        let check = self.sign_in(&auth)?;
        println!(
            "Signed in as {} and stored the device auth in {}.",
            mask_name(&check.display_name),
            path.display()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    #[test]
    fn a_free_game_the_launcher_may_not_order_goes_to_the_web_checkout() {
        assert_eq!(refused_order(LAUNCHER_REFUSED), Some(Claim::Checkout));
        for other in [
            "errors.com.epicgames.ecommerce.orderprocessor.region_blocked",
            "HTTP 400 Bad Request",
            "",
        ] {
            assert_eq!(refused_order(other), None, "{other}");
        }
    }

    fn basic(client: (&str, &str)) -> String {
        let req = reqwest::blocking::Client::new()
            .get("http://x")
            .basic_auth(client.0, Some(client.1))
            .build()
            .unwrap();
        req.headers()["authorization"].to_str().unwrap().to_string()
    }

    /// Epic's account service as it answered live on 2026-11-29: the Switch client starts device-code
    /// sign-ins but grants neither exchange_code nor device_auth, and its user token may not create a
    /// device auth (403); the Android client grants both.
    fn fake_epic() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (switch, android) = (
            basic(SWITCH_CLIENT),
            basic((
                "3f69e56c7649492c8cc29f1af08a8a12",
                "b51ee9cb12234f50a69efa67ef53812e",
            )),
        );
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut parts = line.split_whitespace();
                let (method, path) = (
                    parts.next().unwrap_or("").to_string(),
                    parts.next().unwrap_or("").to_string(),
                );
                let (mut auth, mut len) = (String::new(), 0usize);
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    let Some((name, value)) = header.trim_end().split_once(':') else {
                        break;
                    };
                    match name.to_ascii_lowercase().as_str() {
                        "authorization" => auth = value.trim().to_string(),
                        "content-length" => len = value.trim().parse().unwrap(),
                        _ => {}
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                let form = String::from_utf8(body).unwrap();
                let grant = |g: &str| {
                    form.contains(&format!("grant_type={g}&"))
                        || form.ends_with(&format!("grant_type={g}"))
                };
                let (status, reply) = match (method.as_str(), path.as_str()) {
                    ("POST", "/oauth/token") if auth == switch && grant("client_credentials") => {
                        (200, r#"{"access_token":"switch-app"}"#)
                    }
                    ("POST", "/oauth/token") if auth == switch && grant("device_code") => (
                        200,
                        r#"{"access_token":"switch-user","account_id":"acc","displayName":"Owner"}"#,
                    ),
                    ("POST", "/oauth/token")
                        if auth == android
                            && grant("exchange_code")
                            && form.contains("exchange_code=xc") =>
                    {
                        (
                            200,
                            r#"{"access_token":"android-user","account_id":"acc","displayName":"Owner"}"#,
                        )
                    }
                    ("POST", "/oauth/token")
                        if auth == android
                            && grant("device_auth")
                            && form.contains("secret=s3") =>
                    {
                        (
                            200,
                            r#"{"access_token":"android-user","account_id":"acc","displayName":"Owner"}"#,
                        )
                    }
                    ("POST", "/oauth/token") => (
                        400,
                        r#"{"errorCode":"errors.com.epicgames.common.oauth.unauthorized_client"}"#,
                    ),
                    ("POST", "/oauth/deviceAuthorization") if auth == "Bearer switch-app" => (
                        200,
                        r#"{"device_code":"dc","user_code":"UC","verification_uri_complete":"https://www.epicgames.com/activate?userCode=UC","expires_in":60,"interval":0}"#,
                    ),
                    ("GET", "/oauth/exchange") if auth == "Bearer switch-user" => {
                        (200, r#"{"code":"xc"}"#)
                    }
                    ("POST", "/public/account/acc/deviceAuth") if auth == "Bearer android-user" => {
                        (200, r#"{"accountId":"acc","deviceId":"d","secret":"s3"}"#)
                    }
                    _ => (
                        403,
                        r#"{"errorCode":"errors.com.epicgames.common.missing_permission"}"#,
                    ),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        base
    }

    #[test]
    fn an_approved_device_code_leaves_a_device_auth_that_signs_in_later() {
        let epic = Epic {
            http: reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap(),
            browser: Browser::new().unwrap(),
            account: fake_epic(),
        };
        let path =
            std::env::temp_dir().join(format!("epic-device-auth-test-{}.json", std::process::id()));
        let login = epic.login(&path);
        let stored = load_device_auth(&path);
        let _ = std::fs::remove_file(&path);
        login.unwrap();
        let auth = stored.unwrap().expect("device auth stored");
        assert_eq!(epic.sign_in(&auth).unwrap().account_id, "acc");
    }

    #[test]
    fn with_epic_mobile_off_a_pass_reads_only_the_pc_promotions() {
        let (proxy, requests) = crate::fake_http::serve(|_, _, _| (502, String::new()));
        let epic = Epic {
            http: reqwest::blocking::Client::builder()
                .proxy(reqwest::Proxy::all(&proxy).unwrap())
                .build()
                .unwrap(),
            browser: Browser::new().unwrap(),
            account: proxy.clone(),
        };
        let (offers, errors) = epic.free_offers("KR", false);
        assert!(offers.is_empty());
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("Epic 무료 게임 목록"), "{errors:?}");
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_dry_run_claim_sends_no_order() {
        let (proxy, requests) = crate::fake_http::serve(|_, _, _| (502, String::new()));
        let epic = Epic {
            http: reqwest::blocking::Client::builder()
                .proxy(reqwest::Proxy::all(&proxy).unwrap())
                .build()
                .unwrap(),
            browser: Browser::new().unwrap(),
            account: proxy.clone(),
        };
        let session = Token {
            access_token: "t".into(),
            account_id: "acc".into(),
            display_name: String::new(),
            country: "KR".into(),
        };
        let mut offer = FreeOffer {
            slug: "free-game".into(),
            title: "Free Game".into(),
            namespace: "ns".into(),
            offer_id: "o".into(),
            item_ids: vec!["i".into()],
            ends: None,
        };
        let claim = epic.claim(&session, "KR", &mut offer, &mut Owned::new(), true);
        assert!(requests.lock().unwrap().is_empty(), "an order went out");
        assert_eq!(claim.unwrap(), Claim::DryRun);
    }

    #[test]
    fn only_a_running_full_discount_counts_as_this_weeks_pc_giveaway() {
        let promo = |start: &str, end: &str, pct: u64| json!({ "promotionalOffers": [{ "promotionalOffers": [{ "startDate": start, "endDate": end, "discountSetting": { "discountPercentage": pct } }] }] });
        let doc = json!({ "data": { "Catalog": { "searchStore": { "elements": [
            { "title": "Bread and Fred", "id": "o1", "namespace": "n1", "items": [{ "id": "i1" }],
              "catalogNs": { "mappings": [{ "pageSlug": "bread-and-fred-1db362", "pageType": "productHome" }] },
              "promotions": promo("2026-11-26T16:00:00.000Z", "2026-12-03T16:00:00.000Z", 0) },
            { "title": "Next Week", "id": "o2", "namespace": "n2", "productSlug": "next-week",
              "promotions": { "promotionalOffers": [], "upcomingPromotionalOffers": promo("2026-12-03T16:00:00.000Z", "2026-12-10T16:00:00.000Z", 0)["promotionalOffers"] } },
            { "title": "Half Off", "id": "o3", "namespace": "n3", "productSlug": "half-off",
              "promotions": promo("2026-11-26T16:00:00.000Z", "2026-12-03T16:00:00.000Z", 50) },
            { "title": "Ended", "id": "o4", "namespace": "n4", "productSlug": "ended",
              "promotions": promo("2026-11-19T16:00:00.000Z", "2026-11-26T16:00:00.000Z", 0) }
        ] } } } });
        let now = crate::sites::parse_iso_utc("2026-11-29T00:00:00").unwrap();
        assert_eq!(
            parse_promotions(&doc, now),
            vec![FreeOffer {
                slug: "bread-and-fred-1db362".into(),
                title: "Bread and Fred".into(),
                namespace: "n1".into(),
                offer_id: "o1".into(),
                item_ids: vec!["i1".into()],
                ends: Some("2026-12-03T16:00:00.000Z".into()),
            }]
        );
    }

    #[test]
    fn a_mobile_offer_is_claimed_only_at_a_price_of_zero() {
        let offer = |slug: &str, kind: &str, price: u64| {
            json!({ "offerId": format!("o-{slug}"), "sandboxId": "ns", "content": {
                "title": slug, "catalogItemId": format!("i-{slug}"), "mapping": { "slug": slug },
                "purchase": [{ "purchaseType": kind, "price": { "decimalPrice": price } }] } })
        };
        let doc = json!({ "data": [
            { "type": "freeGame", "offers": [offer("tiny-android", "Claim", 0), offer("paid-android", "Purchase", 4100)] },
            { "type": "topSellers", "offers": [offer("other-android", "Claim", 0)] }
        ] });
        let got = parse_mobile(&doc, "Android", true);
        assert_eq!(got.len(), 1);
        assert_eq!(
            (got[0].slug.as_str(), got[0].title.as_str()),
            ("tiny-android", "tiny-android (Android)")
        );
        // Live 2026-11-29: the library holds catalog item f868f024… for a listing whose
        // catalogItemId is c7867390…, so the listing's id alone must not decide ownership.
        let owned: Owned = [("ns".to_string(), "i-tiny-android".to_string())].into();
        assert!(!got[0].owned_in(&owned));
        let every: Vec<String> = parse_mobile(&doc, "Android", false)
            .into_iter()
            .map(|o| o.slug)
            .collect();
        assert_eq!(every, vec!["tiny-android", "other-android"]);
    }
}
