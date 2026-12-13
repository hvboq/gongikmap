mod commute_zone;
mod competition;
mod portfolio;
mod route_detail;
mod service;

use std::collections::HashMap;
use std::io::{Cursor, Empty, Read};
use std::net::{Ipv4Addr, SocketAddr};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use serde_json::json;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use service::{percent_decode, Backend, KakaoKey, ProfileFilter, SearchError};

const DEFAULT_PORT: u16 = 8770;
const HTTP_WORKERS: usize = 8;
const MAX_CONCURRENT_API_REQUESTS: usize = HTTP_WORKERS / 2;
const MAX_REQUEST_TARGET_BYTES: usize = 4096;
const MAX_POST_BODY_BYTES: usize = 32_768;
const HTML_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

fn parse_port(raw: Option<&str>) -> Result<u16, String> {
    match raw {
        None => Ok(DEFAULT_PORT),
        Some(val) => val
            .trim()
            .parse::<u16>()
            .map_err(|_| "invalid PORT".to_owned()),
    }
}

fn load_port() -> Result<u16, String> {
    match std::env::var("PORT") {
        Ok(val) => parse_port(Some(&val)),
        Err(std::env::VarError::NotPresent) => parse_port(None),
        Err(std::env::VarError::NotUnicode(_)) => Err("PORT must be valid UTF-8".to_string()),
    }
}

fn parse_bool_env(name: &str, raw: Option<&str>) -> Result<bool, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(false),
        Some(v) if v == "0" || v.eq_ignore_ascii_case("false") => Ok(false),
        Some(v) if v == "1" || v.eq_ignore_ascii_case("true") => Ok(true),
        Some(_) => Err(format!("invalid {name}")),
    }
}

fn load_bool_env(name: &str) -> Result<bool, String> {
    match std::env::var(name) {
        Ok(val) => parse_bool_env(name, Some(&val)),
        Err(std::env::VarError::NotPresent) => parse_bool_env(name, None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} must be valid UTF-8")),
    }
}

fn loopback_bind_addr(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn main() {
    panic::set_hook(Box::new(|_| eprintln!("application panic")));

    let port = load_port().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let no_fallback_proxy = load_bool_env("NO_FALLBACK_PROXY").unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let require_same_origin = load_bool_env("REQUIRE_SAME_ORIGIN").unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let bind_addr = loopback_bind_addr(port);

    let (kakao_key, key_warnings) = KakaoKey::load_with_warnings();
    for warning in key_warnings {
        eprintln!("{warning}");
    }
    let backend = Arc::new(Backend::with_options(kakao_key, !no_fallback_proxy));

    let server = Server::http(bind_addr).unwrap_or_else(|e| {
        eprintln!("failed to bind {bind_addr}: {e}");
        std::process::exit(1);
    });
    let bound_port = server
        .server_addr()
        .to_ip()
        .map(|addr| addr.port())
        .unwrap_or(port);
    let key_mode = if backend.has_kakao_key() {
        "kakao key: configured"
    } else if no_fallback_proxy {
        "kakao key: missing, fallback proxy: disabled"
    } else {
        "kakao key: missing, fallback proxy: enabled"
    };
    let origin_mode = if require_same_origin {
        ", require same-origin: on"
    } else {
        ""
    };
    eprintln!("gongikmap listening on http://127.0.0.1:{bound_port} ({key_mode}{origin_mode})");

    let server = Arc::new(server);
    let active_api = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..HTTP_WORKERS {
            let server = Arc::clone(&server);
            let backend = Arc::clone(&backend);
            let active_api = &active_api;
            scope.spawn(move || {
                while let Ok(request) = server.recv() {
                    run_request_isolated(|| {
                        handle_request_with_policy(
                            request,
                            &backend,
                            bound_port,
                            active_api,
                            require_same_origin,
                        )
                    });
                }
            });
        }
    });
}

fn run_request_isolated(f: impl FnOnce()) {
    let _ = panic::catch_unwind(AssertUnwindSafe(f));
}

struct ApiPermit<'a>(&'a AtomicUsize);

impl<'a> ApiPermit<'a> {
    fn acquire(active_api: &'a AtomicUsize) -> Option<Self> {
        let mut active = active_api.load(Ordering::Relaxed);
        while active < MAX_CONCURRENT_API_REQUESTS {
            match active_api.compare_exchange_weak(
                active,
                active + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self(active_api)),
                Err(current) => active = current,
            }
        }
        None
    }
}

impl Drop for ApiPermit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn validate_host(headers: &[Header], port: u16) -> Option<String> {
    let mut hosts = headers
        .iter()
        .filter(|h| h.field.equiv("Host"))
        .map(|h| h.value.as_str());
    let host = hosts.next()?;
    if hosts.next().is_some() {
        return None;
    }

    let ip_with_port = format!("127.0.0.1:{port}");
    if host == ip_with_port {
        return Some(ip_with_port);
    }
    let local_with_port = format!("localhost:{port}");
    if host.eq_ignore_ascii_case(&local_with_port) {
        return Some(local_with_port);
    }
    if port == 80 {
        if host == "127.0.0.1" {
            return Some("127.0.0.1".to_string());
        }
        if host.eq_ignore_ascii_case("localhost") {
            return Some("localhost".to_string());
        }
    }
    None
}

#[cfg(test)]
fn validate_api_origin(headers: &[Header], validated_host: &str) -> bool {
    validate_api_origin_policy(headers, validated_host, false)
}

