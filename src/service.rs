use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const GONGIKMOA_OFFICES_URL: &str = "https://apiv2.gongikmoa.com/gov/offices";
const GONGIKMOA_SIGUNGUS_URL: &str = "https://apiv2.gongikmoa.com/gov/sigungus";
const GONGIKMOA_INSTITUTIONS_URL: &str = "https://apiv2.gongikmoa.com/gov/institutions";
const GONGIKMOA_NEXT_MOB_URL: &str = "https://apiv2.gongikmoa.com/gov/next-mob";
const KAKAO_ADDRESS_URL: &str = "https://dapi.kakao.com/v2/local/search/address.json";
const FALLBACK_GEOCODE_URL: &str = "https://k-skill-proxy.nomadamas.org/v1/kakao-local/geocode";
const KAKAO_CAR_DIRECTIONS_URL: &str = "https://apis-navi.kakaomobility.com/v1/directions";
const FALLBACK_CAR_DIRECTIONS_URL: &str =
    "https://k-skill-proxy.nomadamas.org/v1/kakao-mobility/directions";
const KAKAO_TRANSIT_URL: &str = "https://dapi.kakao.com/v2/routing/publictraffic";

const INSTITUTION_PAGE_SIZE: u32 = 30;
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_BACKOFF: Duration = Duration::from_millis(150);
const MAX_UPSTREAM_BODY_BYTES: u64 = 10 * 1024 * 1024;
const MAX_UPSTREAM_PAGES: u32 = 100;
const MAX_PAGINATED_ITEMS: usize = 10_000;
const MAX_OFFICE_CODES: usize = 64;
pub(crate) const MAX_ADDRESS_BYTES: usize = 256;
const MAX_GEOCODE_CACHE_ENTRIES: usize = 4_096;

pub const TRANSIT_REASON_KEY_MISSING: &str = "transit_key_missing";
pub const ROUTE_REASON_KEY_MISSING: &str = "key_missing";
pub const TRANSIT_REASON_NO_ROUTE: &str = "no_route";
pub const TRANSIT_REASON_UPSTREAM_ERROR: &str = "upstream_error";
pub(crate) const FALLBACK_PROXY_DISABLED_ERR: &str = "fallback_proxy_disabled";
const MAX_KAKAO_KEY_BYTES: usize = 256;
const MAX_SECRETS_FILE_BYTES: u64 = 64 * 1024;

#[derive(Clone, Default)]
pub struct KakaoKey(Option<String>);

impl fmt::Debug for KakaoKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KakaoKey")
            .field("present", &self.0.is_some())
            .finish()
    }
}

fn sanitize_kakao_key(raw: &str) -> Result<Option<String>, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_KAKAO_KEY_BYTES || trimmed.bytes().any(|b| !b.is_ascii_graphic()) {
        return Err(
            "warning: ignoring invalid KAKAO_REST_KEY (expected 1..=256 printable ASCII characters without spaces)",
        );
    }
    Ok(Some(trimmed.to_string()))
}

fn default_secret_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        paths.push(PathBuf::from(home).join(".config/gongikmap/secrets.env"));
    }
    paths
}

impl KakaoKey {
    pub fn load_with_warnings() -> (Self, Vec<&'static str>) {
        let paths = default_secret_paths();
        Self::load_from_checked(|k| std::env::var(k).ok(), &paths)
    }

