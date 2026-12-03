mod commute_zone;
mod competition;
mod portfolio;
mod route_detail;
mod service;

use std::collections::HashMap;
use std::io::{Cursor, Empty, Read};
use std::net::{Ipv4Addr, SocketAddr};
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::thread;

use serde_json::json;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use service::{percent_decode, Backend, KakaoKey, ProfileFilter, SearchError};

const DEFAULT_PORT: u16 = 8770;
const MAX_REQUEST_TARGET_BYTES: usize = 4096;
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

fn loopback_bind_addr(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn main() {
    panic::set_hook(Box::new(|_| eprintln!("application panic")));

    let port = load_port().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });
    let bind_addr = loopback_bind_addr(port);

    let kakao_key = KakaoKey::load();
    let backend = Arc::new(Backend::new(kakao_key));

    let server = Server::http(bind_addr).unwrap_or_else(|e| {
        eprintln!("failed to bind {bind_addr}: {e}");
        std::process::exit(1);
    });
    let bound_port = server
        .server_addr()
        .to_ip()
        .map(|addr| addr.port())
        .unwrap_or(port);
    eprintln!("gongikmap listening on http://127.0.0.1:{bound_port}");

    let server = Arc::new(server);
    thread::scope(|scope| {
        for _ in 0..8 {
            let server = Arc::clone(&server);
            let backend = Arc::clone(&backend);
            scope.spawn(move || {
                while let Ok(request) = server.recv() {
                    run_request_isolated(|| handle_request(request, &backend, bound_port));
                }
            });
        }
    });
}

fn run_request_isolated(f: impl FnOnce()) {
    let _ = panic::catch_unwind(AssertUnwindSafe(f));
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

fn validate_api_origin(headers: &[Header], validated_host: &str) -> bool {
    let mut fetch_sites = headers
        .iter()
        .filter(|h| h.field.equiv("Sec-Fetch-Site"))
        .map(|h| h.value.as_str());
    if fetch_sites.any(|v| !matches!(v, "same-origin" | "none")) {
        return false;
    }

    let expected = format!("http://{validated_host}");
    let mut origins = headers.iter().filter(|h| h.field.equiv("Origin"));
    if origins.next().is_some_and(|h| h.value.as_str() != expected) || origins.next().is_some() {
        return false;
    }
    let mut referers = headers.iter().filter(|h| h.field.equiv("Referer"));
    let same_origin = referers.next().is_none_or(|h| {
        h.value
            .as_str()
            .strip_prefix(&expected)
            .is_some_and(|path| path.is_empty() || path.starts_with(['/', '?', '#']))
    });
    same_origin && referers.next().is_none()
}

fn is_request_target_too_long(url: &str) -> bool {
    url.len() > MAX_REQUEST_TARGET_BYTES
}

fn public_upstream_error(raw: &str) -> &'static str {
    if raw.starts_with("기준 주소 조회 실패") {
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

fn handle_request(mut request: Request, backend: &Backend, port: u16) {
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

    if path.starts_with("/api/") && !validate_api_origin(request.headers(), &validated_host) {
        return respond_json(request, 403, &json!({ "error": "Forbidden" }));
    }
    if !(*request.method() == Method::Get
        || (*request.method() == Method::Post
            && matches!(
                path,
                "/api/search"
                    | "/api/competition"
                    | "/api/commute-zone"
                    | "/api/route-detail"
                    | "/api/portfolio"
                    | "/api/compare"
            )))
    {
        return respond_json(request, 405, &json!({"error":"Method not allowed"}));
    }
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
        let form = request.headers().iter().any(|header| {
            header.field.equiv("Content-Type")
                && header.value.as_str().split(';').next().is_some_and(|v| {
                    v.trim()
                        .eq_ignore_ascii_case("application/x-www-form-urlencoded")
                })
        });
        params.extend(post_params(request.as_reader(), !form)?);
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
        .take(32769)
        .read_to_end(&mut bytes)
        .map_err(|_| "요청 본문을 읽을 수 없습니다.")?;
    if bytes.len() > 32768 {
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
    let mut resp = Response::from_data(embedded);
    add_header(&mut resp, "Content-Type", content_type);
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
    let mut resp = Response::from_data(body).with_status_code(StatusCode(status));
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
        assert_eq!(header_value(html.headers(), "Cache-Control"), None);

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
        assert_eq!(header_value(js.headers(), "Cache-Control"), None);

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
            public_upstream_error("기관 목록 조회 실패: io: connection refused"),
            "기관 목록 조회 실패"
        );
        assert_eq!(
            public_upstream_error("모집 자료 조회 실패: http status: 500"),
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
            for i in 0..6 {
                let req = server_worker.recv().unwrap();
                run_request_isolated(|| {
                    if i == 4 {
                        panic!("simulated worker panic");
                    }
                    handle_request(req, &backend_worker, port);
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

        worker.join().unwrap();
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
}