fn validate_api_origin_policy(
    headers: &[Header],
    validated_host: &str,
    require_same_origin: bool,
) -> bool {
    let mut has_same_site = false;
    for value in headers
        .iter()
        .filter(|h| h.field.equiv("Sec-Fetch-Site"))
        .map(|h| h.value.as_str())
    {
        if !matches!(value, "same-origin" | "none") {
            return false;
        }
        if value == "same-origin" {
            has_same_site = true;
        }
    }

    let bare_port80 = validated_host.strip_suffix(":80");
    let matches_expected = |value: &str, suffix_ok: bool| {
        [Some(validated_host), bare_port80]
            .into_iter()
            .flatten()
            .map(|host| format!("http://{host}"))
            .any(|expected| {
                if suffix_ok {
                    value
                        .strip_prefix(&expected)
                        .is_some_and(|path| path.is_empty() || path.starts_with(['/', '?', '#']))
                } else {
                    value == expected
                }
            })
    };

    let mut origins = headers.iter().filter(|h| h.field.equiv("Origin"));
    let origin = origins.next();
    if origin.is_some_and(|h| !matches_expected(h.value.as_str(), false))
        || origins.next().is_some()
    {
        return false;
    }
    let mut referers = headers.iter().filter(|h| h.field.equiv("Referer"));
    let referer = referers.next();
    if referer.is_some_and(|h| !matches_expected(h.value.as_str(), true))
        || referers.next().is_some()
    {
        return false;
    }
    !require_same_origin || has_same_site || origin.is_some() || referer.is_some()
}

fn is_request_target_too_long(url: &str) -> bool {
    url.len() > MAX_REQUEST_TARGET_BYTES
}

fn public_upstream_error(raw: &str) -> &'static str {
    if raw.contains(service::FALLBACK_PROXY_DISABLED_ERR) {
        "카카오 REST 키가 설정되지 않았고 외부 폴백 프록시가 비활성화되어 주소를 조회할 수 없습니다."
    } else if raw.starts_with("기준 주소 조회 실패") {
        "기준 주소 조회 실패"
    } else if raw.starts_with("2027 티오 목록 조회 실패") {
        "2027 티오 목록 조회 실패"
    } else if raw.starts_with("기관 목록 조회 실패") {
        "기관 목록 조회 실패"
    } else if raw.starts_with("모집 자료 조회 실패") {
        "모집 자료 조회 실패"
    } else if raw.starts_with("모집 자료 형식 오류") {
        "모집 자료 형식 오류"
    } else {
        "외부 데이터 조회 실패"
    }
}

#[cfg(test)]
fn handle_request(request: Request, backend: &Backend, port: u16, active_api: &AtomicUsize) {
    handle_request_with_policy(request, backend, port, active_api, false);
}