    #[cfg(test)]
    pub fn load_from<F>(env_get: F, secret_paths: &[PathBuf]) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::load_from_checked(env_get, secret_paths).0
    }

    pub fn load_from_checked<F>(env_get: F, secret_paths: &[PathBuf]) -> (Self, Vec<&'static str>)
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut warnings = Vec::new();
        if let Some(val) = env_get("KAKAO_REST_KEY") {
            match sanitize_kakao_key(&val) {
                Ok(Some(valid)) => return (Self(Some(valid)), warnings),
                Ok(None) => {}
                Err(w) => warnings.push(w),
            }
        }
        for path in secret_paths {
            let Ok(meta) = fs::metadata(path) else {
                continue;
            };
            if !meta.is_file() {
                warnings.push("warning: ignoring non-regular secrets.env path");
                continue;
            }
            if meta.len() > MAX_SECRETS_FILE_BYTES {
                warnings.push("warning: ignoring oversized secrets.env (exceeds 64 KiB)");
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.mode() & 0o077 != 0 {
                    warnings.push(
                        "warning: secrets.env permissions allow group/other access; run chmod 600 ~/.config/gongikmap/secrets.env",
                    );
                }
            }
            let Ok(file) = fs::File::open(path) else {
                continue;
            };
            let mut contents = String::new();
            let Ok(bytes_read) = file
                .take(MAX_SECRETS_FILE_BYTES + 1)
                .read_to_string(&mut contents)
            else {
                continue;
            };
            if bytes_read as u64 > MAX_SECRETS_FILE_BYTES {
                warnings.push("warning: ignoring oversized secrets.env (exceeds 64 KiB)");
                continue;
            }
            if let Some(raw_val) = parse_secrets_env(&contents).remove("KAKAO_REST_KEY") {
                match sanitize_kakao_key(&raw_val) {
                    Ok(Some(valid)) => return (Self(Some(valid)), warnings),
                    Ok(None) => {}
                    Err(w) => warnings.push(w),
                }
            }
        }
        (Self(None), warnings)
    }

    #[cfg(test)]
    pub fn from_option(key: Option<String>) -> Self {
        Self(key.and_then(|k| sanitize_kakao_key(&k).ok().flatten()))
    }

    pub fn as_str(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

pub fn parse_secrets_env(contents: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for raw_line in contents.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export ") {
            line = rest.trim();
        }
        let Some((raw_k, raw_v)) = line.split_once('=') else {
            continue;
        };
        let key = raw_k.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let mut val = raw_v.trim();
        if val.len() >= 2
            && ((val.starts_with('"') && val.ends_with('"'))
                || (val.starts_with('\'') && val.ends_with('\'')))
        {
            val = val[1..val.len() - 1].trim();
        }
        if !val.is_empty() {
            map.insert(key.to_string(), val.to_string());
        }
    }
    map
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SigunguItem {
    pub code: u32,
    pub name: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub sub_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SigungusResponse {
    pub regions: Vec<String>,
    pub items: Vec<SigunguItem>,
}

#[derive(Debug, Deserialize)]
struct GongikmoaOfficesPage {
    #[serde(default)]
    items: Vec<RawOfficeItem>,
}

#[derive(Debug, Deserialize)]
struct RawOfficeItem {
    code: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct GeocodedPoint {
    pub x: f64,
    pub y: f64,
    pub address: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CarRoute {
    pub minutes: f64,
    pub km: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TransitRoute {
    pub minutes: f64,
    pub fare: i64,
    pub transfers: i64,
    pub mode: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProfileFilter {
    Mental,
    Spine,
    Criminal,
    Asthma,
    Atopy,
    Seizure,
    Tattoo,
    NoWelfare,
}

impl ProfileFilter {
    pub fn parse_csv(raw: &str) -> Result<Vec<Self>, String> {
        let mut out = Vec::new();
        for part in raw.split(',') {
            let token = part.trim();
            if token.is_empty() {
                continue;
            }
            let parsed = match token {
                "mental" => Self::Mental,
                "spine" => Self::Spine,
                "criminal" => Self::Criminal,
                "asthma" => Self::Asthma,
                "atopy" => Self::Atopy,
                "seizure" => Self::Seizure,
                "tattoo" => Self::Tattoo,
                "no_welfare" => Self::NoWelfare,
                _ => return Err(format!("유효하지 않은 filters 값입니다: {token}")),
            };
            if !out.contains(&parsed) {
                out.push(parsed);
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct MobSlot2027 {
    pub start_date: String,
    pub vacancy: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budae: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum BudaeFilter {
    #[default]
    All,
    Nonsan,
    Other,
    Unspecified,
}

impl BudaeFilter {
    pub(crate) fn matches(&self, value: Option<&str>) -> bool {
        let norm = value.map(str::trim).filter(|s| !s.is_empty());
        match self {
            Self::All => true,
            Self::Nonsan => norm.is_some_and(|b| b.contains("육군훈련소") || b.contains("논산")),
            Self::Other => norm.is_some_and(|b| !b.contains("육군훈련소") && !b.contains("논산")),
            Self::Unspecified => norm.is_none(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SearchOpts {
    pub month: Option<u32>,
    pub start_date: Option<String>,
    pub budae: BudaeFilter,
    pub service_field: Option<String>,
}
impl SearchOpts {
    fn filter_slots(&self, slots: &mut Vec<MobSlot2027>) -> [u32; 12] {
        let mut months = [0u32; 12];
        slots.retain(|slot| {
            if !self.budae.matches(slot.budae.as_deref()) {
                return false;
            }
            let month = date_month(&slot.start_date);
            if let Some(m) = month {
                let total = &mut months[(m - 1) as usize];
                *total = total.saturating_add(slot.vacancy);
            }
            (self.month.is_none() || self.month == month)
                && self
                    .start_date
                    .as_ref()
                    .is_none_or(|date| date == &slot.start_date)
        });
        months
    }

    pub(crate) fn parse(params: &HashMap<String, String>) -> Result<Self, SearchError> {
        let string = |key| {
            params
                .get(key)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        Ok(Self {
            month: string("month")
                .map(|s| {
                    s.parse::<u32>()
                        .ok()
                        .filter(|v| (1..=12).contains(v))
                        .ok_or_else(|| SearchError::BadRequest("month는 1~12여야 합니다.".into()))
                })
                .transpose()?,
            budae: match string("budae").as_deref().unwrap_or("all") {
                "all" => BudaeFilter::All,
                "nonsan" => BudaeFilter::Nonsan,
                "other" => BudaeFilter::Other,
                "none" => BudaeFilter::Unspecified,
                _ => {
                    return Err(SearchError::BadRequest(
                        "훈련부대 값이 올바르지 않습니다.".into(),
                    ))
                }
            },
            start_date: string("startDate"),
            service_field: string("serviceField"),
        })
    }
}

pub(crate) fn date_month(date: &str) -> Option<u32> {
    date.get(5..7)?
        .parse()
        .ok()
        .filter(|m| (1..=12).contains(m))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnlocatedItem {
    pub institution_code: u64,
    pub name: String,
    pub r#type: String,
    pub address: String,
    pub workplace_note: Option<String>,
    pub phone: Option<String>,
    pub restrictions: Vec<String>,
    pub quota_2027: u32,
    pub slots_2027: Vec<MobSlot2027>,
    #[serde(default)]
    pub service_fields: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchItem {
    pub x: f64,
    pub y: f64,
    pub is_hq_address: bool,
    #[serde(default)]
    pub service_fields: Vec<String>,
    pub institution_code: u64,
    pub name: String,
    pub r#type: String,
    pub address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workplace_note: Option<String>,
    pub phone: Option<String>,
    pub distance_m: i64,
    pub car: Option<CarRoute>,
    pub car_reason: Option<&'static str>,
    pub transit: Option<TransitRoute>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transit_reason: Option<String>,
    pub restrictions: Vec<String>,
    pub quota_2027: u32,
    pub slots_2027: Vec<MobSlot2027>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    pub month_summary_2027: [u32; 12],
    pub available_service_fields: Vec<String>,
    pub unlocated_items: Vec<UnlocatedItem>,
    pub origin: GeocodedPoint,
    pub items: Vec<SearchItem>,
    pub skipped: usize,
    pub filtered_out: usize,
    pub total: usize,
    pub only_2027: bool,
    pub quota_2027_known: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstitutionCatalogItem {
    pub institution_code: u64,
    pub name: String,
    pub r#type: String,
    pub address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workplace_note: Option<String>,
    pub is_hq_address: bool,
    pub restrictions: Vec<String>,
    #[serde(default)]
    pub service_fields: Vec<String>,
    pub distance_m: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstitutionCatalogResponse {
    pub sigungu_code: u32,
    pub total: usize,
    pub items: Vec<InstitutionCatalogItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GongikmoaSigungusPage {
    #[serde(default)]
    total_pages: u32,
    #[serde(default)]
    items: Vec<SigunguItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GongikmoaInstitutionsPage {
    #[serde(default)]
    total_pages: u32,
    #[serde(default)]
    items: Vec<RawInstitution>,
}

#[derive(Debug, Default, Deserialize)]
pub struct RawRestrictDisease {
    pub id: u32,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawInstitution {
    #[serde(default)]
    pub institution_code: u64,
    #[serde(default, alias = "insName")]
    pub name: String,
    #[serde(default, rename = "type", alias = "insType")]
    pub inst_type: String,
    #[serde(default)]
    pub main_institution_name: Option<String>,
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub phone_number: Option<String>,
    #[serde(default)]
    pub restrict_diseases_text: Option<String>,
    #[serde(default)]
    pub sexual_offense_restricted_yn: Option<String>,
    #[serde(default)]
    pub restrict_diseases: Vec<RawRestrictDisease>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawNextMobSlot {
    pub sigungu: Option<DistrictName>,
    #[serde(default)]
    pub start_date: String,
    #[serde(default)]
    pub vacancy: u32,
    #[serde(default)]
    pub budae: Option<String>,
    #[serde(default)]
    pub institution: Option<RawInstitution>,
}

#[derive(Debug, Deserialize)]
pub struct DistrictName {
    pub name: String,
}

#[derive(Debug, Deserialize)]
struct KakaoAddressResponse {
    #[serde(default)]
    documents: Vec<KakaoAddressDoc>,
}

#[derive(Debug, Deserialize)]
struct KakaoAddressDoc {
    x: String,
    y: String,
    address_name: Option<String>,
    address: Option<KakaoAddressDetail>,
    road_address: Option<KakaoAddressDetail>,
}

#[derive(Debug, Deserialize)]
struct KakaoAddressDetail {
    address_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CarDirectionsResponse {
    #[serde(default)]
    routes: Vec<CarDirectionsRoute>,
}

#[derive(Debug, Deserialize)]
struct CarDirectionsRoute {
    #[serde(default)]
    result_code: Option<serde_json::Value>,
    summary: Option<CarDirectionsSummary>,
}

#[derive(Debug, Deserialize)]
struct CarDirectionsSummary {
    distance: f64,
    duration: f64,
}

#[derive(Debug, Deserialize)]
struct PublicTrafficResponse {
    #[serde(default)]
    status: String,
    #[serde(default)]
    routes: Vec<PublicTrafficRoute>,
}

#[derive(Debug, Deserialize)]
struct PublicTrafficRoute {
    properties: Option<PublicTrafficProps>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PublicTrafficProps {
    #[serde(rename = "type", default)]
    route_type: String,
    total_time: Option<f64>,
    #[serde(default)]
    transfers: i64,
    fare: Option<PublicTrafficFare>,
}

#[derive(Debug, Deserialize)]
struct PublicTrafficFare {
    value: Option<i64>,
    min: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct YearPlanEntry {
    pub year: u32,
    pub vacancy: u32,
    pub service_field_name: String,
}

#[derive(Hash, Eq, PartialEq, Clone, Copy)]
pub(crate) struct QuantizedRouteKey {
    coords: [i32; 4],
    transit: bool,
}

impl QuantizedRouteKey {
    pub(crate) fn new(coords: [f64; 4], transit: bool) -> Self {
        Self {
            coords: coords.map(|v| (v * 10000.).round() as i32),
            transit,
        }
    }
}

#[derive(Clone)]
enum CachedRouteEntry {
    Car(Option<CarRoute>),
    Transit(Option<TransitRoute>),
}

fn insert_timed<K: std::hash::Hash + Eq + Clone, V>(
    memo: &mut HashMap<K, (Instant, V)>,
    key: K,
    value: V,
    max: usize,
) {
    if memo.len() >= max && !memo.contains_key(&key) {
        if let Some(oldest) = memo.iter().min_by_key(|(_, v)| v.0).map(|(k, _)| k.clone()) {
            memo.remove(&oldest);
        }
    }
    memo.insert(key, (Instant::now(), value));
}

pub struct Backend {
    year_plans_memo: Mutex<HashMap<u64, Vec<YearPlanEntry>>>,
    route_memo: Mutex<HashMap<QuantizedRouteKey, (Instant, CachedRouteEntry)>>,
    agent: ureq::Agent,
    kakao_key: KakaoKey,
    allow_fallback_proxy: bool,
    geocode_memo: Mutex<HashMap<String, (Instant, Option<GeocodedPoint>)>>,
    sigungus_memo: Mutex<Option<SigungusResponse>>,
}

fn sanitize_upstream_error(err: &ureq::Error) -> String {
    match err {
        ureq::Error::StatusCode(code) => format!("upstream status {code}"),
        ureq::Error::Timeout(_) => "upstream request timed out".to_string(),
        ureq::Error::BodyExceedsLimit(_) => "upstream response too large".to_string(),
        ureq::Error::RequireHttpsOnly(_) => "upstream https required".to_string(),
        ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => {
            "upstream redirect rejected".to_string()
        }
        _ => "upstream request failed".to_string(),
    }
}

fn is_retryable_ureq_error(err: &ureq::Error) -> bool {
    matches!(
        err,
        ureq::Error::StatusCode(500 | 502 | 503 | 504)
            | ureq::Error::Io(_)
            | ureq::Error::Timeout(_)
            | ureq::Error::ConnectionFailed
    )
}

fn route_error_reason(err: &ureq::Error) -> &'static str {
    match err {
        ureq::Error::StatusCode(401 | 403) => "auth_error",
        ureq::Error::StatusCode(429) => "rate_limited",
        _ => TRANSIT_REASON_UPSTREAM_ERROR,
    }
}

pub(crate) fn validate_address(s: &str) -> Result<&str, String> {
    if s.len() > MAX_ADDRESS_BYTES {
        return Err(format!(
            "주소는 최대 {MAX_ADDRESS_BYTES}바이트까지 입력할 수 있습니다."
        ));
    }
    Ok(s.trim())
}

pub(crate) fn optional_address<'a>(
    params: &'a HashMap<String, String>,
    key: &str,
) -> Result<Option<&'a str>, SearchError> {
    Ok(params
        .get(key)
        .map(|s| validate_address(s))
        .transpose()
        .map_err(SearchError::BadRequest)?
        .filter(|s| !s.is_empty()))
}

fn checked_total_pages(total_pages: u32) -> Result<u32, String> {
    if total_pages > MAX_UPSTREAM_PAGES {
        return Err(format!(
            "upstream page count {total_pages} exceeds limit {MAX_UPSTREAM_PAGES}"
        ));
    }
    Ok(total_pages.max(1))
}

fn check_item_limit(current: usize, incoming: usize) -> Result<(), String> {
    if current.saturating_add(incoming) > MAX_PAGINATED_ITEMS {
        return Err(format!(
            "upstream item count exceeds limit {MAX_PAGINATED_ITEMS}"
        ));
    }
    Ok(())
}

fn extract_office_codes(offices: GongikmoaOfficesPage) -> Result<Vec<String>, String> {
    let mut seen = HashSet::new();
    let mut office_codes = Vec::new();
    for item in offices.items {
        let candidate = match item.code {
            serde_json::Value::String(s) => s.trim().to_string(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if !((1..=16).contains(&candidate.len()) && candidate.bytes().all(|b| b.is_ascii_digit())) {
            continue;
        }
        if seen.insert(candidate.clone()) {
            if office_codes.len() >= MAX_OFFICE_CODES {
                return Err(format!(
                    "upstream office count exceeds limit {MAX_OFFICE_CODES}"
                ));
            }
            office_codes.push(candidate);
        }
    }
    if office_codes.is_empty() {
        office_codes.push("2".to_string());
    }
    Ok(office_codes)
}

fn cache_geocode(
    memo: &mut HashMap<String, (Instant, Option<GeocodedPoint>)>,
    key: String,
    value: Option<GeocodedPoint>,
) {
    if memo.len() >= MAX_GEOCODE_CACHE_ENTRIES && !memo.contains_key(&key) {
        memo.retain(|_, (at, pt)| pt.is_some() || at.elapsed() < Duration::from_secs(300));
        if memo.len() >= MAX_GEOCODE_CACHE_ENTRIES {
            return;
        }
    }
    memo.insert(key, (Instant::now(), value));
}

fn car_directions_target(has_kakao_key: bool) -> (&'static str, bool) {
    if has_kakao_key {
        (KAKAO_CAR_DIRECTIONS_URL, true)
    } else {
        (FALLBACK_CAR_DIRECTIONS_URL, false)
    }
}

fn get_text_with_retry_agent(
    agent: &ureq::Agent,
    url: &str,
    kakao_key: Option<&str>,
) -> Result<String, ureq::Error> {
    let fetch = || {
        let mut req = agent.get(url);
        if let Some(key) = kakao_key {
            req = req.header("Authorization", &format!("KakaoAK {key}"));
        }
        let mut response = req.call()?;
        if !response.status().is_success() {
            return Err(ureq::Error::StatusCode(response.status().as_u16()));
        }
        response
            .body_mut()
            .with_config()
            .limit(MAX_UPSTREAM_BODY_BYTES)
            .read_to_string()
    };
    match fetch() {
        Err(e) if is_retryable_ureq_error(&e) => {
            thread::sleep(RETRY_BACKOFF);
            fetch()
        }
        result => result,
    }
}

pub(crate) fn route_result<T>(
    result: Result<Option<T>, &'static str>,
) -> (Option<T>, Option<&'static str>) {
    match result {
        Ok(Some(v)) => (Some(v), None),
        Ok(None) => (None, Some(TRANSIT_REASON_NO_ROUTE)),
        Err(reason) => (None, Some(reason)),
    }
}

fn fetch_sigungus_for_office(
    agent: &ureq::Agent,
    office_code: &str,
) -> Result<Vec<SigunguItem>, String> {
    let first_url = format!("{GONGIKMOA_SIGUNGUS_URL}?officeCode={office_code}&pageNo=1");
    let body = get_text_with_retry_agent(agent, &first_url, None)
        .map_err(|e| sanitize_upstream_error(&e))?;
    let first: GongikmoaSigungusPage = serde_json::from_str(&body)
        .map_err(|e| format!("sigungus office {office_code} parse error: {e}"))?;
    let total_pages = checked_total_pages(first.total_pages)?;
    check_item_limit(0, first.items.len())?;
    let mut items = first.items;

    for page in 2..=total_pages {
        let url = format!("{GONGIKMOA_SIGUNGUS_URL}?officeCode={office_code}&pageNo={page}");
        let page_body = get_text_with_retry_agent(agent, &url, None)
            .map_err(|e| sanitize_upstream_error(&e))?;
        let parsed: GongikmoaSigungusPage = serde_json::from_str(&page_body)
            .map_err(|e| format!("sigungus office {office_code} page {page} parse error: {e}"))?;
        check_item_limit(items.len(), parsed.items.len())?;
        items.extend(parsed.items);
    }

    Ok(items)
}

pub fn split_region_and_sigungu(full_name: &str) -> (String, String) {
    let trimmed = full_name.trim();
    match trimmed.split_once(char::is_whitespace) {
        Some((region, rest)) => {
            let sub = rest.trim();
            if sub.is_empty() {
                (region.to_string(), region.to_string())
            } else {
                (region.to_string(), sub.to_string())
            }
        }
        None => (trimmed.to_string(), trimmed.to_string()),
    }
}

fn region_sort_rank(region: &str) -> usize {
    match region {
        "서울특별시" => 0,
        "경기도" => 1,
        "인천광역시" => 2,
        "부산광역시" => 3,
        "대구광역시" => 4,
        "대전광역시" => 5,
        "울산광역시" => 6,
        "세종특별자치시" => 7,
        "광주광역시" => 8,
        "전남광주통합특별시" => 9,
        "강원특별자치도" => 10,
        "충청북도" => 11,
        "충청남도" => 12,
        "전북특별자치도" => 13,
        "전라남도" => 14,
        "경상북도" => 15,
        "경상남도" => 16,
        "제주특별자치도" => 17,
        _ => 99,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

// Join contiguous batches in input order so equal-distance candidates keep their rank.
pub(crate) fn parallel_map<T: Send, R: Send>(items: Vec<T>, f: impl Fn(T) -> R + Sync) -> Vec<R> {
    let batch_size = items.len().div_ceil(6).max(1);
    thread::scope(|scope| {
        let mut workers = Vec::new();
        let mut items = items.into_iter();
        while items.len() > 0 {
            let batch: Vec<_> = items.by_ref().take(batch_size).collect();
            let f = &f;
            workers.push(scope.spawn(move || batch.into_iter().map(f).collect::<Vec<_>>()));
        }
        workers
            .into_iter()
            .flat_map(|w| w.join().expect("search worker panicked"))
            .collect()
    })
}

impl Backend {
    #[cfg(test)]
    pub fn new(kakao_key: KakaoKey) -> Self {
        Self::with_options(kakao_key, true)
    }

    pub fn with_options(kakao_key: KakaoKey, allow_fallback_proxy: bool) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(UPSTREAM_TIMEOUT))
            .https_only(true)
            .proxy(None)
            .max_redirects(0)
            .build();
        Self {
            year_plans_memo: Mutex::default(),
            route_memo: Mutex::default(),
            agent: config.into(),
            kakao_key,
            allow_fallback_proxy,
            geocode_memo: Mutex::default(),
            sigungus_memo: Mutex::default(),
        }
    }

    fn request_upstream(&self, url: &str, kakao_auth: bool) -> Result<String, ureq::Error> {
        let key = if kakao_auth {
            self.kakao_key.as_str()
        } else {
            None
        };
        get_text_with_retry_agent(&self.agent, url, key)
    }

    pub(crate) fn get_text_with_retry(
        &self,
        url: &str,
        kakao_auth: bool,
    ) -> Result<String, String> {
        self.request_upstream(url, kakao_auth)
            .map_err(|e| sanitize_upstream_error(&e))
    }

    pub(crate) fn get_route_text(
        &self,
        url: &str,
        kakao_auth: bool,
    ) -> Result<String, &'static str> {
        self.request_upstream(url, kakao_auth)
            .map_err(|e| route_error_reason(&e))
    }

    pub fn fetch_sigungus(&self) -> Result<SigungusResponse, String> {
        if let Some(cached) = lock(&self.sigungus_memo).as_ref() {
            return Ok(cached.clone());
        }

        let offices_body = self.get_text_with_retry(GONGIKMOA_OFFICES_URL, false)?;
        let offices: GongikmoaOfficesPage =
            serde_json::from_str(&offices_body).map_err(|e| format!("offices parse error: {e}"))?;

        let office_codes = extract_office_codes(offices)?;

        let results = parallel_map(office_codes, |code| {
            fetch_sigungus_for_office(&self.agent, &code)
        });

        let mut seen_codes = HashSet::new();
        let mut items = Vec::new();
        for res in results {
            let office_items = res?;
            for mut item in office_items {
                if !seen_codes.insert(item.code) {
                    continue;
                }
                check_item_limit(items.len(), 1)?;
                let (region, sub_name) = split_region_and_sigungu(&item.name);
                item.region = region;
                item.sub_name = sub_name;
                items.push(item);
            }
        }

        items.sort_by(|a, b| {
            region_sort_rank(&a.region)
                .cmp(&region_sort_rank(&b.region))
                .then_with(|| a.region.cmp(&b.region))
                .then_with(|| a.sub_name.cmp(&b.sub_name))
        });

        let mut seen_regions = HashSet::new();
        let mut regions = Vec::new();
        for item in &items {
            if !item.region.is_empty() && seen_regions.insert(item.region.clone()) {
                regions.push(item.region.clone());
            }
        }

        let resp = SigungusResponse { regions, items };
        *lock(&self.sigungus_memo) = Some(resp.clone());
        Ok(resp)
    }

    pub(crate) fn fetch_institutions(
        &self,
        sigungu_code: u32,
    ) -> Result<Vec<RawInstitution>, String> {
        let first_url = format!(
            "{GONGIKMOA_INSTITUTIONS_URL}?pageNo=1&pageSize={INSTITUTION_PAGE_SIZE}&sigunguCode={sigungu_code}&includes=restrict_diseases"
        );
        let body = self.get_text_with_retry(&first_url, false)?;
        let first: GongikmoaInstitutionsPage =
            serde_json::from_str(&body).map_err(|e| format!("institutions parse error: {e}"))?;
        let total_pages = checked_total_pages(first.total_pages)?;
        check_item_limit(0, first.items.len())?;
        let mut items = first.items;

        for page in 2..=total_pages {
            let url = format!(
                "{GONGIKMOA_INSTITUTIONS_URL}?pageNo={page}&pageSize={INSTITUTION_PAGE_SIZE}&sigunguCode={sigungu_code}&includes=restrict_diseases"
            );
            let body = self
                .get_text_with_retry(&url, false)
                .map_err(|e| format!("institutions page {page} fetch failed: {e}"))?;
            let parsed: GongikmoaInstitutionsPage = serde_json::from_str(&body)
                .map_err(|e| format!("institutions page {page} parse failed: {e}"))?;
            check_item_limit(items.len(), parsed.items.len())?;
            items.extend(parsed.items);
        }

        Ok(items)
    }

    pub(crate) fn fetch_next_mob(&self, sigungu_code: u32) -> Result<Vec<RawNextMobSlot>, String> {
        let url = format!("{GONGIKMOA_NEXT_MOB_URL}?sigunguCode={sigungu_code}");
        let body = self.get_text_with_retry(&url, false)?;
        serde_json::from_str(&body).map_err(|e| format!("next-mob parse error: {e}"))
    }

    pub fn geocode(&self, query: &str) -> Result<Option<GeocodedPoint>, String> {
        let trimmed = validate_address(query)?;
        if trimmed.is_empty() {
            return Ok(None);
        }
        if let Some(point) = self.cached_geocode(trimmed) {
            return Ok(point);
        }
        let point = self.geocode_origin(trimmed)?;
        cache_geocode(
            &mut lock(&self.geocode_memo),
            trimmed.to_owned(),
            point.clone(),
        );
        Ok(point)
    }

    #[cfg(test)]
    pub(crate) fn insert_geocode_memo(&self, key: &str, point: Option<GeocodedPoint>) {
        lock(&self.geocode_memo).insert(key.to_owned(), (Instant::now(), point));
    }

    pub(crate) fn cached_geocode(&self, address: &str) -> Option<Option<GeocodedPoint>> {
        lock(&self.geocode_memo)
            .get(address)
            .filter(|(at, point)| point.is_some() || at.elapsed() < Duration::from_secs(300))
            .map(|(_, point)| point.clone())
    }

    fn institution_points<'a>(
        &self,
        raw_addresses: impl Iterator<Item = &'a str>,
        fetch: impl Fn(&str) -> Option<GeocodedPoint> + Sync,
    ) -> HashMap<String, Option<GeocodedPoint>> {
        let addresses: HashSet<_> = raw_addresses
            .map(clean_geocode_address)
            .filter(|a| !a.is_empty())
            .collect();
        let mut points = HashMap::new();
        let mut missing = Vec::new();
        for a in addresses {
            if let Some(point) = self.cached_geocode(a) {
                points.insert(a.to_owned(), point);
            } else {
                missing.push(a);
            }
        }
        points.extend(parallel_map(missing, |a| (a.to_owned(), fetch(a))));
        points
    }

    pub(crate) fn has_kakao_key(&self) -> bool {
        self.kakao_key.as_str().is_some()
    }

    pub(crate) fn geocode_origin(&self, trimmed: &str) -> Result<Option<GeocodedPoint>, String> {
        let validated = validate_address(trimmed)?;
        if !self.has_kakao_key() && !self.allow_fallback_proxy {
            return Err(FALLBACK_PROXY_DISABLED_ERR.to_string());
        }
        let encoded = percent_encode(validated);
        let (url, use_auth) = if self.has_kakao_key() {
            (format!("{KAKAO_ADDRESS_URL}?query={encoded}"), true)
        } else {
            (format!("{FALLBACK_GEOCODE_URL}?q={encoded}"), false)
        };

        let body = self.get_text_with_retry(&url, use_auth)?;
        parse_kakao_address_response(&body, trimmed)
    }

    pub(crate) fn fetch_year_plans_cached(&self, code: u64) -> Result<Vec<YearPlanEntry>, String> {
        if let Some(plans) = lock(&self.year_plans_memo).get(&code) {
            return Ok(plans.clone());
        }
        let body = self.get_text_with_retry(
            &format!("https://apiv2.gongikmoa.com/gov/mob/year-plans/{code}"),
            false,
        )?;
        let mut plans: Vec<YearPlanEntry> =
            serde_json::from_str(&body).map_err(|e| e.to_string())?;
        plans.sort_by_key(|p| std::cmp::Reverse(p.year));
        let mut memo = lock(&self.year_plans_memo);
        if memo.len() >= 2048 && !memo.contains_key(&code) {
            if let Some(k) = memo.keys().next().copied() {
                memo.remove(&k);
            }
        }
        memo.insert(code, plans.clone());
        Ok(plans)
    }

    pub(crate) fn fetch_service_fields_for_codes(
        &self,
        codes: &[u64],
    ) -> HashMap<u64, Vec<String>> {
        let mut distinct = codes.to_vec();
        distinct.sort_unstable();
        distinct.dedup();
        distinct.retain(|&c| c > 0);
        let names = |plans: &[YearPlanEntry]| {
            let mut fields = Vec::new();
            for plan in plans {
                let name = plan.service_field_name.trim();
                if !name.is_empty() && !fields.iter().any(|s| s == name) {
                    fields.push(name.to_owned());
                }
            }
            fields
        };
        let mut result = HashMap::new();
        {
            let memo = lock(&self.year_plans_memo);
            distinct.retain(|code| {
                if let Some(plans) = memo.get(code) {
                    result.insert(*code, names(plans));
                    false
                } else {
                    true
                }
            });
        }
        result.extend(parallel_map(distinct, |code| {
            (
                code,
                names(&self.fetch_year_plans_cached(code).unwrap_or_default()),
            )
        }));
        result
    }

    fn cached_route(&self, key: QuantizedRouteKey) -> Option<CachedRouteEntry> {
        lock(&self.route_memo)
            .get(&key)
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(900))
            .map(|(_, v)| v.clone())
    }

    pub(crate) fn fetch_car(
        &self,
        ox: f64,
        oy: f64,
        dx: f64,
        dy: f64,
    ) -> Result<String, &'static str> {
        if !self.has_kakao_key() && !self.allow_fallback_proxy {
            return Err(ROUTE_REASON_KEY_MISSING);
        }
        let (endpoint, use_auth) = car_directions_target(self.has_kakao_key());
        self.get_route_text(
            &format!("{endpoint}?origin={ox},{oy}&destination={dx},{dy}"),
            use_auth,
        )
    }

    pub(crate) fn fetch_car_cached(
        &self,
        ox: f64,
        oy: f64,
        dx: f64,
        dy: f64,
    ) -> Result<Option<CarRoute>, &'static str> {
        let key = QuantizedRouteKey::new([ox, oy, dx, dy], false);
        if let Some(CachedRouteEntry::Car(route)) = self.cached_route(key) {
            return Ok(route);
        }
        let body = self.fetch_car(ox, oy, dx, dy)?;
        let route = parse_car_response(&body).map_err(|_| TRANSIT_REASON_UPSTREAM_ERROR)?;
        insert_timed(
            &mut lock(&self.route_memo),
            key,
            CachedRouteEntry::Car(route.clone()),
            1024,
        );
        Ok(route)
    }

    pub(crate) fn warm_car_routes(
        &self,
        origin: [f64; 2],
        dests: &[[f64; 2]],
    ) -> HashMap<QuantizedRouteKey, Result<Option<CarRoute>, &'static str>> {
        let mut seen = HashSet::new();
        let mut out = HashMap::new();
        if !self.has_kakao_key() && !self.allow_fallback_proxy {
            for &[dx, dy] in dests {
                let key = QuantizedRouteKey::new([origin[0], origin[1], dx, dy], false);
                if seen.insert(key) {
                    out.insert(key, Err(ROUTE_REASON_KEY_MISSING));
                }
            }
            return out;
        }
        let mut missing = Vec::new();
        for &[dx, dy] in dests {
            let key = QuantizedRouteKey::new([origin[0], origin[1], dx, dy], false);
            if !seen.insert(key) {
                continue;
            }
            if let Some(CachedRouteEntry::Car(route)) = self.cached_route(key) {
                out.insert(key, Ok(route));
            } else {
                missing.push((key, [dx, dy]));
            }
        }
        if !missing.is_empty() {
            out.extend(parallel_map(missing, |(key, [dx, dy])| {
                (key, self.fetch_car_cached(origin[0], origin[1], dx, dy))
            }));
        }
        out
    }

    pub(crate) fn warm_transit_routes(
        &self,
        origin: [f64; 2],
        dests: &[[f64; 2]],
    ) -> HashMap<QuantizedRouteKey, (Option<TransitRoute>, Option<String>)> {
        let mut seen = HashSet::new();
        let mut out = HashMap::new();
        if !self.has_kakao_key() {
            for &[dx, dy] in dests {
                let key = QuantizedRouteKey::new([origin[0], origin[1], dx, dy], true);
                if seen.insert(key) {
                    out.insert(key, (None, Some(TRANSIT_REASON_KEY_MISSING.to_string())));
                }
            }
            return out;
        }
        let mut missing = Vec::new();
        for &[dx, dy] in dests {
            let key = QuantizedRouteKey::new([origin[0], origin[1], dx, dy], true);
            if !seen.insert(key) {
                continue;
            }
            if let Some(CachedRouteEntry::Transit(route)) = self.cached_route(key) {
                let reason = route.is_none().then(|| TRANSIT_REASON_NO_ROUTE.to_owned());
                out.insert(key, (route, reason));
            } else {
                missing.push((key, [dx, dy]));
            }
        }
        if !missing.is_empty() {
            out.extend(parallel_map(missing, |(key, [dx, dy])| {
                (key, self.fetch_transit_cached(origin[0], origin[1], dx, dy))
            }));
        }
        out
    }

    pub(crate) fn fetch_transit_cached(
        &self,
        ox: f64,
        oy: f64,
        dx: f64,
        dy: f64,
    ) -> (Option<TransitRoute>, Option<String>) {
        let key = QuantizedRouteKey::new([ox, oy, dx, dy], true);
        if let Some(CachedRouteEntry::Transit(route)) = self.cached_route(key) {
            let reason = route.is_none().then(|| TRANSIT_REASON_NO_ROUTE.to_owned());
            return (route, reason);
        }
        let result = self.fetch_transit(ox, oy, dx, dy);
        if result.0.is_some() || result.1.as_deref() == Some(TRANSIT_REASON_NO_ROUTE) {
            insert_timed(
                &mut lock(&self.route_memo),
                key,
                CachedRouteEntry::Transit(result.0.clone()),
                1024,
            );
        }
        result
    }

    pub fn institution_catalog(
        &self,
        sigungu_code: u32,
        address: Option<&str>,
    ) -> Result<InstitutionCatalogResponse, SearchError> {
        let origin = match address
            .map(validate_address)
            .transpose()
            .map_err(SearchError::BadRequest)?
            .filter(|s| !s.is_empty())
        {
            Some(addr) => match self.geocode_origin(addr) {
                Ok(Some(pt)) => Some(pt),
                Ok(None) => {
                    return Err(SearchError::BadRequest(
                        "기준 주소를 찾을 수 없습니다. 도로명 또는 지번 주소를 확인해 주세요."
                            .to_string(),
                    ));
                }
                Err(e) => return Err(SearchError::Upstream(format!("기준 주소 조회 실패: {e}"))),
            },
            None => None,
        };

        let raw_institutions = self
            .fetch_institutions(sigungu_code)
            .map_err(|e| SearchError::Upstream(format!("기관 목록 조회 실패: {e}")))?;
        let extra_mob = self.fetch_next_mob(sigungu_code).unwrap_or_default();

        let mut merged = Vec::new();
        let mut seen_codes = HashSet::new();
        let mut seen_zero_names = HashSet::new();
        let mut push_unique = |inst: RawInstitution| {
            if inst.institution_code > 0 {
                if seen_codes.insert(inst.institution_code) {
                    merged.push(inst);
                }
            } else {
                let norm = inst.name.trim().to_string();
                if !norm.is_empty() && seen_zero_names.insert(norm) {
                    merged.push(inst);
                }
            }
        };
        for inst in raw_institutions {
            push_unique(inst);
        }
        for (inst, _, _) in aggregate_2027_mob(extra_mob) {
            push_unique(inst);
        }

        let points = if origin.is_some() {
            self.institution_points(merged.iter().filter_map(|i| i.address.as_deref()), |a| {
                self.geocode(a).ok().flatten()
            })
        } else {
            HashMap::new()
        };

        let cached_fields = {
            let memo = lock(&self.year_plans_memo);
            merged
                .iter()
                .filter(|i| i.institution_code > 0)
                .filter_map(|i| {
                    memo.get(&i.institution_code).map(|plans| {
                        let mut fields = Vec::new();
                        for plan in plans {
                            let name = plan.service_field_name.trim();
                            if !name.is_empty() && !fields.iter().any(|s| s == name) {
                                fields.push(name.to_owned());
                            }
                        }
                        (i.institution_code, fields)
                    })
                })
                .collect::<HashMap<_, _>>()
        };

        Ok(build_institution_catalog(
            sigungu_code,
            origin.as_ref(),
            merged,
            &points,
            &cached_fields,
        ))
    }

    pub fn fetch_transit(
        &self,
        ox: f64,
        oy: f64,
        dx: f64,
        dy: f64,
    ) -> (Option<TransitRoute>, Option<String>) {
        if !self.has_kakao_key() {
            return (None, Some(TRANSIT_REASON_KEY_MISSING.to_string()));
        }
        let url = format!("{KAKAO_TRANSIT_URL}?start_x={ox}&start_y={oy}&end_x={dx}&end_y={dy}");
        let body = match self.get_route_text(&url, true) {
            Ok(body) => body,
            Err(reason) => return (None, Some(reason.into())),
        };
        match parse_publictraffic_response(&body) {
            Ok((Some(route), None)) => (Some(route), None),
            Ok((None, reason)) => (None, reason),
            Ok((route, reason)) => (route, reason),
            Err(_) => (None, Some(TRANSIT_REASON_UPSTREAM_ERROR.to_string())),
        }
    }

    pub fn search(
        &self,
        address: &str,
        sigungu_code: u32,
        limit: usize,
        filters: &[ProfileFilter],
        only_2027: bool,
    ) -> Result<SearchResponse, SearchError> {
        self.search_with_opts(
            address,
            sigungu_code,
            limit,
            filters,
            only_2027,
            &SearchOpts::default(),
        )
    }

    pub fn search_with_opts(
        &self,
        address: &str,
        sigungu_code: u32,
        limit: usize,
        filters: &[ProfileFilter],
        only_2027: bool,
        opts: &SearchOpts,
    ) -> Result<SearchResponse, SearchError> {
        let address = validate_address(address).map_err(SearchError::BadRequest)?;
        let origin = match self.geocode_origin(address) {
            Ok(Some(pt)) => pt,
            Ok(None) => {
                return Err(SearchError::BadRequest(
                    "기준 주소를 찾을 수 없습니다. 도로명 또는 지번 주소를 확인해 주세요."
                        .to_string(),
                ));
            }
            Err(e) => return Err(SearchError::Upstream(format!("기준 주소 조회 실패: {e}"))),
        };

        let quota_2027_known;
        let grouped = if only_2027 {
            let raw_slots = self
                .fetch_next_mob(sigungu_code)
                .map_err(|e| SearchError::Upstream(format!("2027 티오 목록 조회 실패: {e}")))?;
            quota_2027_known = true;
            aggregate_2027_mob(raw_slots)
        } else {
            let raw_institutions = self
                .fetch_institutions(sigungu_code)
                .map_err(|e| SearchError::Upstream(format!("기관 목록 조회 실패: {e}")))?;
            let raw_slots = self.fetch_next_mob(sigungu_code);
            quota_2027_known = raw_slots.is_ok();
            let mob_map: HashMap<_, _> = aggregate_2027_mob(raw_slots.unwrap_or_default())
                .into_iter()
                .filter(|(inst, _, _)| inst.institution_code != 0)
                .map(|(inst, quota, slots)| (inst.institution_code, (quota, slots)))
                .collect();
            raw_institutions
                .into_iter()
                .map(|inst| {
                    let (quota, slots) = mob_map
                        .get(&inst.institution_code)
                        .cloned()
                        .unwrap_or_default();
                    (inst, quota, slots)
                })
                .collect()
        };
        let total = grouped.len();

        let mut eligible = Vec::new();
        for (inst, _, mut slots) in grouped {
            if filters.iter().any(|&f| is_restricted_by(&inst, f)) {
                continue;
            }
            let months = opts.filter_slots(&mut slots);
            if only_2027 && slots.is_empty() && months == [0; 12] {
                continue;
            }
            eligible.push((inst, slots, months));
        }
        // A selected field affects every month's histogram, including months outside the result list.
        let mut fields = if opts.service_field.is_some() {
            self.fetch_service_fields_for_codes(
                &eligible
                    .iter()
                    .map(|(i, ..)| i.institution_code)
                    .collect::<Vec<_>>(),
            )
        } else {
            HashMap::new()
        };
        let mut month_summary_2027 = [0u32; 12];
        let has_slot_filter =
            opts.month.is_some() || opts.start_date.is_some() || opts.budae != BudaeFilter::All;
        let require_2027_quota = only_2027 || has_slot_filter;
        let eligible: Vec<_> = eligible
            .into_iter()
            .filter_map(|(inst, slots, months)| {
                if opts.service_field.as_ref().is_some_and(|field| {
                    !fields
                        .get(&inst.institution_code)
                        .is_some_and(|v| v.contains(field))
                }) {
                    return None;
                }
                for (total, count) in month_summary_2027.iter_mut().zip(months) {
                    *total = total.saturating_add(count);
                }
                let quota = slots.iter().map(|s| s.vacancy).fold(0, u32::saturating_add);
                (!require_2027_quota || quota > 0).then_some((inst, quota, slots))
            })
            .collect();
        let filtered_out = total - eligible.len();
        let points = self.institution_points(
            eligible.iter().filter_map(|(i, ..)| i.address.as_deref()),
            |a| self.geocode(a).ok().flatten(),
        );
        let mut candidates: Vec<(RawInstitution, u32, Vec<MobSlot2027>, GeocodedPoint, i64)> =
            Vec::new();
        let mut unlocated_items = Vec::new();

        for (inst, quota_2027, slots_2027) in eligible {
            let raw_addr = inst.address.as_deref().unwrap_or("").trim();
            let geo_addr = clean_geocode_address(raw_addr);
            let point = points.get(geo_addr).cloned().flatten();
            if let Some(pt) = point {
                let dist = haversine_m(origin.y, origin.x, pt.y, pt.x).round() as i64;
                candidates.push((inst, quota_2027, slots_2027, pt, dist));
            } else {
                unlocated_items.push(UnlocatedItem {
                    restrictions: extract_restrictions(&inst),
                    workplace_note: workplace_note(raw_addr).map(str::to_owned),
                    institution_code: inst.institution_code,
                    name: inst.name,
                    r#type: inst.inst_type,
                    address: inst.address.unwrap_or_default(),
                    phone: inst.phone_number,
                    quota_2027,
                    slots_2027,
                    service_fields: vec![],
                });
            }
        }

        candidates.sort_by_key(|(i, _, _, _, dist)| (*dist, i.institution_code));
        let mut field_codes: Vec<_> = candidates
            .iter()
            .filter(|(_, quota, ..)| *quota > 0)
            .map(|(i, ..)| i.institution_code)
            .collect();
        candidates.truncate(limit);

        let skipped = unlocated_items.len();
        unlocated_items.sort_by_key(|i| (i.quota_2027 == 0, i.institution_code));
        unlocated_items.truncate(50);
        if opts.service_field.is_none() {
            field_codes.extend(
                candidates
                    .iter()
                    .map(|(i, ..)| i.institution_code)
                    .chain(unlocated_items.iter().map(|i| i.institution_code)),
            );
            fields = self.fetch_service_fields_for_codes(&field_codes);
        }
        let available_service_fields = all_fields(&fields);
        for item in &mut unlocated_items {
            item.service_fields = fields
                .get(&item.institution_code)
                .cloned()
                .unwrap_or_default();
        }
        let dests: Vec<[f64; 2]> = candidates
            .iter()
            .map(|(_, _, _, pt, _)| [pt.x, pt.y])
            .collect();
        let car_routes = self.warm_car_routes([origin.x, origin.y], &dests);
        let transit_routes = self.warm_transit_routes([origin.x, origin.y], &dests);
        let items = candidates
            .into_iter()
            .map(|(inst, quota_2027, slots_2027, pt, distance_m)| {
                let car_key = QuantizedRouteKey::new([origin.x, origin.y, pt.x, pt.y], false);
                let transit_key = QuantizedRouteKey::new([origin.x, origin.y, pt.x, pt.y], true);
                let (car, car_reason) = route_result(
                    car_routes
                        .get(&car_key)
                        .cloned()
                        .unwrap_or_else(|| self.fetch_car_cached(origin.x, origin.y, pt.x, pt.y)),
                );
                let (transit, transit_reason) = transit_routes
                    .get(&transit_key)
                    .cloned()
                    .unwrap_or_else(|| self.fetch_transit_cached(origin.x, origin.y, pt.x, pt.y));
                let restrictions = extract_restrictions(&inst);
                let address = inst.address.unwrap_or_default();
                SearchItem {
                    x: pt.x,
                    y: pt.y,
                    is_hq_address: workplace_note(&address).is_some(),
                    service_fields: fields
                        .get(&inst.institution_code)
                        .cloned()
                        .unwrap_or_default(),
                    institution_code: inst.institution_code,
                    name: inst.name,
                    r#type: inst.inst_type,
                    workplace_note: workplace_note(&address).map(str::to_owned),
                    address,
                    phone: inst.phone_number.filter(|p| !p.trim().is_empty()),
                    distance_m,
                    car,
                    car_reason,
                    transit,
                    transit_reason,
                    restrictions,
                    quota_2027,
                    slots_2027,
                }
            })
            .collect();

        Ok(SearchResponse {
            month_summary_2027,
            available_service_fields,
            unlocated_items,
            origin,
            items,
            skipped,
            filtered_out,
            total,
            only_2027,
            quota_2027_known,
        })
    }
}

pub(crate) fn all_fields(fields: &HashMap<u64, Vec<String>>) -> Vec<String> {
    let mut names: Vec<_> = fields.values().flatten().cloned().collect();
    names.sort();
    names.dedup();
    names
}

pub fn workplace_note(raw: &str) -> Option<&str> {
    let note = raw.split_once('*')?.1.trim();
    (!note.is_empty()).then_some(note)
}

pub fn clean_geocode_address(raw: &str) -> &str {
    raw.split('*')
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches(',')
        .trim()
}

#[derive(Hash, PartialEq, Eq)]
enum InstGroupKey {
    Code(u64),
    Fallback(String, Option<String>),
}

pub fn aggregate_2027_mob(
    slots: Vec<RawNextMobSlot>,
) -> Vec<(RawInstitution, u32, Vec<MobSlot2027>)> {
    let mut index_by_key: HashMap<InstGroupKey, usize> = HashMap::new();
    let mut grouped: Vec<(RawInstitution, u32, Vec<MobSlot2027>)> = Vec::new();

    for slot in slots {
        let start_date = slot.start_date.trim().to_string();
        if !start_date.starts_with("2027") || slot.vacancy == 0 {
            continue;
        }
        let Some(inst) = slot.institution else {
            continue;
        };

        let key = if inst.institution_code != 0 {
            InstGroupKey::Code(inst.institution_code)
        } else {
            InstGroupKey::Fallback(inst.name.clone(), inst.address.clone())
        };

        let budae = slot
            .budae
            .map(|b| b.trim().to_string())
            .filter(|b| !b.is_empty());
        let mob_slot = MobSlot2027 {
            start_date,
            vacancy: slot.vacancy,
            budae,
        };

        if let Some(&idx) = index_by_key.get(&key) {
            grouped[idx].1 = grouped[idx].1.saturating_add(slot.vacancy);
            grouped[idx].2.push(mob_slot);
        } else {
            let idx = grouped.len();
            index_by_key.insert(key, idx);
            grouped.push((inst, slot.vacancy, vec![mob_slot]));
        }
    }

    for (_, _, inst_slots) in &mut grouped {
        inst_slots.sort_by(|a, b| a.start_date.cmp(&b.start_date));
    }

    grouped
}

const STATUTORY_CRIMINAL_ORGANS: [&str; 5] = [
    "법원",
    "국회",
    "헌법재판소",
    "선거관리위원회",
    "국가인권위원회",
];

fn has_disease(inst: &RawInstitution, ids: &[u32], keyword: &str) -> bool {
    inst.restrict_diseases.iter().any(|d| ids.contains(&d.id))
        || inst
            .restrict_diseases_text
            .as_deref()
            .is_some_and(|t| t.contains(keyword))
}

fn is_statutory_criminal_organ(inst: &RawInstitution) -> bool {
    if inst.inst_type != "국가기관" {
        return false;
    }
    let name_matches = STATUTORY_CRIMINAL_ORGANS
        .iter()
        .any(|kw| inst.name.contains(kw));
    let main_matches = inst
        .main_institution_name
        .as_deref()
        .is_some_and(|m| STATUTORY_CRIMINAL_ORGANS.iter().any(|kw| m.contains(kw)));
    name_matches || main_matches
}

fn is_criminal_restricted(inst: &RawInstitution) -> bool {
    inst.sexual_offense_restricted_yn
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("Y"))
        || inst.inst_type == "사회복지시설"
        || is_statutory_criminal_organ(inst)
}

pub fn is_restricted_by(inst: &RawInstitution, filter: ProfileFilter) -> bool {
    match filter {
        ProfileFilter::Mental => has_disease(inst, &[22], "정신과질환"),
        ProfileFilter::Spine => has_disease(inst, &[25], "척추질환"),
        ProfileFilter::Criminal => is_criminal_restricted(inst),
        ProfileFilter::Asthma => has_disease(inst, &[27, 30], "기관지천식"),
        ProfileFilter::Atopy => has_disease(inst, &[26], "아토피피부염"),
        ProfileFilter::Seizure => has_disease(inst, &[23], "경련성"),
        ProfileFilter::Tattoo => has_disease(inst, &[24], "문신자해"),
        ProfileFilter::NoWelfare => inst.inst_type == "사회복지시설",
    }
}

fn push_unique_label(out: &mut Vec<String>, label: &str) {
    let trimmed = label.trim();
    if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
        out.push(trimmed.to_string());
    }
}

pub fn extract_restrictions(inst: &RawInstitution) -> Vec<String> {
    let mut labels = Vec::new();
    let text = inst.restrict_diseases_text.as_deref().unwrap_or("").trim();
    if !text.is_empty() {
        for part in text.split('/') {
            push_unique_label(&mut labels, part);
        }
    } else {
        for d in &inst.restrict_diseases {
            push_unique_label(&mut labels, &d.name);
        }
    }
    if inst
        .sexual_offense_restricted_yn
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("Y"))
    {
        push_unique_label(&mut labels, "성범죄 제한");
    } else if is_criminal_restricted(inst) {
        push_unique_label(&mut labels, "수형·범죄경력 제한");
    }
    labels
}

#[derive(Debug)]
pub enum SearchError {
    BadRequest(String),
    Upstream(String),
}

fn sido_prefixes(token: &str) -> Option<&'static [&'static str]> {
    Some(match token {
        "서울특별시" | "서울시" | "서울" => &["서울"],
        "부산광역시" | "부산시" | "부산" => &["부산"],
        "대구광역시" | "대구시" | "대구" => &["대구"],
        "인천광역시" | "인천시" | "인천" => &["인천"],
        "대전광역시" | "대전시" | "대전" => &["대전"],
        "울산광역시" | "울산시" | "울산" => &["울산"],
        "세종특별자치시" | "세종시" | "세종" => &["세종"],
        "경기도" | "경기" => &["경기"],
        "강원특별자치도" | "강원도" | "강원" => &["강원"],
        "충청북도" | "충북" => &["충북", "충청북"],
        "충청남도" | "충남" => &["충남", "충청남"],
        "전북특별자치도" | "전라북도" | "전북" => &["전북", "전라북"],
        "경상북도" | "경북" => &["경북", "경상북"],
        "경상남도" | "경남" => &["경남", "경상남"],
        "제주특별자치도" | "제주도" | "제주" => &["제주"],
        "전남광주통합특별시" | "광주광역시" | "전라남도" | "전남" | "광주" => {
            &["전남", "광주", "전라남"]
        }
        _ => return None,
    })
}

fn early_address_tokens(query: &str) -> impl Iterator<Item = &str> {
    query
        .split_whitespace()
        .map(|t| t.trim_matches(['(', ')', ',', '.', '[', ']']))
        .filter(|t| !t.is_empty() && *t != "대한민국")
        .take(3)
}

fn is_gwangju_metro_alias(tokens: &[&str], idx: usize) -> bool {
    idx == 0
        && tokens[idx] == "광주시"
        && tokens[1..]
            .iter()
            .any(|t| t.chars().count() >= 2 && t.ends_with('구'))
}

fn resolve_sido_prefixes(tokens: &[&str]) -> Option<&'static [&'static str]> {
    tokens.iter().enumerate().find_map(|(idx, &t)| {
        if is_gwangju_metro_alias(tokens, idx) {
            sido_prefixes("광주광역시")
        } else {
            sido_prefixes(t)
        }
    })
}

fn address_has_token(name: &str, token: &str) -> bool {
    name.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ',' | '[' | ']'))
        .any(|part| !part.is_empty() && part == token)
}

pub fn extract_sigungu_token(query: &str) -> Option<String> {
    let tokens: Vec<&str> = early_address_tokens(query).collect();
    let is_sido = |idx: usize, t: &str| {
        t.ends_with("특별시")
            || t.ends_with("광역시")
            || t.ends_with("특별자치시")
            || t.ends_with("특별자치도")
            || t.ends_with('도')
            || sido_prefixes(t).is_some()
            || is_gwangju_metro_alias(&tokens, idx)
    };

    for (idx, &t) in tokens.iter().enumerate() {
        if is_sido(idx, t) {
            continue;
        }
        if t.chars().count() >= 2 && (t.ends_with('구') || t.ends_with('군')) {
            return Some(t.to_owned());
        }
    }
    for (idx, &t) in tokens.iter().enumerate() {
        if is_sido(idx, t) {
            continue;
        }
        if t.chars().count() >= 2 && t.ends_with('시') {
            return Some(t.to_owned());
        }
    }
    None
}

pub fn parse_kakao_address_response(
    json_str: &str,
    query: &str,
) -> Result<Option<GeocodedPoint>, String> {
    let parsed: KakaoAddressResponse =
        serde_json::from_str(json_str).map_err(|e| format!("address.json parse error: {e}"))?;
    if parsed.documents.is_empty() {
        return Ok(None);
    }

    let tokens: Vec<&str> = early_address_tokens(query).collect();
    let required_token = extract_sigungu_token(query);
    let required_sido = resolve_sido_prefixes(&tokens);

    for doc in &parsed.documents {
        let names = [
            doc.address.as_ref().and_then(|a| a.address_name.as_deref()),
            doc.address_name.as_deref(),
            doc.road_address
                .as_ref()
                .and_then(|r| r.address_name.as_deref()),
        ];
        let mut names = names.into_iter().flatten().filter(|name| !name.is_empty());
        if let Some(token) = &required_token {
            if !names.clone().any(|name| address_has_token(name, token)) {
                continue;
            }
        }
        if let Some(prefixes) = required_sido {
            if !names
                .clone()
                .any(|name| prefixes.iter().any(|p| name.trim_start().starts_with(p)))
            {
                continue;
            }
        }

        let (Ok(x), Ok(y)) = (doc.x.parse::<f64>(), doc.y.parse::<f64>()) else {
            continue;
        };
        if !x.is_finite()
            || !y.is_finite()
            || !(120.0..=135.0).contains(&x)
            || !(30.0..=45.0).contains(&y)
        {
            continue;
        }
        return Ok(Some(GeocodedPoint {
            x,
            y,
            address: names.next().unwrap_or(query.trim()).to_owned(),
        }));
    }

    Ok(None)
}

pub(crate) fn car_result_failed(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        _ => {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
                != Some(0.0)
        }
    }
}

fn build_institution_catalog(
    sigungu_code: u32,
    origin: Option<&GeocodedPoint>,
    raw: Vec<RawInstitution>,
    points: &HashMap<String, Option<GeocodedPoint>>,
    cached_fields: &HashMap<u64, Vec<String>>,
) -> InstitutionCatalogResponse {
    let mut items: Vec<InstitutionCatalogItem> = raw
        .into_iter()
        .map(|inst| {
            let raw_addr = inst.address.as_deref().unwrap_or("").trim();
            let geo_addr = clean_geocode_address(raw_addr);
            let distance_m = origin.and_then(|o| {
                points
                    .get(geo_addr)
                    .and_then(|p| p.as_ref())
                    .map(|pt| haversine_m(o.y, o.x, pt.y, pt.x).round() as i64)
            });
            InstitutionCatalogItem {
                restrictions: extract_restrictions(&inst),
                workplace_note: workplace_note(raw_addr).map(str::to_owned),
                is_hq_address: workplace_note(raw_addr).is_some(),
                service_fields: cached_fields
                    .get(&inst.institution_code)
                    .cloned()
                    .unwrap_or_default(),
                institution_code: inst.institution_code,
                name: inst.name,
                r#type: inst.inst_type,
                address: inst.address.unwrap_or_default(),
                distance_m,
            }
        })
        .collect();
    if origin.is_some() {
        items.sort_by(|a, b| {
            a.distance_m
                .is_none()
                .cmp(&b.distance_m.is_none())
                .then_with(|| {
                    a.distance_m
                        .unwrap_or(i64::MAX)
                        .cmp(&b.distance_m.unwrap_or(i64::MAX))
                })
                .then((a.institution_code == 0).cmp(&(b.institution_code == 0)))
                .then(a.institution_code.cmp(&b.institution_code))
                .then_with(|| a.name.cmp(&b.name))
        });
    } else {
        items.sort_by(|a, b| {
            (a.institution_code == 0)
                .cmp(&(b.institution_code == 0))
                .then(a.institution_code.cmp(&b.institution_code))
                .then_with(|| a.name.cmp(&b.name))
        });
    }
    let total = items.len();
    InstitutionCatalogResponse {
        sigungu_code,
        total,
        items,
    }
}

pub fn parse_car_response(json_str: &str) -> Result<Option<CarRoute>, String> {
    let parsed: CarDirectionsResponse =
        serde_json::from_str(json_str).map_err(|e| format!("car parse error: {e}"))?;
    let Some(route) = parsed.routes.first() else {
        return Ok(None);
    };
    if route.result_code.as_ref().is_some_and(car_result_failed) {
        return Ok(None);
    }
    let Some(summary) = &route.summary else {
        return Ok(None);
    };
    if !summary.duration.is_finite()
        || summary.duration < 0.0
        || !summary.distance.is_finite()
        || summary.distance < 0.0
    {
        return Ok(None);
    }
    Ok(Some(CarRoute {
        minutes: round_1dp(summary.duration / 60.0),
        km: round_2dp(summary.distance / 1000.0),
    }))
}

pub fn parse_publictraffic_response(
    json_str: &str,
) -> Result<(Option<TransitRoute>, Option<String>), String> {
    let parsed: PublicTrafficResponse =
        serde_json::from_str(json_str).map_err(|e| format!("publictraffic parse error: {e}"))?;
    if parsed.status != "OK" && parsed.status != "NO_RESULTS" {
        return Ok((None, Some(TRANSIT_REASON_UPSTREAM_ERROR.to_string())));
    }
    if parsed.status == "NO_RESULTS" || parsed.routes.is_empty() {
        return Ok((None, Some(TRANSIT_REASON_NO_ROUTE.to_string())));
    }

    let best = parsed
        .routes
        .iter()
        .filter_map(|r| r.properties.as_ref())
        .filter_map(|p| {
            let secs = p.total_time?;
            if !secs.is_finite() || secs < 0.0 {
                return None;
            }
            Some((secs, p))
        })
        .min_by(|(a, _), (b, _)| a.total_cmp(b));

    let Some((best_secs, props)) = best else {
        return Ok((None, Some(TRANSIT_REASON_UPSTREAM_ERROR.to_string())));
    };

    let fare = props
        .fare
        .as_ref()
        .and_then(|f| f.value.or(f.min))
        .unwrap_or(0)
        .max(0);

    Ok((
        Some(TransitRoute {
            minutes: round_1dp(best_secs / 60.0),
            fare,
            transfers: props.transfers.max(0),
            mode: props.route_type.clone(),
        }),
        None,
    ))
}

pub fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const EARTH_RADIUS_M: f64 = 6_371_000.0;
    let d_lat = (lat2 - lat1).to_radians();
    let d_lon = (lon2 - lon1).to_radians();
    let a = (d_lat / 2.0).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (d_lon / 2.0).sin().powi(2);
    let c = 2.0 * a.sqrt().atan2((1.0 - a).sqrt());
    EARTH_RADIUS_M * c
}

pub(crate) fn round_1dp(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

pub(crate) fn round_2dp(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn welfare_criminal_filter_and_badge_agree_for_n() {
        let inst: RawInstitution =
            serde_json::from_str(r#"{"type":"사회복지시설","sexualOffenseRestrictedYn":"N"}"#)
                .unwrap();
        assert!(is_restricted_by(&inst, ProfileFilter::Criminal));
        assert_eq!(extract_restrictions(&inst), ["수형·범죄경력 제한"]);
    }

    #[test]
    fn geocoding_checks_sido_for_homonymous_districts_and_merged_regions() {
        for (query, returned, accepted) in [
            ("부산광역시 중구 중앙대로 1", "서울 중구 중앙대로 1", false),
            ("부산시 강서구 중앙로 1", "서울 강서구 부산로 1", false),
            (
                "대한민국 부산시 중구 중앙대로 1",
                "부산 중구 중앙대로 1",
                true,
            ),
            (
                "전남광주통합특별시 강진군 중앙로 1",
                "전남 강진군 중앙로 1",
                true,
            ),
            (
                "전남광주통합특별시 강진군 중앙로 1",
                "전남광주통합특별시 강진군 중앙로 1",
                true,
            ),
        ] {
            let body = serde_json::json!({"documents":[{
                "x":"127", "y":"37", "road_address":{"address_name":returned}
            }]});
            assert_eq!(
                parse_kakao_address_response(&body.to_string(), query)
                    .unwrap()
                    .is_some(),
                accepted,
                "{query} -> {returned}"
            );
        }
    }

    #[test]
    fn geocoding_skips_invalid_coordinates_and_keeps_searching() {
        let invalid: Vec<_> = [
            ("119", "37"),
            ("136", "37"),
            ("127", "29"),
            ("127", "46"),
            ("NaN", "37"),
            ("127", "NaN"),
            ("inf", "37"),
        ]
        .into_iter()
        .map(|(x, y)| serde_json::json!({"x": x, "y": y}))
        .collect();
        let mut fixture = serde_json::json!({"documents":invalid});
        assert!(
            parse_kakao_address_response(&fixture.to_string(), "중앙로 1")
                .unwrap()
                .is_none()
        );
        fixture["documents"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"x":"120", "y":"45"}));
        let hit = parse_kakao_address_response(&fixture.to_string(), "중앙로 1")
            .unwrap()
            .unwrap();
        assert_eq!((hit.x, hit.y), (120.0, 45.0));
    }

    #[test]
    fn workplace_note_preserves_only_nonempty_annotation() {
        assert_eq!(
            workplace_note("중앙로 1 * 근무지: 소재지 내 초,중학교 등 "),
            Some("근무지: 소재지 내 초,중학교 등")
        );
        assert_eq!(workplace_note("중앙로 1 *  "), None);
        assert_eq!(workplace_note("중앙로 1"), None);
    }

    #[test]
    fn batch_geocoding_only_requests_distinct_nonempty_cache_misses() {
        let backend = Backend::new(KakaoKey::from_option(None));
        lock(&backend.geocode_memo).insert("no result".into(), (Instant::now(), None));
        assert!(backend.geocode("no result").unwrap().is_none());
        let count = std::sync::atomic::AtomicUsize::new(0);
        let points = backend.institution_points(
            ["", "no result", "first", "first, * note", "second", "first"].into_iter(),
            |a| {
                assert!(["first", "second"].contains(&a));
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                None
            },
        );
        assert_eq!(points.len(), 3);
        assert_eq!(count.into_inner(), 2);
    }

    #[test]
    fn calendar_keeps_other_months_and_filters_individual_slots() {
        let mut slots = [
            (1, None, 1),
            (2, Some("육군훈련소"), 2),
            (2, None, 3),
            (3, None, 4),
        ]
        .map(|(month, budae, vacancy)| MobSlot2027 {
            start_date: format!("2027-{month:02}-01"),
            budae: budae.map(str::to_owned),
            vacancy,
        })
        .to_vec();
        let opts = SearchOpts {
            month: Some(2),
            start_date: Some("2027-02-01".into()),
            budae: BudaeFilter::Unspecified,
            ..Default::default()
        };
        assert_eq!(opts.filter_slots(&mut slots)[..3], [1, 3, 4]);
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].vacancy, 3);
    }

    #[test]
    fn cache_ttls_bounds_and_transient_routes() {
        let backend = Backend::new(KakaoKey::from_option(None));
        let old = Instant::now() - Duration::from_secs(901);
        lock(&backend.geocode_memo).insert("expired".into(), (old, None));
        assert!(backend.cached_geocode("expired").is_none());
        let key = QuantizedRouteKey::new([127., 37., 127.1, 37.1], true);
        lock(&backend.route_memo).insert(key, (old, CachedRouteEntry::Transit(None)));
        assert!(backend.cached_route(key).is_none());
        insert_timed(
            &mut lock(&backend.route_memo),
            key,
            CachedRouteEntry::Transit(None),
            1,
        );
        assert_eq!(
            backend
                .fetch_transit_cached(127.00001, 37., 127.1, 37.1)
                .1
                .as_deref(),
            Some(TRANSIT_REASON_NO_ROUTE)
        );
        let mut memo = HashMap::from([(1, (old, 1))]);
        insert_timed(&mut memo, 2, 2, 1);
        assert_eq!(memo.len(), 1);
        assert!(!memo.contains_key(&1));
        assert_eq!(
            parse_publictraffic_response(r#"{"status":"ERROR"}"#)
                .unwrap()
                .1
                .as_deref(),
            Some(TRANSIT_REASON_UPSTREAM_ERROR)
        );

        let car_key = QuantizedRouteKey::new([127., 37., 127.1, 37.1], false);
        lock(&backend.route_memo).insert(car_key, (old, CachedRouteEntry::Car(None)));
        assert!(backend.cached_route(car_key).is_none());
        insert_timed(
            &mut lock(&backend.route_memo),
            car_key,
            CachedRouteEntry::Car(None),
            16,
        );
        assert_eq!(
            backend
                .fetch_car_cached(127.00001, 37., 127.1, 37.1)
                .unwrap(),
            None
        );

        let hit_key = QuantizedRouteKey::new([127., 37., 127.2, 37.2], false);
        insert_timed(
            &mut lock(&backend.route_memo),
            hit_key,
            CachedRouteEntry::Car(Some(CarRoute {
                minutes: 12.0,
                km: 4.5,
            })),
            16,
        );
        let warmed = backend.warm_car_routes(
            [127.0, 37.0],
            &[[127.1, 37.1], [127.2, 37.2], [127.20001, 37.20001]],
        );
        assert_eq!(warmed.len(), 2);
        assert_eq!(warmed[&car_key], Ok(None));
        assert_eq!(
            warmed[&hit_key],
            Ok(Some(CarRoute {
                minutes: 12.0,
                km: 4.5
            }))
        );
        let warmed_transit = backend.warm_transit_routes([127.0, 37.0], &[[127.2, 37.2]]);
        assert_eq!(
            warmed_transit[&QuantizedRouteKey::new([127.0, 37.0, 127.2, 37.2], true)]
                .1
                .as_deref(),
            Some(TRANSIT_REASON_KEY_MISSING)
        );
    }

    #[test]
    fn concurrent_workers_share_and_recover_memos() {
        let backend = Backend::new(KakaoKey::from_option(None));
        thread::scope(|s| {
            assert!(s
                .spawn(|| {
                    let _geo = lock(&backend.geocode_memo);
                    let mut districts = lock(&backend.sigungus_memo);
                    *districts = Some(SigungusResponse {
                        regions: vec!["서울".into()],
                        items: vec![],
                    });
                    panic!("poison both locks");
                })
                .join()
                .is_err());
        });
        let names: Vec<_> = (0..19).map(|i| i.to_string()).collect();
        let resolved = parallel_map(names.clone(), |name| {
            let point = GeocodedPoint {
                x: 127.0,
                y: 37.0,
                address: name.clone(),
            };
            lock(&backend.geocode_memo).insert(name.clone(), (Instant::now(), Some(point)));
            assert_eq!(backend.fetch_sigungus().unwrap().regions, ["서울"]);
            backend.geocode(&name).unwrap().unwrap().address
        });
        assert_eq!(resolved, names);
        assert_eq!(lock(&backend.geocode_memo).len(), names.len());
    }

    #[test]
    fn transit_ignores_invalid_times_and_preserves_bus_mode_at_zero_minutes() {
        let fixture = r#"{"status":"OK","routes":[{},{"properties":{"totalTime":-1}},
            {"properties":{"totalTime":0,"type":"BUS","fare":{"min":1200}}}]}"#;
        let (route, reason) = parse_publictraffic_response(fixture).unwrap();
        assert_eq!(reason, None);
        assert_eq!(
            route.unwrap(),
            TransitRoute {
                minutes: 0.0,
                transfers: 0,
                fare: 1200,
                mode: "BUS".into(),
            }
        );

        let negative = r#"{"status":"OK","routes":[{"properties":{"totalTime":600,"type":"SUBWAY","transfers":-3,"fare":{"value":-500}}}]}"#;
        let (route, reason) = parse_publictraffic_response(negative).unwrap();
        assert_eq!(reason, None);
        assert_eq!(
            route.unwrap(),
            TransitRoute {
                minutes: 10.0,
                transfers: 0,
                fare: 0,
                mode: "SUBWAY".into(),
            }
        );
    }

    #[test]
    fn address_json_hit() {
        let fixture = r#"{
            "documents": [{
                "address": {
                    "address_name": "서울 강남구 역삼동 736",
                    "region_2depth_name": "강남구"
                },
                "address_name": "서울 강남구 역삼동 736",
                "x": "127.034268931835",
                "y": "37.4996427947993"
            }],
            "meta": {"total_count": 1}
        }"#;

        let pt = parse_kakao_address_response(fixture, "서울특별시 강남구 역삼동 736")
            .expect("valid json")
            .expect("should hit");
        assert!((pt.x - 127.034268931835).abs() < 1e-9);
        assert!((pt.y - 37.4996427947993).abs() < 1e-9);
        assert_eq!(pt.address, "서울 강남구 역삼동 736");
    }

    #[test]
    fn address_json_miss_empty_and_sigungu_mismatch() {
        let empty_fixture = r#"{"documents":[],"meta":{"total_count":0}}"#;
        let res = parse_kakao_address_response(empty_fixture, "서울특별시 강남구 없는길 999")
            .expect("valid json");
        assert!(res.is_none());

        let mismatch_fixture = r#"{
            "documents": [{
                "address": {"address_name": "경기 수원시 영통구 영통동 100"},
                "address_name": "경기 수원시 영통구 영통동 100",
                "x": "127.073",
                "y": "37.251"
            }]
        }"#;
        let res = parse_kakao_address_response(mismatch_fixture, "서울특별시 강남구 영통동 100")
            .expect("valid json");
        assert!(
            res.is_none(),
            "document losing the query's 시군구 token must be rejected"
        );
    }

    #[test]
    fn routing_errors_separate_auth_quota_and_retryable_failures() {
        use ureq::Error::StatusCode;
        assert_eq!(
            (
                route_error_reason(&StatusCode(403)),
                is_retryable_ureq_error(&StatusCode(403))
            ),
            ("auth_error", false)
        );
        assert_eq!(
            (
                route_error_reason(&StatusCode(429)),
                is_retryable_ureq_error(&StatusCode(429))
            ),
            ("rate_limited", false)
        );
        assert_eq!(
            (
                route_error_reason(&StatusCode(404)),
                is_retryable_ureq_error(&StatusCode(404))
            ),
            (TRANSIT_REASON_UPSTREAM_ERROR, false)
        );
        assert_eq!(
            (
                route_error_reason(&StatusCode(503)),
                is_retryable_ureq_error(&StatusCode(503))
            ),
            (TRANSIT_REASON_UPSTREAM_ERROR, true)
        );
        assert_eq!(
            route_result::<u32>(Ok(None)).1,
            Some(TRANSIT_REASON_NO_ROUTE)
        );
    }

    #[test]
    fn car_summary_parse() {
        let fixture = r#"{
            "trans_id": "test",
            "routes": [{
                "result_code": 0,
                "result_msg": "길찾기 성공",
                "summary": {
                    "distance": 3192,
                    "duration": 681
                }
            }]
        }"#;

        let car = parse_car_response(fixture)
            .expect("valid json")
            .expect("should parse car route");
        assert_eq!(
            car,
            CarRoute {
                minutes: 11.4,
                km: 3.19
            }
        );

        let no_route =
            r#"{"routes": [{"result_code": 104, "result_msg": "출발지와 도착지가 5m 이내"}]}"#;
        assert!(parse_car_response(no_route).expect("valid json").is_none());

        for bad in [
            r#"{"routes":[{"result_code":0,"summary":{"distance":-100,"duration":60}}]}"#,
            r#"{"routes":[{"result_code":0,"summary":{"distance":100,"duration":-60}}]}"#,
        ] {
            assert!(parse_car_response(bad).expect("valid json").is_none());
        }
    }

    #[test]
    fn publictraffic_ok_picks_fastest_of_15() {
        let mut routes = Vec::new();
        let times = [
            3120, 2940, 3450, 2870, 3600, 2520, 2700, 1980, 2100, 2400, 2250, 1845, 2610, 3000,
            2310,
        ];
        assert_eq!(times.len(), 15);
        for (idx, &secs) in times.iter().enumerate() {
            let mode = match idx % 3 {
                0 => "BUS",
                1 => "SUBWAY",
                _ => "BUS_AND_SUBWAY",
            };
            let fare = if idx == 11 {
                r#"{"value": 1650}"#.to_string()
            } else {
                format!(r#"{{"min": {}, "max": {}}}"#, 1500, 2500)
            };
            routes.push(format!(
                r#"{{"properties":{{"type":"{mode}","totalDistance":20822,"totalTime":{secs},"transfers":{},"fare":{fare}}},"steps":[]}}"#,
                idx % 3
            ));
        }
        let fixture = format!(
            r#"{{"status":"OK","properties":{{"total":15,"bus":8,"subway":3,"busAndSubway":4}},"routes":[{}]}}"#,
            routes.join(",")
        );

        let (route, reason) = parse_publictraffic_response(&fixture).expect("valid json");
        assert!(reason.is_none());
        let route = route.expect("fastest route");
        // idx 11 has totalTime = 1845s -> 30.75 min -> rounded to 1 decimal = 30.8
        assert_eq!(route.minutes, 30.8);
        assert_eq!(route.fare, 1650);
        assert_eq!(route.transfers, 2);
        assert_eq!(route.mode, "BUS_AND_SUBWAY");

        // Also check the exact spec sample: 2870s -> 47.8 min
        let spec_fixture = r#"{
            "status":"OK",
            "properties":{"total":1,"bus":0,"subway":1,"busAndSubway":0},
            "routes":[{"properties":{"type":"SUBWAY","totalDistance":20822,"totalTime":2870,"transfers":0,"fare":{"value":1650}},"steps":[]}]
        }"#;
        let (spec_route, spec_reason) =
            parse_publictraffic_response(spec_fixture).expect("valid json");
        assert!(spec_reason.is_none());
        assert_eq!(
            spec_route.expect("spec route"),
            TransitRoute {
                minutes: 47.8,
                fare: 1650,
                transfers: 0,
                mode: "SUBWAY".to_string()
            }
        );
    }

    #[test]
    fn publictraffic_no_results() {
        let fixture = r#"{"status":"NO_RESULTS","routes":[]}"#;
        let (route, reason) = parse_publictraffic_response(fixture).expect("valid json");
        assert!(route.is_none());
        assert_eq!(reason.as_deref(), Some(TRANSIT_REASON_NO_ROUTE));

        let empty_ok = r#"{"status":"OK","routes":[]}"#;
        let (route2, reason2) = parse_publictraffic_response(empty_ok).expect("valid json");
        assert!(route2.is_none());
        assert_eq!(reason2.as_deref(), Some(TRANSIT_REASON_NO_ROUTE));
    }

    #[test]
    fn haversine_known_pair_within_1_percent() {
        // Seoul City Hall (37.5665, 126.9780) -> Gangnam Station (37.4979, 127.0276)
        // True great-circle distance is ~8,796 m.
        let dist = haversine_m(37.5665, 126.9780, 37.4979, 127.0276);
        let expected = 8_796.0;
        let rel_err = (dist - expected).abs() / expected;
        assert!(
            rel_err < 0.01,
            "expected ~{expected}m within 1%, got {dist}m (rel_err={rel_err})"
        );
    }

    #[test]
    fn transit_key_missing_path() {
        let backend = Backend::new(KakaoKey::from_option(None));
        let (route, reason) = backend.fetch_transit(127.034269, 37.499643, 127.052143, 37.515911);
        assert!(route.is_none());
        assert_eq!(reason.as_deref(), Some(TRANSIT_REASON_KEY_MISSING));
    }

    #[test]
    fn car_directions_avoids_the_third_party_proxy_when_a_key_is_present() {
        assert_eq!(
            car_directions_target(true),
            (KAKAO_CAR_DIRECTIONS_URL, true)
        );
        assert_eq!(
            car_directions_target(false),
            (FALLBACK_CAR_DIRECTIONS_URL, false)
        );
    }

    #[test]
    fn secrets_env_parsing_and_redacted_debug() {
        let parsed = parse_secrets_env(
            "# comment\n\nexport KAKAO_REST_KEY=\"test_secret_value\"\nOTHER=123\n",
        );
        assert_eq!(
            parsed.get("KAKAO_REST_KEY").map(String::as_str),
            Some("test_secret_value")
        );

        let key = KakaoKey::from_option(Some("super_secret_key".to_string()));
        let debug_str = format!("{key:?}");
        assert!(!debug_str.contains("super_secret_key"));
        assert!(debug_str.contains("present: true"));
    }

    #[test]
    fn sigungu_token_extraction() {
        assert_eq!(
            extract_sigungu_token("서울특별시 강남구 역삼동 736").as_deref(),
            Some("강남구")
        );
        assert_eq!(
            extract_sigungu_token("서울특별시 중구 세종대로 110").as_deref(),
            Some("중구")
        );
        assert_eq!(
            extract_sigungu_token("경기도 성남시 분당구 판교역로 166").as_deref(),
            Some("분당구")
        );
        assert_eq!(extract_sigungu_token("역삼동 736"), None);
    }

    #[test]
    fn percent_roundtrip_korean() {
        let orig = "서울특별시 강남구 역삼동 736";
        let enc = percent_encode(orig);
        assert_eq!(percent_decode(&enc), orig);
        assert_eq!(
            percent_decode("서울특별시+강남구+역삼동+736"),
            "서울특별시 강남구 역삼동 736"
        );
    }

    #[test]
    fn profile_filter_csv_parsing() {
        assert_eq!(ProfileFilter::parse_csv("").unwrap(), vec![]);
        assert_eq!(ProfileFilter::parse_csv(" , , ").unwrap(), vec![]);
        assert_eq!(
            ProfileFilter::parse_csv("mental, spine, mental, criminal, no_welfare").unwrap(),
            vec![
                ProfileFilter::Mental,
                ProfileFilter::Spine,
                ProfileFilter::Criminal,
                ProfileFilter::NoWelfare,
            ]
        );
        assert_eq!(
            ProfileFilter::parse_csv("asthma,atopy,seizure,tattoo").unwrap(),
            vec![
                ProfileFilter::Asthma,
                ProfileFilter::Atopy,
                ProfileFilter::Seizure,
                ProfileFilter::Tattoo,
            ]
        );
        let err = ProfileFilter::parse_csv("mental,bad_value").unwrap_err();
        assert!(err.contains("bad_value"));
    }

    #[test]
    fn institution_filtering_mental_spine_criminal_and_others() {
        let korail = RawInstitution {
            name: "한국철도공사수도권동부본부".to_string(),
            inst_type: "공공단체".to_string(),
            restrict_diseases_text: Some(
                "정신과질환/기관지천식, 독성물질 폐질환/척추질환/활동성 폐결핵".to_string(),
            ),
            sexual_offense_restricted_yn: Some("N".to_string()),
            restrict_diseases: vec![
                RawRestrictDisease {
                    id: 22,
                    name: "정신과질환".to_string(),
                },
                RawRestrictDisease {
                    id: 25,
                    name: "척추질환".to_string(),
                },
                RawRestrictDisease {
                    id: 30,
                    name: "기관지천식, 독성물질 폐질환".to_string(),
                },
            ],
            ..Default::default()
        };
        assert!(is_restricted_by(&korail, ProfileFilter::Mental));
        assert!(is_restricted_by(&korail, ProfileFilter::Spine));
        assert!(is_restricted_by(&korail, ProfileFilter::Asthma));
        assert!(!is_restricted_by(&korail, ProfileFilter::Criminal));
        assert!(!is_restricted_by(&korail, ProfileFilter::NoWelfare));
        assert_eq!(
            extract_restrictions(&korail),
            vec![
                "정신과질환",
                "기관지천식, 독성물질 폐질환",
                "척추질환",
                "활동성 폐결핵",
            ]
        );

        let court = RawInstitution {
            name: "서울중앙지방법원".to_string(),
            inst_type: "국가기관".to_string(),
            restrict_diseases_text: Some("척추질환/활동성 폐결핵".to_string()),
            sexual_offense_restricted_yn: Some("N".to_string()),
            restrict_diseases: vec![RawRestrictDisease {
                id: 25,
                name: "척추질환".to_string(),
            }],
            ..Default::default()
        };
        assert!(is_restricted_by(&court, ProfileFilter::Spine));
        assert!(is_restricted_by(&court, ProfileFilter::Criminal));
        assert!(!is_restricted_by(&court, ProfileFilter::Mental));
        assert_eq!(
            extract_restrictions(&court),
            vec!["척추질환", "활동성 폐결핵", "수형·범죄경력 제한"]
        );

        let nec = RawInstitution {
            name: "강남구선거관리위원회".to_string(),
            inst_type: "국가기관".to_string(),
            sexual_offense_restricted_yn: Some("N".to_string()),
            ..Default::default()
        };
        assert!(is_restricted_by(&nec, ProfileFilter::Criminal));
        assert_eq!(extract_restrictions(&nec), vec!["수형·범죄경력 제한"]);

        let welfare = RawInstitution {
            name: "강남구노인통합지원센터".to_string(),
            inst_type: "사회복지시설".to_string(),
            restrict_diseases_text: Some("정신과질환/경련성/문신자해".to_string()),
            sexual_offense_restricted_yn: Some("Y".to_string()),
            ..Default::default()
        };
        assert!(is_restricted_by(&welfare, ProfileFilter::Criminal));
        assert!(is_restricted_by(&welfare, ProfileFilter::NoWelfare));
        assert!(is_restricted_by(&welfare, ProfileFilter::Seizure));
        assert!(is_restricted_by(&welfare, ProfileFilter::Tattoo));
        assert_eq!(
            extract_restrictions(&welfare),
            vec!["정신과질환", "경련성", "문신자해", "성범죄 제한"]
        );

        let gu_office = RawInstitution {
            name: "강남구청".to_string(),
            inst_type: "지방자치단체".to_string(),
            sexual_offense_restricted_yn: Some("N".to_string()),
            ..Default::default()
        };
        let police = RawInstitution {
            name: "서울강남경찰서".to_string(),
            inst_type: "국가기관".to_string(),
            sexual_offense_restricted_yn: Some("N".to_string()),
            ..Default::default()
        };
        let all_filters = [
            ProfileFilter::Mental,
            ProfileFilter::Spine,
            ProfileFilter::Criminal,
            ProfileFilter::Asthma,
            ProfileFilter::Atopy,
            ProfileFilter::Seizure,
            ProfileFilter::Tattoo,
            ProfileFilter::NoWelfare,
        ];
        assert!(!all_filters.iter().any(|&f| is_restricted_by(&gu_office, f)));
        assert!(!all_filters.iter().any(|&f| is_restricted_by(&police, f)));
        assert!(extract_restrictions(&gu_office).is_empty());
    }

    #[test]
    fn aggregate_2027_mob_groups_and_sorts_slots() {
        let gangnam = RawInstitution {
            institution_code: 40002830,
            name: "강남구도시관리공단".to_string(),
            inst_type: "공공단체".to_string(),
            ..Default::default()
        };
        let korail = RawInstitution {
            institution_code: 40002215,
            name: "한국철도공사수도권동부본부".to_string(),
            inst_type: "공공단체".to_string(),
            ..Default::default()
        };

        let slots = vec![
            RawNextMobSlot {
                sigungu: None,
                start_date: "2027-04-08".to_string(),
                vacancy: 1,
                budae: Some(" 육군훈련소 ".to_string()),
                institution: Some(RawInstitution {
                    institution_code: gangnam.institution_code,
                    name: gangnam.name.clone(),
                    inst_type: gangnam.inst_type.clone(),
                    ..Default::default()
                }),
            },
            RawNextMobSlot {
                sigungu: None,
                start_date: "2027-01-14".to_string(),
                vacancy: 2,
                budae: Some("육군훈련소".to_string()),
                institution: Some(gangnam),
            },
            RawNextMobSlot {
                sigungu: None,
                start_date: "2026-12-10".to_string(),
                vacancy: 3,
                budae: Some("육군훈련소".to_string()),
                institution: Some(RawInstitution {
                    institution_code: 999,
                    name: "작년기관".to_string(),
                    ..Default::default()
                }),
            },
            RawNextMobSlot {
                sigungu: None,
                start_date: "2027-03-04".to_string(),
                vacancy: 0,
                budae: None,
                institution: Some(RawInstitution {
                    institution_code: 888,
                    name: "공석0기관".to_string(),
                    ..Default::default()
                }),
            },
            RawNextMobSlot {
                sigungu: None,
                start_date: "2027-02-25".to_string(),
                vacancy: 3,
                budae: Some("".to_string()),
                institution: Some(korail),
            },
        ];

        let grouped = aggregate_2027_mob(slots);
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped[0].0.name, "강남구도시관리공단");
        assert_eq!(grouped[0].1, 3);
        assert_eq!(
            grouped[0].2,
            vec![
                MobSlot2027 {
                    start_date: "2027-01-14".to_string(),
                    vacancy: 2,
                    budae: Some("육군훈련소".to_string()),
                },
                MobSlot2027 {
                    start_date: "2027-04-08".to_string(),
                    vacancy: 1,
                    budae: Some("육군훈련소".to_string()),
                },
            ]
        );
        assert_eq!(grouped[1].0.name, "한국철도공사수도권동부본부");
        assert_eq!(grouped[1].1, 3);
        assert_eq!(
            grouped[1].2,
            vec![MobSlot2027 {
                start_date: "2027-02-25".to_string(),
                vacancy: 3,
                budae: None,
            }]
        );
    }

    #[test]
    fn clean_geocode_address_strips_workplace_notes() {
        assert_eq!(
            clean_geocode_address("서울특별시 동대문구 한천로 472 , * 근무지 : 전철 역"),
            "서울특별시 동대문구 한천로 472"
        );
        assert_eq!(clean_geocode_address(" *근무지: 소재지 내 특수학교 등"), "");
        assert_eq!(
            clean_geocode_address("서울특별시 강남구 삼성로 628(삼성동)"),
            "서울특별시 강남구 삼성로 628(삼성동)"
        );
    }

    #[test]
    fn split_region_and_sigungu_cases() {
        assert_eq!(
            split_region_and_sigungu("서울특별시 강남구"),
            ("서울특별시".to_string(), "강남구".to_string())
        );
        assert_eq!(
            split_region_and_sigungu("경기도 수원시 영통구"),
            ("경기도".to_string(), "수원시 영통구".to_string())
        );
        assert_eq!(
            split_region_and_sigungu("세종특별자치시 세종시"),
            ("세종특별자치시".to_string(), "세종시".to_string())
        );
        assert_eq!(
            split_region_and_sigungu("전남광주통합특별시 강진군"),
            ("전남광주통합특별시".to_string(), "강진군".to_string())
        );
    }

    #[test]
    fn sejong_and_province_city_token_extraction() {
        assert_eq!(
            extract_sigungu_token("세종특별자치시 세종시 한누리대로 2023"),
            None
        );
        let sejong_fixture = r#"{
            "documents": [{
                "address": {"address_name": "세종특별자치시 소담동 545"},
                "address_name": "세종특별자치시 한누리대로 2023",
                "x": "127.302",
                "y": "36.485"
            }]
        }"#;
        let pt = parse_kakao_address_response(
            sejong_fixture,
            "세종특별자치시 세종시 한누리대로 2023, 소담동복합커뮤니티 2층",
        )
        .expect("valid json")
        .expect("sejong should hit without literal 세종시 token");
        assert_eq!(pt.address, "세종특별자치시 소담동 545");

        assert_eq!(
            extract_sigungu_token("경기도 과천시 관문로 69").as_deref(),
            Some("과천시")
        );
        assert_eq!(
            extract_sigungu_token("경기도 수원시 영통구 매탄로 100").as_deref(),
            Some("영통구")
        );
    }

    #[test]
    fn pagination_limits_enforce_boundaries_without_network() {
        assert_eq!(checked_total_pages(0).unwrap(), 1);
        assert_eq!(checked_total_pages(1).unwrap(), 1);
        assert_eq!(checked_total_pages(MAX_UPSTREAM_PAGES).unwrap(), 100);
        assert!(checked_total_pages(MAX_UPSTREAM_PAGES + 1).is_err());
        assert!(checked_total_pages(u32::MAX).is_err());

        assert!(check_item_limit(0, MAX_PAGINATED_ITEMS).is_ok());
        assert!(check_item_limit(MAX_PAGINATED_ITEMS - 1, 1).is_ok());
        assert!(check_item_limit(MAX_PAGINATED_ITEMS, 1).is_err());
        assert!(check_item_limit(usize::MAX, 1).is_err());
    }

    #[test]
    fn office_codes_validate_digits_deduplicate_and_enforce_cap() {
        let mixed: GongikmoaOfficesPage = serde_json::from_str(
            r#"{"items":[
                {"code":"2&pageSize=999#"},
                {"code":"2 bad"},
                {"code":"-5"},
                {"code":1.5},
                {"code":"12345678901234567"},
                {"code":" 2 "},
                {"code":2},
                {"code":"11"},
                {"code":"1234567890123456"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(
            extract_office_codes(mixed).unwrap(),
            vec!["2", "11", "1234567890123456"]
        );

        let all_invalid: GongikmoaOfficesPage =
            serde_json::from_str(r#"{"items":[{"code":"2&foo=bar#"},{"code":""}]}"#).unwrap();
        assert_eq!(extract_office_codes(all_invalid).unwrap(), vec!["2"]);

        let mut at_cap: Vec<_> = (1..=MAX_OFFICE_CODES)
            .map(|n| serde_json::json!({"code": n}))
            .collect();
        at_cap.push(serde_json::json!({"code": "1"}));
        let page: GongikmoaOfficesPage =
            serde_json::from_value(serde_json::json!({"items": at_cap})).unwrap();
        assert_eq!(extract_office_codes(page).unwrap().len(), MAX_OFFICE_CODES);

        let over_cap: Vec<_> = (1..=MAX_OFFICE_CODES + 1)
            .map(|n| serde_json::json!({"code": n}))
            .collect();
        let page: GongikmoaOfficesPage =
            serde_json::from_value(serde_json::json!({"items": over_cap})).unwrap();
        assert!(extract_office_codes(page).is_err());
    }

    #[test]
    fn address_length_and_geocode_cache_are_bounded() {
        let backend = Backend::new(KakaoKey::from_option(None));
        let too_long_utf8 = "가".repeat(86); // 258 UTF-8 bytes
        assert!(too_long_utf8.len() > MAX_ADDRESS_BYTES);
        assert!(matches!(
            backend.search(&too_long_utf8, 11680, 10, &[], true),
            Err(SearchError::BadRequest(_))
        ));
        assert!(backend.geocode(&too_long_utf8).is_err());

        let mut memo = HashMap::new();
        for i in 0..(MAX_GEOCODE_CACHE_ENTRIES + 50) {
            cache_geocode(&mut memo, format!("addr-{i}"), None);
        }
        assert_eq!(memo.len(), MAX_GEOCODE_CACHE_ENTRIES);
        assert!(memo.contains_key("addr-0"));
        assert!(!memo.contains_key(&format!("addr-{MAX_GEOCODE_CACHE_ENTRIES}")));
    }

    #[test]
    fn aggregate_2027_mob_saturates_vacancy_overflow() {
        let make_slot = |vacancy| RawNextMobSlot {
            sigungu: None,
            start_date: "2027-01-14".to_string(),
            vacancy,
            budae: None,
            institution: Some(RawInstitution {
                institution_code: 40002830,
                name: "강남구도시관리공단".to_string(),
                ..Default::default()
            }),
        };
        let grouped = aggregate_2027_mob(vec![make_slot(u32::MAX), make_slot(5)]);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].1, u32::MAX);
    }

    #[test]
    fn car_result_failed_accepts_zero_variants_and_rejects_nonzero_or_invalid() {
        assert!(!car_result_failed(&serde_json::Value::Null));
        assert!(!car_result_failed(&serde_json::json!(0)));
        assert!(!car_result_failed(&serde_json::json!(0.0)));
        assert!(!car_result_failed(&serde_json::json!("0")));
        assert!(!car_result_failed(&serde_json::json!(" 0.0 ")));
        assert!(car_result_failed(&serde_json::json!(104)));
        assert!(car_result_failed(&serde_json::json!("104")));
        assert!(car_result_failed(&serde_json::json!("err")));

        let ok_float =
            r#"{"routes":[{"result_code":0.0,"summary":{"duration":600,"distance":2000}}]}"#;
        let ok_str =
            r#"{"routes":[{"result_code":"0","summary":{"duration":600,"distance":2000}}]}"#;
        let fail_str =
            r#"{"routes":[{"result_code":"104","summary":{"duration":600,"distance":2000}}]}"#;
        assert_eq!(parse_car_response(ok_float).unwrap().unwrap().minutes, 10.0);
        assert_eq!(parse_car_response(ok_str).unwrap().unwrap().minutes, 10.0);
        assert!(parse_car_response(fail_str).unwrap().is_none());
    }

    #[test]
    fn institution_catalog_preserves_hq_cached_fields_distances_and_omits_coords() {
        let raw = vec![
            RawInstitution {
                institution_code: 40002830,
                name: "강남구도시관리공단".to_string(),
                inst_type: "지방자치단체".to_string(),
                address: Some("서울특별시 강남구 언주로 310 *근무지 별도 지정".to_string()),
                restrict_diseases_text: Some("정신과질환".to_string()),
                ..Default::default()
            },
            RawInstitution {
                institution_code: 10003318,
                name: "능인종합사회복지관".to_string(),
                inst_type: "사회복지시설".to_string(),
                address: Some("서울특별시 강남구 개포로 605".to_string()),
                ..Default::default()
            },
            RawInstitution {
                institution_code: 0,
                name: "미지정기관".to_string(),
                inst_type: "공공기관".to_string(),
                address: None,
                ..Default::default()
            },
        ];
        let origin = GeocodedPoint {
            x: 127.036,
            y: 37.500,
            address: "서울 강남구 역삼동 736".to_string(),
        };
        let mut points = HashMap::new();
        points.insert(
            clean_geocode_address("서울특별시 강남구 언주로 310 *근무지 별도 지정").to_owned(),
            Some(GeocodedPoint {
                x: 127.040,
                y: 37.500,
                address: "서울 강남구 역삼동".to_string(),
            }),
        );
        points.insert(
            "서울특별시 강남구 개포로 605".to_string(),
            Some(GeocodedPoint {
                x: 127.070,
                y: 37.490,
                address: "서울 강남구 개포동".to_string(),
            }),
        );
        let mut cached_fields = HashMap::new();
        cached_fields.insert(40002830, vec!["사회복지 업무지원".to_string()]);

        let res = build_institution_catalog(11680, Some(&origin), raw, &points, &cached_fields);
        assert_eq!(res.sigungu_code, 11680);
        assert_eq!(res.total, 3);
        assert_eq!(res.items[0].institution_code, 40002830);
        assert!(res.items[0].is_hq_address);
        assert_eq!(
            res.items[0].workplace_note.as_deref(),
            Some("근무지 별도 지정")
        );
        assert_eq!(res.items[0].service_fields, vec!["사회복지 업무지원"]);
        assert_eq!(res.items[0].restrictions, vec!["정신과질환"]);
        assert!(res.items[0].distance_m.is_some());
        assert_eq!(res.items[2].institution_code, 0);
        assert_eq!(res.items[2].distance_m, None);

        let json = serde_json::to_value(&res).unwrap();
        for item in json["items"].as_array().unwrap() {
            assert!(item.get("x").is_none());
            assert!(item.get("y").is_none());
        }
    }

    #[test]
    fn upstream_agent_enforces_https_rejects_redirects_and_skips_4xx_retries() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        // Backend::new enforces https_only and zero redirects, and sanitizes errors without leaking the URL.
        let backend = Backend::new(KakaoKey::from_option(None));
        assert!(backend.agent.config().https_only());
        assert!(backend.agent.config().proxy().is_none());
        assert_eq!(backend.agent.config().max_redirects(), 0);
        let err = backend
            .get_text_with_retry("http://127.0.0.1:9/secret?query=my_home", false)
            .unwrap_err();
        assert_eq!(err, "upstream https required");
        assert!(!err.contains("my_home"));
        assert!(!err.contains("127.0.0.1"));

        let bad_uri_err = sanitize_upstream_error(&ureq::Error::BadUri(
            "https://example.com/?query=secret_addr".into(),
        ));
        assert_eq!(bad_uri_err, "upstream request failed");
        assert!(!bad_uri_err.contains("secret_addr"));

        // Redirects are rejected before reading body and never followed.
        let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        target_listener.set_nonblocking(true).unwrap();
        let target_hit = Arc::new(AtomicBool::new(false));

        let redirect_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let redirect_addr = redirect_listener.local_addr().unwrap();
        let redirect_hits = Arc::new(AtomicUsize::new(0));
        let redirect_hits_srv = Arc::clone(&redirect_hits);
        let redirect_handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = redirect_listener.accept() {
                redirect_hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/hit\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let test_agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(2)))
            .proxy(None)
            .max_redirects(0)
            .build()
            .into();
        let err = get_text_with_retry_agent(&test_agent, &format!("http://{redirect_addr}/"), None)
            .unwrap_err();
        redirect_handle.join().unwrap();
        if target_listener.accept().is_ok() {
            target_hit.store(true, Ordering::SeqCst);
        }
        assert_eq!(sanitize_upstream_error(&err), "upstream status 302");
        assert_eq!(redirect_hits.load(Ordering::SeqCst), 1);
        assert!(!target_hit.load(Ordering::SeqCst));

        // Deterministic 4xx is not retried; retryable 5xx retries once and succeeds.
        let status_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let status_addr = status_listener.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = Arc::clone(&calls);
        let status_handle = thread::spawn(move || {
            for response in [
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            ] {
                let (mut stream, _) = status_listener.accept().unwrap();
                calls_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(response.as_bytes());
            }
            let (mut stream, _) = status_listener.accept().unwrap();
            let mut request = [0; 512];
            let _ = stream.read(&mut request);
            let size = MAX_UPSTREAM_BODY_BYTES + 1;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let _ = std::io::copy(&mut std::io::repeat(b'a').take(size), &mut stream);
        });

        let err_404 =
            get_text_with_retry_agent(&test_agent, &format!("http://{status_addr}/404"), None)
                .unwrap_err();
        assert_eq!(sanitize_upstream_error(&err_404), "upstream status 404");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let body =
            get_text_with_retry_agent(&test_agent, &format!("http://{status_addr}/500"), None)
                .unwrap();
        let large =
            get_text_with_retry_agent(&test_agent, &format!("http://{status_addr}/large"), None)
                .unwrap_err();
        assert_eq!(
            sanitize_upstream_error(&large),
            "upstream response too large"
        );
        status_handle.join().unwrap();
        assert_eq!(body, "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn gwangju_disambiguation_token_matching_pruning_and_budae_normalization() {
        // 경기도 광주시 vs 광주광역시 구분 및 토큰 경계 일치 검증
        assert_eq!(
            extract_sigungu_token("경기도 광주시 행정타운로 50").as_deref(),
            Some("광주시")
        );
        assert_eq!(
            extract_sigungu_token("광주시 행정타운로 50").as_deref(),
            Some("광주시")
        );
        assert_eq!(
            extract_sigungu_token("광주시 서구 상무중앙로 1").as_deref(),
            Some("서구")
        );

        let gyeonggi_gwangju = r#"{"documents":[{
            "address":{"address_name":"경기 광주시 송정동 100"},
            "address_name":"경기 광주시 송정동 100",
            "x":"127.255","y":"37.429"
        }]}"#;
        assert!(
            parse_kakao_address_response(gyeonggi_gwangju, "경기도 광주시 행정타운로 50")
                .unwrap()
                .is_some()
        );
        assert!(
            parse_kakao_address_response(gyeonggi_gwangju, "광주시 행정타운로 50")
                .unwrap()
                .is_some()
        );
        assert!(
            parse_kakao_address_response(gyeonggi_gwangju, "광주시 서구 상무중앙로 1")
                .unwrap()
                .is_none()
        );

        let metro_gwangju = r#"{"documents":[{
            "address":{"address_name":"광주 동구 서남로 1"},
            "address_name":"광주 동구 서남로 1",
            "x":"126.923","y":"35.146"
        }]}"#;
        assert!(
            parse_kakao_address_response(metro_gwangju, "광주광역시 동구 서남로 1")
                .unwrap()
                .is_some()
        );

        let incheon_namdong = r#"{"documents":[{
            "address":{"address_name":"인천 남동구 정각로 29"},
            "address_name":"인천 남동구 정각로 29",
            "x":"126.705","y":"37.456"
        }]}"#;
        assert!(
            parse_kakao_address_response(incheon_namdong, "인천광역시 동구 금곡로 1")
                .unwrap()
                .is_none()
        );
        let busan_gangseo = r#"{"documents":[{
            "address":{"address_name":"부산 강서구 낙동북로 477"},
            "address_name":"부산 강서구 낙동북로 477",
            "x":"128.980","y":"35.212"
        }]}"#;
        assert!(
            parse_kakao_address_response(busan_gangseo, "부산광역시 서구 구덕로 120")
                .unwrap()
                .is_none()
        );

        // 만료된 None 지오코딩 엔트리 회수 검증
        let mut memo = HashMap::new();
        let expired = Instant::now() - Duration::from_secs(301);
        memo.insert("expired-none".to_owned(), (expired, None));
        for i in 1..MAX_GEOCODE_CACHE_ENTRIES {
            memo.insert(format!("fresh-{i}"), (Instant::now(), None));
        }
        cache_geocode(
            &mut memo,
            "newly-cached".into(),
            Some(GeocodedPoint {
                x: 127.0,
                y: 37.5,
                address: "서울 강남구".into(),
            }),
        );
        assert!(!memo.contains_key("expired-none"));
        assert!(memo.contains_key("newly-cached"));

        // SearchOpts 공백·빈 값 및 통합 BudaeFilter 검증
        let parsed = SearchOpts::parse(&HashMap::from([
            ("month".into(), "  ".into()),
            ("budae".into(), " nonsan ".into()),
        ]))
        .unwrap();
        assert_eq!(parsed.month, None);
        assert_eq!(parsed.budae, BudaeFilter::Nonsan);

        assert!(BudaeFilter::Unspecified.matches(Some("   ")));
        assert!(BudaeFilter::Unspecified.matches(None));
        assert!(BudaeFilter::Nonsan.matches(Some(" 육군훈련소(논산) ")));
        assert!(BudaeFilter::Nonsan.matches(Some("논산훈련소")));
        assert!(BudaeFilter::Other.matches(Some("제32사단")));
        assert!(!BudaeFilter::Other.matches(Some("육군훈련소")));
        assert!(!BudaeFilter::Other.matches(Some("")));
    }

    #[test]
    fn kakao_key_sanitization_and_fallback_proxy_blocking() {
        let (bad_key, bad_warnings) =
            KakaoKey::load_from_checked(|_| Some("secret with spaces\n".to_string()), &[]);
        assert_eq!(bad_key.as_str(), None);
        assert_eq!(bad_warnings.len(), 1);
        assert!(!bad_warnings[0].contains("secret"));

        let (unicode_key, unicode_warnings) =
            KakaoKey::load_from_checked(|_| Some("한글비밀키".to_string()), &[]);
        assert_eq!(unicode_key.as_str(), None);
        assert_eq!(unicode_warnings.len(), 1);

        let backend = Backend::with_options(KakaoKey::from_option(None), false);
        assert_eq!(
            backend
                .geocode_origin("서울특별시 강남구 역삼동 736")
                .unwrap_err(),
            FALLBACK_PROXY_DISABLED_ERR
        );
        assert_eq!(
            backend.fetch_car(127.0, 37.5, 127.1, 37.6).unwrap_err(),
            ROUTE_REASON_KEY_MISSING
        );
        let warmed = backend.warm_car_routes([127.0, 37.5], &[[127.1, 37.6], [127.10001, 37.6]]);
        assert_eq!(warmed.len(), 1);
        assert_eq!(
            warmed.values().next().unwrap().as_ref().unwrap_err(),
            &ROUTE_REASON_KEY_MISSING
        );
    }

    #[cfg(unix)]
    #[test]
    fn secrets_file_permissions_and_non_regular_paths_are_checked() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "gongikmap-sec-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let _guard = TempDirGuard(dir.clone());

        let loose_file = dir.join("loose.env");
        fs::write(&loose_file, "KAKAO_REST_KEY=dummy_test_key_0644\n").unwrap();
        fs::set_permissions(&loose_file, fs::Permissions::from_mode(0o644)).unwrap();

        let (key_loose, warn_loose) =
            KakaoKey::load_from_checked(|_| None, std::slice::from_ref(&loose_file));
        assert_eq!(key_loose.as_str(), Some("dummy_test_key_0644"));
        assert!(warn_loose.iter().any(|w| w.contains("chmod 600")));

        fs::set_permissions(&loose_file, fs::Permissions::from_mode(0o600)).unwrap();
        let (key_strict, warn_strict) =
            KakaoKey::load_from_checked(|_| None, std::slice::from_ref(&loose_file));
        assert_eq!(key_strict.as_str(), Some("dummy_test_key_0644"));
        assert!(warn_strict.is_empty());
        assert_eq!(
            KakaoKey::load_from(|_| None, std::slice::from_ref(&loose_file)).as_str(),
            Some("dummy_test_key_0644")
        );

        let (key_dir, warn_dir) = KakaoKey::load_from_checked(|_| None, std::slice::from_ref(&dir));
        assert_eq!(key_dir.as_str(), None);
        assert!(warn_dir.iter().any(|w| w.contains("non-regular")));
    }
}