fn handle_request_with_policy(
    mut request: Request,
    backend: &Backend,
    port: u16,
    active_api: &AtomicUsize,
    require_same_origin: bool,
) {
    let Some(validated_host) = validate_host(request.headers(), port) else {
        respond_json(request, 403, &json!({ "error": "Forbidden" }));
        return;
    };

    if is_request_target_too_long(request.url()) {
        respond_json(request, 414, &json!({ "error": "URI too long" }));
        return;
    }

    let raw_url = request.url().to_string();
    let (path, query_str) = match raw_url.split_once('?') {
        Some((p, q)) => (p, q),
        None => (raw_url.as_str(), ""),
    };

    let is_api = path.starts_with("/api/");
    if is_api
        && !validate_api_origin_policy(request.headers(), &validated_host, require_same_origin)
    {
        return respond_json(request, 403, &json!({ "error": "Forbidden" }));
    }
    if !(*request.method() == Method::Get
        || (*request.method() == Method::Post
            && matches!(
                path,
                "/api/search"
                    | "/api/institution-catalog"
                    | "/api/competition"
                    | "/api/commute-zone"
                    | "/api/route-detail"
                    | "/api/portfolio"
                    | "/api/compare"
            )))
    {
        return respond_json(request, 405, &json!({"error":"Method not allowed"}));
    }
    // Keep workers available to serve the page when upstream lookups are slow.
    let _api_permit = if is_api {
        let Some(permit) = ApiPermit::acquire(active_api) else {
            return respond_json(
                request,
                503,
                &json!({"error":"조회 요청이 많습니다. 잠시 후 다시 시도해 주세요."}),
            );
        };
        Some(permit)
    } else {
        None
    };
    let params = match parse_request_params(&mut request, query_str) {
        Ok(p) => p,
        Err(error) => return respond_json(request, 400, &json!({ "error": error })),
    };

    match path {
        "/api/commute-zone" => respond_result(request, commute_zone::search(backend, &params)),
        "/api/route-detail" => respond_result(request, route_detail::detail(backend, &params)),
        "/api/portfolio" => respond_result(request, portfolio::portfolio(backend, &params)),
        "/api/compare" => respond_result(request, portfolio::compare(backend, &params)),
        "/portfolio_compare.js" => serve_static(
            request,
            include_bytes!("../web/portfolio_compare.js"),
            "application/javascript; charset=utf-8",
        ),
        "/zone_map.js" => serve_static(
            request,
            include_bytes!("../web/zone_map.js"),
            "application/javascript; charset=utf-8",
        ),
        "/" | "/index.html" => serve_static(
            request,
            include_bytes!("../web/index.html"),
            "text/html; charset=utf-8",
        ),
        "/app.js" => serve_static(
            request,
            include_bytes!("../web/app.js"),
            "application/javascript; charset=utf-8",
        ),
        "/style.css" => serve_static(
            request,
            include_bytes!("../web/style.css"),
            "text/css; charset=utf-8",
        ),
        "/favicon.ico" => {
            let _ = request.respond(build_favicon_response());
        }
        "/competition.js" => serve_static(
            request,
            include_bytes!("../web/competition.js"),
            "application/javascript; charset=utf-8",
        ),
        "/api/competition" => respond_result(request, competition::competition(backend, &params)),
        "/api/institution-catalog" => {
            let Some(sigungu_code) = params
                .get("sigungu")
                .and_then(|s| s.trim().parse::<u32>().ok())
                .filter(|v| *v > 0)
            else {
                respond_json(
                    request,
                    400,
                    &json!({ "error": "유효한 sigungu 코드가 필요합니다." }),
                );
                return;
            };
            let address = params.get("address").map(String::as_str);
            respond_result(request, backend.institution_catalog(sigungu_code, address));
        }
        "/api/institution-history" => {
            respond_result(request, competition::history(backend, &params))
        }
        "/api/service-fields" => {
            let Some(codes) = params
                .get("codes")
                .and_then(|s| {
                    s.split(',')
                        .take(81)
                        .map(|v| v.trim().parse::<u64>().ok().filter(|c| *c > 0))
                        .collect::<Option<Vec<_>>>()
                })
                .filter(|v| (1..=80).contains(&v.len()))
            else {
                return respond_json(
                    request,
                    400,
                    &json!({"error":"기관 코드를 1~80개 입력해 주세요."}),
                );
            };
            let fields = backend.fetch_service_fields_for_codes(&codes);
            respond_json(
                request,
                200,
                &json!({"allFields":service::all_fields(&fields),"fieldsByCode":fields}),
            );
        }
        "/api/sigungus" => match backend.fetch_sigungus() {
            Ok(resp) => respond_json(request, 200, &resp),
            Err(_) => respond_json(request, 502, &json!({ "error": "자치구 목록 조회 실패" })),
        },
        "/api/search" => {
            let address = params
                .get("address")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            let Some(address) = address else {
                respond_json(
                    request,
                    400,
                    &json!({ "error": "address 파라미터가 필요합니다." }),
                );
                return;
            };

            let sigungu = params
                .get("sigungu")
                .and_then(|s| s.trim().parse::<u32>().ok());
            let Some(sigungu_code) = sigungu else {
                respond_json(
                    request,
                    400,
                    &json!({ "error": "유효한 sigungu 코드가 필요합니다." }),
                );
                return;
            };

            let limit = match params.get("limit").map(|s| s.trim()) {
                None | Some("") => 10usize,
                Some("10") => 10usize,
                Some("20") => 20usize,
                Some("30") => 30usize,
                _ => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": "limit는 10, 20, 30 중 하나여야 합니다." }),
                    );
                    return;
                }
            };

            let filters = match ProfileFilter::parse_csv(
                params.get("filters").map(String::as_str).unwrap_or(""),
            ) {
                Ok(f) => f,
                Err(msg) => {
                    respond_json(request, 400, &json!({ "error": msg }));
                    return;
                }
            };

            let only_2027 = match params.get("only2027").map(|s| s.trim()) {
                None | Some("") | Some("true") | Some("1") => true,
                Some("false") | Some("0") => false,
                _ => {
                    respond_json(
                        request,
                        400,
                        &json!({ "error": "only2027은 true 또는 false여야 합니다." }),
                    );
                    return;
                }
            };

            let result = if ["month", "budae", "startDate", "serviceField"]
                .iter()
                .any(|k| params.contains_key(*k))
            {
                service::SearchOpts::parse(&params).and_then(|opts| {
                    backend.search_with_opts(
                        address,
                        sigungu_code,
                        limit,
                        &filters,
                        only_2027,
                        &opts,
                    )
                })
            } else {
                backend.search(address, sigungu_code, limit, &filters, only_2027)
            };
            respond_result(request, result);
        }
        _ => respond_json(request, 404, &json!({ "error": "Not found" })),
    }
}

fn respond_result<T: serde::Serialize>(request: Request, result: Result<T, SearchError>) {
    match result {
        Ok(resp) => respond_json(request, 200, &resp),
        Err(SearchError::BadRequest(msg)) => respond_json(request, 400, &json!({ "error": msg })),
        Err(SearchError::Upstream(msg)) => respond_json(
            request,
            502,
            &json!({ "error": public_upstream_error(&msg) }),
        ),
    }
}

pub(crate) fn parse_request_params(
    request: &mut Request,
    query_str: &str,
) -> Result<HashMap<String, String>, String> {
    let mut params = parse_query(query_str);
    if request.method() == &Method::Post {
        let mut content_types = request
            .headers()
            .iter()
            .filter(|h| h.field.equiv("Content-Type"))
            .map(|h| h.value.as_str().split(';').next().unwrap_or("").trim());
        let Some(media_type) = content_types.next() else {
            return Err("Content-Type 헤더가 필요합니다.".into());
        };
        if content_types.next().is_some() {
            return Err("단일 Content-Type 헤더가 필요합니다.".into());
        }
        let json = if media_type.eq_ignore_ascii_case("application/json") {
            true
        } else if media_type.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
            false
        } else {
            return Err(
                "Content-Type은 application/json 또는 application/x-www-form-urlencoded여야 합니다."
                    .into(),
            );
        };
        if request
            .body_length()
            .is_some_and(|len| len > MAX_POST_BODY_BYTES)
        {
            return Err("요청 본문이 너무 큽니다.".into());
        }
        params.extend(post_params(request.as_reader(), json)?);
    }
    for key in ["address", "instAddress"] {
        if let Some(value) = params.get(key) {
            service::validate_address(value)?;
        }
    }
    Ok(params)
}

fn post_params(reader: impl Read, json: bool) -> Result<HashMap<String, String>, String> {
    let mut bytes = Vec::new();
    reader
        .take((MAX_POST_BODY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "요청 본문을 읽을 수 없습니다.")?;
    if bytes.len() > MAX_POST_BODY_BYTES {
        return Err("요청 본문이 너무 큽니다.".into());
    }
    if !json {
        return Ok(parse_query(
            std::str::from_utf8(&bytes).map_err(|_| "UTF-8 본문이 필요합니다.")?,
        ));
    }
    let mut params = HashMap::new();
    merge_json_body(&mut params, &bytes)?;
    Ok(params)
}

fn merge_json_body(params: &mut HashMap<String, String>, bytes: &[u8]) -> Result<(), String> {
    use serde_json::Value;
    let object: serde_json::Map<String, Value> =
        serde_json::from_slice(bytes).map_err(|_| "JSON 객체가 필요합니다.")?;
    for (key, value) in object {
        if matches!(
            key.as_str(),
            "address" | "instAddress" | "name" | "workplaceNote"
        ) && !value.is_string()
            && !value.is_null()
        {
            return Err("주소와 기관명은 문자열이어야 합니다.".into());
        }
        let text = match value {
            Value::Null => continue,
            Value::String(s) => s,
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Array(values) => {
                let mut parts = Vec::new();
                for value in values {
                    match value {
                        Value::String(s) if s.is_empty() => (),
                        Value::String(s) => parts.push(s),
                        Value::Number(n) => parts.push(n.to_string()),
                        _ => return Err("문자열 또는 숫자 배열이 필요합니다.".into()),
                    }
                }
                parts.join(",")
            }
            _ => return Err("지원하지 않는 JSON 값입니다.".into()),
        };
        if !text.is_empty() || key == "sigungus" {
            params.insert(key, text);
        }
    }
    Ok(())
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(pair), String::new()),
        };
        if !k.is_empty() {
            if k == "filters" {
                map.entry(k)
                    .and_modify(|existing: &mut String| {
                        if !existing.is_empty() && !v.is_empty() {
                            existing.push(',');
                        }
                        existing.push_str(&v);
                    })
                    .or_insert(v);
            } else {
                map.insert(k, v);
            }
        }
    }
    map
}

fn add_header<R: Read>(resp: &mut Response<R>, name: &str, value: &str) {
    if let Ok(header) = Header::from_bytes(name, value) {
        resp.add_header(header);
    }
}

fn apply_common_headers<R: Read>(resp: &mut Response<R>) {
    add_header(resp, "X-Content-Type-Options", "nosniff");
    add_header(resp, "Referrer-Policy", "no-referrer");
    add_header(resp, "Cross-Origin-Resource-Policy", "same-origin");
}

fn build_static_response(embedded: &'static [u8], content_type: &str) -> Response<Cursor<Vec<u8>>> {
    let mut resp = Response::from_data(embedded).with_chunked_threshold(usize::MAX);
    add_header(&mut resp, "Content-Type", content_type);
    add_header(&mut resp, "Cache-Control", "no-cache");
    apply_common_headers(&mut resp);
    if content_type.starts_with("text/html") {
        add_header(&mut resp, "X-Frame-Options", "DENY");
        add_header(&mut resp, "Content-Security-Policy", HTML_CSP);
    }
    resp
}

fn build_favicon_response() -> Response<Empty> {
    let mut resp = Response::empty(204);
    apply_common_headers(&mut resp);
    resp
}

fn build_json_response<T: serde::Serialize>(status: u16, payload: &T) -> Response<Cursor<Vec<u8>>> {
    let body = serde_json::to_vec(payload)
        .unwrap_or_else(|_| br#"{"error":"serialization failed"}"#.to_vec());
    let mut resp = Response::from_data(body)
        .with_status_code(StatusCode(status))
        .with_chunked_threshold(usize::MAX);
    add_header(&mut resp, "Content-Type", "application/json; charset=utf-8");
    apply_common_headers(&mut resp);
    add_header(&mut resp, "Cache-Control", "no-store");
    resp
}

fn serve_static(request: Request, embedded: &'static [u8], content_type: &str) {
    let _ = request.respond(build_static_response(embedded, content_type));
}

fn respond_json<T: serde::Serialize>(request: Request, status: u16, payload: &T) {
    let _ = request.respond(build_json_response(status, payload));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{IpAddr, TcpStream};

    fn hdr(name: &str, value: &str) -> Header {
        Header::from_bytes(name, value).unwrap()
    }

    fn header_value<'a>(headers: &'a [Header], name: &'static str) -> Option<&'a str> {
        headers
            .iter()
            .find(|h| h.field.equiv(name))
            .map(|h| h.value.as_str())
    }

    #[test]
    fn bind_and_port_parsing_enforces_loopback_and_u16() {
        assert_eq!(parse_port(None).unwrap(), DEFAULT_PORT);
        assert_eq!(parse_port(Some("8080")).unwrap(), 8080);
        assert_eq!(parse_port(Some(" 80 ")).unwrap(), 80);
        assert_eq!(parse_port(Some("65535")).unwrap(), 65535);
        for bad in ["", " ", "abc", "-1", "65536", "8770:80"] {
            assert!(parse_port(Some(bad)).is_err(), "expected err for {bad:?}");
        }

        let addr = loopback_bind_addr(8770);
        assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!(addr.ip().is_loopback());
        assert_eq!(addr.port(), 8770);
    }

    #[test]
    fn host_validation_accepts_only_loopback_for_bound_port() {
        assert_eq!(
            validate_host(&[hdr("Host", "127.0.0.1:8770")], 8770).as_deref(),
            Some("127.0.0.1:8770")
        );
        assert_eq!(
            validate_host(&[hdr("Host", "localhost:8770")], 8770).as_deref(),
            Some("localhost:8770")
        );
        assert_eq!(
            validate_host(&[hdr("Host", "LOCALHOST:8770")], 8770).as_deref(),
            Some("localhost:8770")
        );
        for invalid in [
            "127.0.0.1",
            "localhost",
            "127.0.0.1:80",
            "127.0.0.1:9999",
            "evil.example:8770",
            "[::1]:8770",
            "0.0.0.0:8770",
            "",
        ] {
            assert!(
                validate_host(&[hdr("Host", invalid)], 8770).is_none(),
                "expected invalid host: {invalid:?}"
            );
        }
        assert!(validate_host(&[], 8770).is_none());
        assert!(validate_host(
            &[hdr("Host", "127.0.0.1:8770"), hdr("Host", "evil.example")],
            8770
        )
        .is_none());

        assert_eq!(
            validate_host(&[hdr("Host", "127.0.0.1")], 80).as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            validate_host(&[hdr("Host", "localhost")], 80).as_deref(),
            Some("localhost")
        );
        assert_eq!(
            validate_host(&[hdr("Host", "127.0.0.1:80")], 80).as_deref(),
            Some("127.0.0.1:80")
        );
        assert_eq!(
            validate_host(&[hdr("Host", "localhost:80")], 80).as_deref(),
            Some("localhost:80")
        );
        assert!(validate_host(&[hdr("Host", "evil.example")], 80).is_none());
    }

    #[test]
    fn api_origin_and_fetch_metadata_policy() {
        let host = "localhost:18821";
        let local = hdr("Referer", "http://localhost:18821/compare?q=1");
        let other = hdr("Referer", "http://example.org/");
        assert!(validate_api_origin(std::slice::from_ref(&local), host));
        assert!(!validate_api_origin(std::slice::from_ref(&other), host));
        assert!(!validate_api_origin(&[local, other], host));
        assert!(!validate_api_origin(
            &[
                hdr("Origin", "http://localhost:18821"),
                hdr("Referer", "http://localhost:188210/")
            ],
            host
        ));
        assert!(validate_api_origin(&[], "127.0.0.1:8770"));
        assert!(validate_api_origin(
            &[hdr("Sec-Fetch-Site", "same-origin")],
            "127.0.0.1:8770"
        ));
        assert!(validate_api_origin(
            &[hdr("Sec-Fetch-Site", "none")],
            "127.0.0.1:8770"
        ));
        assert!(validate_api_origin(
            &[
                hdr("Sec-Fetch-Site", "same-origin"),
                hdr("Origin", "http://127.0.0.1:8770"),
            ],
            "127.0.0.1:8770"
        ));
        assert!(validate_api_origin(
            &[hdr("Origin", "http://localhost:8770")],
            "localhost:8770"
        ));
        assert!(validate_api_origin(
            &[hdr("Origin", "http://127.0.0.1")],
            "127.0.0.1"
        ));

        for bad_site in ["cross-site", "same-site", "", "SAME-ORIGIN"] {
            assert!(
                !validate_api_origin(&[hdr("Sec-Fetch-Site", bad_site)], "127.0.0.1:8770"),
                "expected rejection for Sec-Fetch-Site: {bad_site:?}"
            );
        }
        assert!(!validate_api_origin(
            &[
                hdr("Sec-Fetch-Site", "same-origin"),
                hdr("Sec-Fetch-Site", "cross-site"),
            ],
            "127.0.0.1:8770"
        ));

        for bad_origin in [
            "http://localhost:8770",
            "https://127.0.0.1:8770",
            "http://127.0.0.1:8770/",
            "http://evil.example",
            "null",
            "",
        ] {
            assert!(
                !validate_api_origin(&[hdr("Origin", bad_origin)], "127.0.0.1:8770"),
                "expected rejection for Origin: {bad_origin:?}"
            );
        }
        assert!(!validate_api_origin(
            &[
                hdr("Origin", "http://127.0.0.1:8770"),
                hdr("Origin", "http://evil.example"),
            ],
            "127.0.0.1:8770"
        ));
        assert!(!validate_api_origin(
            &[
                hdr("Sec-Fetch-Site", "cross-site"),
                hdr("Origin", "http://127.0.0.1:8770"),
            ],
            "127.0.0.1:8770"
        ));
    }

    #[test]
    fn request_target_length_boundary() {
        let exact = format!("/{}", "a".repeat(MAX_REQUEST_TARGET_BYTES - 1));
        assert_eq!(exact.len(), MAX_REQUEST_TARGET_BYTES);
        assert!(!is_request_target_too_long(&exact));

        let too_long = format!("/{}", "a".repeat(MAX_REQUEST_TARGET_BYTES));
        assert_eq!(too_long.len(), MAX_REQUEST_TARGET_BYTES + 1);
        assert!(is_request_target_too_long(&too_long));
    }

    #[test]
    fn response_headers_match_security_policy() {
        let html = build_static_response(b"<!doctype html>", "text/html; charset=utf-8");
        assert_eq!(html.status_code(), StatusCode(200));
        assert_eq!(
            header_value(html.headers(), "Content-Type"),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            header_value(html.headers(), "X-Content-Type-Options"),
            Some("nosniff")
        );
        assert_eq!(
            header_value(html.headers(), "Referrer-Policy"),
            Some("no-referrer")
        );
        assert_eq!(
            header_value(html.headers(), "Cross-Origin-Resource-Policy"),
            Some("same-origin")
        );
        assert_eq!(
            header_value(html.headers(), "X-Frame-Options"),
            Some("DENY")
        );
        assert_eq!(
            header_value(html.headers(), "Content-Security-Policy"),
            Some(HTML_CSP)
        );
        assert_eq!(
            header_value(html.headers(), "Cache-Control"),
            Some("no-cache")
        );

        let js = build_static_response(b"console.log(1);", "application/javascript; charset=utf-8");
        assert_eq!(
            header_value(js.headers(), "X-Content-Type-Options"),
            Some("nosniff")
        );
        assert_eq!(
            header_value(js.headers(), "Referrer-Policy"),
            Some("no-referrer")
        );
        assert_eq!(
            header_value(js.headers(), "Cross-Origin-Resource-Policy"),
            Some("same-origin")
        );
        assert_eq!(header_value(js.headers(), "X-Frame-Options"), None);
        assert_eq!(header_value(js.headers(), "Content-Security-Policy"), None);
        assert_eq!(
            header_value(js.headers(), "Cache-Control"),
            Some("no-cache")
        );

        let fav = build_favicon_response();
        assert_eq!(fav.status_code(), StatusCode(204));
        assert_eq!(
            header_value(fav.headers(), "X-Content-Type-Options"),
            Some("nosniff")
        );
        assert_eq!(
            header_value(fav.headers(), "Referrer-Policy"),
            Some("no-referrer")
        );
        assert_eq!(
            header_value(fav.headers(), "Cross-Origin-Resource-Policy"),
            Some("same-origin")
        );

        let api = build_json_response(200, &json!({ "ok": true }));
        assert_eq!(api.status_code(), StatusCode(200));
        assert_eq!(
            header_value(api.headers(), "Content-Type"),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(
            header_value(api.headers(), "X-Content-Type-Options"),
            Some("nosniff")
        );
        assert_eq!(
            header_value(api.headers(), "Referrer-Policy"),
            Some("no-referrer")
        );
        assert_eq!(
            header_value(api.headers(), "Cross-Origin-Resource-Policy"),
            Some("same-origin")
        );
        assert_eq!(
            header_value(api.headers(), "Cache-Control"),
            Some("no-store")
        );
        assert_eq!(header_value(api.headers(), "X-Frame-Options"), None);
        assert_eq!(header_value(api.headers(), "Content-Security-Policy"), None);

        let large_server = Server::http(loopback_bind_addr(0)).unwrap();
        let large_port = large_server.server_addr().to_ip().unwrap().port();
        let large_handle = thread::spawn(move || {
            let req = large_server.recv().unwrap();
            let _ = req.respond(build_static_response(
                &[b'x'; 40_960],
                "application/javascript; charset=utf-8",
            ));
        });
        let mut stream = TcpStream::connect(loopback_bind_addr(large_port)).unwrap();
        stream
            .write_all(
                format!(
                    "GET /large.js HTTP/1.1\r\nHost: 127.0.0.1:{large_port}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        let mut raw_resp = String::new();
        stream.read_to_string(&mut raw_resp).unwrap();
        large_handle.join().unwrap();
        assert!(raw_resp.contains("Content-Length: 40960\r\n"));
        assert!(!raw_resp.contains("Transfer-Encoding: chunked"));
    }

    #[test]
    fn public_upstream_error_strips_raw_details() {
        assert_eq!(
            public_upstream_error("기준 주소 조회 실패: http error: dns failed"),
            "기준 주소 조회 실패"
        );
        assert_eq!(
            public_upstream_error("2027 티오 목록 조회 실패: timeout"),
            "2027 티오 목록 조회 실패"
        );
        assert_eq!(
            public_upstream_error("2027 티오 목록 조회 실패: upstream status 500"),
            "2027 티오 목록 조회 실패"
        );
        assert_eq!(
            public_upstream_error("기관 목록 조회 실패: io: connection refused"),
            "기관 목록 조회 실패"
        );
        assert_eq!(
            public_upstream_error("모집 자료 조회 실패: 모든 지역·연도 실패"),
            "모집 자료 조회 실패"
        );
        assert_eq!(
            public_upstream_error("모집 자료 형식 오류: expected value at line 1"),
            "모집 자료 형식 오류"
        );
        assert_eq!(
            public_upstream_error("institutions page 2 fetch failed: http error: reset"),
            "외부 데이터 조회 실패"
        );
    }

    #[test]
    fn server_enforces_host_origin_length_and_recovers_from_panic() {
        let server = Arc::new(Server::http(loopback_bind_addr(0)).unwrap());
        let port = server.server_addr().to_ip().unwrap().port();
        let backend = Arc::new(Backend::new(KakaoKey::from_option(None)));

        let send_raw = |raw: &str| -> String {
            let mut stream = TcpStream::connect(loopback_bind_addr(port)).unwrap();
            stream.write_all(raw.as_bytes()).unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            resp
        };

        let server_worker = Arc::clone(&server);
        let backend_worker = Arc::clone(&backend);
        let worker = thread::spawn(move || {
            let active_api = AtomicUsize::new(0);
            for i in 0..8 {
                let req = server_worker.recv().unwrap();
                if i >= 6 {
                    active_api.store(MAX_CONCURRENT_API_REQUESTS, Ordering::Relaxed);
                }
                run_request_isolated(|| {
                    if i == 4 {
                        panic!("simulated worker panic");
                    }
                    handle_request(req, &backend_worker, port, &active_api);
                });
            }
        });

        let bad_host =
            send_raw("GET / HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n");
        assert!(bad_host.starts_with("HTTP/1.1 403 "));

        let long_path = format!(
            "/api/search?address={}",
            "a".repeat(MAX_REQUEST_TARGET_BYTES)
        );
        let too_long = send_raw(&format!(
            "GET {long_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ));
        assert!(too_long.starts_with("HTTP/1.1 414 "));

        let bad_origin = send_raw(&format!(
            "GET /api/search HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://evil.example\r\nConnection: close\r\n\r\n"
        ));
        assert!(bad_origin.starts_with("HTTP/1.1 403 "));

        let curl_api = send_raw(&format!(
            "GET /api/search HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ));
        assert!(curl_api.starts_with("HTTP/1.1 400 "));
        assert!(curl_api.contains("Cache-Control: no-store"));

        let panicked = send_raw(&format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ));
        assert!(panicked.starts_with("HTTP/1.1 500 "));
        assert!(!panicked.contains("simulated worker panic"));

        let recovered = send_raw(&format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ));
        assert!(recovered.starts_with("HTTP/1.1 200 "));
        assert!(recovered.contains("X-Frame-Options: DENY"));

        let busy = send_raw(&format!(
            "GET /api/sigungus HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ));
        assert!(busy.starts_with("HTTP/1.1 503 "));
        assert!(busy.contains("Content-Type: application/json"));
        let page_during_lookup = send_raw(&format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ));
        assert!(page_during_lookup.starts_with("HTTP/1.1 200 "));

        worker.join().unwrap();
    }

    #[test]
    fn api_capacity_is_released_when_a_request_unwinds() {
        let active_api = AtomicUsize::new(0);
        let _permits: Vec<_> = (1..MAX_CONCURRENT_API_REQUESTS)
            .map(|_| ApiPermit::acquire(&active_api).unwrap())
            .collect();
        let permit = ApiPermit::acquire(&active_api).unwrap();
        assert!(ApiPermit::acquire(&active_api).is_none());
        run_request_isolated(move || {
            let _permit = permit;
            panic!("simulated request panic");
        });
        assert_eq!(
            active_api.load(Ordering::Relaxed),
            MAX_CONCURRENT_API_REQUESTS - 1
        );
        assert!(ApiPermit::acquire(&active_api).is_some());
    }
    #[test]
    fn json_params_override_query_and_bound_body() {
        let mut p = parse_query("limit=10&month=4");
        merge_json_body(
            &mut p,
            br#"{"limit":20,"only2027":true,"filters":["a","b",3],"month":null}"#.as_slice(),
        )
        .unwrap();
        assert_eq!(
            [&p["limit"], &p["only2027"], &p["filters"], &p["month"]].map(String::as_str),
            ["20", "true", "a,b,3", "4"]
        );
        assert_eq!(
            post_params(b"filters=a&filters=b&q=a+b".as_slice(), false).unwrap()["filters"],
            "a,b"
        );
        assert!(post_params(vec![32; 32769].as_slice(), false).is_err());
        assert!(post_params(b"".as_slice(), true).is_err());
        assert!(merge_json_body(&mut p, b"[]".as_slice()).is_err());
        assert_eq!(
            post_params(vec![32; 32769].as_slice(), true).unwrap_err(),
            "요청 본문이 너무 큽니다."
        );
    }

    #[test]
    fn port_80_origin_and_strict_post_content_type_are_enforced() {
        assert!(validate_api_origin(
            &[
                hdr("Origin", "http://127.0.0.1"),
                hdr("Referer", "http://127.0.0.1/compare?tab=portfolio"),
            ],
            "127.0.0.1:80"
        ));
        assert!(validate_api_origin(
            &[
                hdr("Origin", "http://localhost"),
                hdr("Referer", "http://localhost/"),
            ],
            "localhost:80"
        ));
        assert!(!validate_api_origin(
            &[hdr("Origin", "http://127.0.0.1:8080")],
            "127.0.0.1:80"
        ));
        assert!(!validate_api_origin(
            &[hdr("Origin", "http://localhost")],
            "127.0.0.1:80"
        ));

        let server = Server::http(loopback_bind_addr(0)).unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let backend = Arc::new(Backend::new(KakaoKey::from_option(None)));
        let server_worker = server;
        let worker = thread::spawn(move || {
            let active_api = AtomicUsize::new(0);
            for _ in 0..5 {
                let req = server_worker.recv().unwrap();
                handle_request(req, &backend, port, &active_api);
            }
        });
        let send_post = |headers: &str, body: &str| -> String {
            let mut stream = TcpStream::connect(loopback_bind_addr(port)).unwrap();
            let raw = format!(
                "POST /api/search HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(raw.as_bytes()).unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            resp
        };

        let no_ct = send_post("", "{}");
        assert!(no_ct.starts_with("HTTP/1.1 400 "));
        let text_ct = send_post("Content-Type: text/plain\r\n", "{}");
        assert!(text_ct.starts_with("HTTP/1.1 400 "));
        let dup_ct = send_post(
            "Content-Type: application/json\r\nContent-Type: application/json\r\n",
            "{}",
        );
        assert!(dup_ct.starts_with("HTTP/1.1 400 "));
        let json_charset = send_post("Content-Type: application/json; charset=utf-8\r\n", "{}");
        assert!(json_charset.starts_with("HTTP/1.1 400 "));
        assert!(json_charset.contains("address 파라미터가 필요합니다"));
        let form_ct = send_post(
            "Content-Type: application/x-www-form-urlencoded; charset=UTF-8\r\n",
            "sigungu=11680",
        );
        assert!(form_ct.starts_with("HTTP/1.1 400 "));
        assert!(form_ct.contains("address 파라미터가 필요합니다"));
        worker.join().unwrap();
    }

    #[test]
    fn strict_same_origin_bool_env_and_content_length_guard() {
        assert_eq!(parse_bool_env("FLAG", None), Ok(false));
        assert_eq!(parse_bool_env("FLAG", Some("  ")), Ok(false));
        assert_eq!(parse_bool_env("FLAG", Some("0")), Ok(false));
        assert_eq!(parse_bool_env("FLAG", Some("FALSE")), Ok(false));
        assert_eq!(parse_bool_env("FLAG", Some("1")), Ok(true));
        assert_eq!(parse_bool_env("FLAG", Some(" True ")), Ok(true));
        assert_eq!(
            parse_bool_env("NO_FALLBACK_PROXY", Some("yes")),
            Err("invalid NO_FALLBACK_PROXY".to_string())
        );

        assert!(
            public_upstream_error("기준 주소 조회 실패: fallback_proxy_disabled")
                .contains("외부 폴백 프록시가 비활성화")
        );

        let host = "127.0.0.1:8770";
        assert!(!validate_api_origin_policy(&[], host, true));
        assert!(!validate_api_origin_policy(
            &[hdr("Sec-Fetch-Site", "none")],
            host,
            true
        ));
        assert!(validate_api_origin_policy(
            &[hdr("Sec-Fetch-Site", "same-origin")],
            host,
            true
        ));
        assert!(validate_api_origin_policy(
            &[hdr("Origin", "http://127.0.0.1:8770")],
            host,
            true
        ));
        assert!(validate_api_origin_policy(
            &[hdr("Referer", "http://127.0.0.1:8770/compare")],
            host,
            true
        ));

        let server = Server::http(loopback_bind_addr(0)).unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let backend = Arc::new(Backend::with_options(KakaoKey::from_option(None), false));
        let worker = thread::spawn(move || {
            let active_api = AtomicUsize::new(0);
            for _ in 0..2 {
                let req = server.recv().unwrap();
                handle_request_with_policy(req, &backend, port, &active_api, true);
            }
        });

        let mut unauthenticated = TcpStream::connect(loopback_bind_addr(port)).unwrap();
        unauthenticated
            .write_all(
                format!(
                    "GET /api/sigungus HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        let mut unauth_resp = String::new();
        unauthenticated.read_to_string(&mut unauth_resp).unwrap();
        assert!(unauth_resp.starts_with("HTTP/1.1 403 "));

        let mut oversized = TcpStream::connect(loopback_bind_addr(port)).unwrap();
        oversized
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        oversized
            .write_all(
                format!(
                    "POST /api/search HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 40000\r\nConnection: close\r\n\r\n{{}}"
                )
                .as_bytes(),
            )
            .unwrap();
        let mut oversized_resp = String::new();
        let mut buf = [0u8; 1024];
        while !oversized_resp.contains("요청 본문이 너무 큽니다.") {
            let n = oversized.read(&mut buf).unwrap();
            assert!(
                n > 0,
                "unexpected EOF before 400 response: {oversized_resp}"
            );
            oversized_resp.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        assert!(oversized_resp.starts_with("HTTP/1.1 400 "));
        assert!(oversized_resp.contains("요청 본문이 너무 큽니다."));
        drop(oversized);

        worker.join().unwrap();
    }

    #[test]
    fn institution_catalog_route_validates_sigungu_on_get_and_post() {
        let server = Server::http(loopback_bind_addr(0)).unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let worker = thread::spawn(move || {
            let backend = Backend::new(KakaoKey::from_option(None));
            let active_api = AtomicUsize::new(0);
            for _ in 0..2 {
                let req = server.recv().unwrap();
                handle_request_with_policy(req, &backend, port, &active_api, true);
            }
        });

        for raw_req in [
            format!(
                "GET /api/institution-catalog?sigungu=0 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            ),
            format!(
                "POST /api/institution-catalog HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{{\"sigungu\":0}}"
            ),
        ] {
            let mut stream = TcpStream::connect(loopback_bind_addr(port)).unwrap();
            stream.write_all(raw_req.as_bytes()).unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            assert!(resp.starts_with("HTTP/1.1 400 "), "{resp}");
            assert!(resp.contains("유효한 sigungu 코드가 필요합니다."), "{resp}");
            assert!(resp.contains("Cache-Control: no-store"), "{resp}");
        }

        worker.join().unwrap();
    }
}
