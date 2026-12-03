mod commute_zone;
mod competition;
mod route_detail;
mod service;

use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::thread;

use serde_json::json;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use service::{percent_decode, Backend, KakaoKey, ProfileFilter, SearchError};

fn main() {
    let host = std::env::var("HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port = std::env::var("PORT").unwrap_or_else(|_| "8770".to_string());
    let bind_addr = format!("{host}:{port}");

    let kakao_key = KakaoKey::load();
    let zone_routes = commute_zone::RouteCache::new(kakao_key.as_str().is_some());
    let backend = Arc::new(Backend::new(kakao_key));

    let server = Server::http(&bind_addr).unwrap_or_else(|e| {
        eprintln!("failed to bind {bind_addr}: {e}");
        std::process::exit(1);
    });
    eprintln!("gongikmap listening on http://{bind_addr}");

    let server = Arc::new(server);
    thread::scope(|scope| {
        for _ in 0..8 {
            let server = Arc::clone(&server);
            let backend = Arc::clone(&backend);
            let zone_routes = &zone_routes;
            scope.spawn(move || {
                while let Ok(request) = server.recv() {
                    handle_request(request, &backend, zone_routes);
                }
            });
        }
    });
}

fn handle_request(mut request: Request, backend: &Backend, routes: &commute_zone::RouteCache) {
    let raw_url = request.url().to_string();
    let (path, query_str) = match raw_url.split_once('?') {
        Some((p, q)) => (p, q),
        None => (raw_url.as_str(), ""),
    };

    match path {
        "/api/commute-zone" | "/api/route-detail" => {
            let params = match request.method() {
                Method::Get => Ok(parse_query(query_str)),
                Method::Post => commute_zone::read_params(request.as_reader()),
                _ => return respond_json(request, 405, &json!({ "error": "Method not allowed" })),
            };
            if path == "/api/commute-zone" {
                respond_result(
                    request,
                    params.and_then(|p| commute_zone::search(backend, routes, &p)),
                );
            } else {
                respond_result(
                    request,
                    params.and_then(|p| route_detail::detail(backend, routes.has_transit_key, &p)),
                );
            }
        }
        _ if *request.method() != Method::Get => {
            respond_json(request, 405, &json!({ "error": "Method not allowed" }));
        }
        "/zone_map.js" => serve_static(
            request,
            "web/zone_map.js",
            include_bytes!("../web/zone_map.js"),
            "application/javascript; charset=utf-8",
        ),
        "/" | "/index.html" => serve_static(
            request,
            "web/index.html",
            include_bytes!("../web/index.html"),
            "text/html; charset=utf-8",
        ),
        "/app.js" => serve_static(
            request,
            "web/app.js",
            include_bytes!("../web/app.js"),
            "application/javascript; charset=utf-8",
        ),
        "/style.css" => serve_static(
            request,
            "web/style.css",
            include_bytes!("../web/style.css"),
            "text/css; charset=utf-8",
        ),
        "/favicon.ico" => {
            let _ = request.respond(Response::empty(204));
        }
        "/competition.js" => serve_static(
            request,
            "web/competition.js",
            include_bytes!("../web/competition.js"),
            "application/javascript; charset=utf-8",
        ),
        "/api/competition" => respond_result(
            request,
            competition::competition(backend, &parse_query(query_str)),
        ),
        "/api/institution-history" => respond_result(
            request,
            competition::history(backend, &parse_query(query_str)),
        ),
        "/api/sigungus" => match backend.fetch_sigungus() {
            Ok(resp) => respond_json(request, 200, &resp),
            Err(e) => respond_json(
                request,
                502,
                &json!({ "error": format!("자치구 목록 조회 실패: {e}") }),
            ),
        },
        "/api/search" => {
            let params = parse_query(query_str);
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

            respond_result(
                request,
                backend.search(address, sigungu_code, limit, &filters, only_2027),
            );
        }
        _ => respond_json(request, 404, &json!({ "error": "Not found" })),
    }
}

fn respond_result<T: serde::Serialize>(request: Request, result: Result<T, SearchError>) {
    match result {
        Ok(resp) => respond_json(request, 200, &resp),
        Err(SearchError::BadRequest(msg)) => respond_json(request, 400, &json!({ "error": msg })),
        Err(SearchError::Upstream(msg)) => respond_json(request, 502, &json!({ "error": msg })),
    }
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

fn serve_static(request: Request, file_path: &str, embedded: &[u8], content_type: &str) {
    let bytes = match fs::read(file_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => embedded.to_vec(),
        Err(_) => {
            return respond_json(request, 500, &json!({ "error": "Static file read failed" }))
        }
    };
    let mut resp = Response::from_data(bytes);
    if let Ok(header) = Header::from_bytes("Content-Type", content_type) {
        resp.add_header(header);
    }
    let _ = request.respond(resp);
}

fn respond_json<T: serde::Serialize>(request: Request, status: u16, payload: &T) {
    let body = serde_json::to_vec(payload)
        .unwrap_or_else(|_| br#"{"error":"serialization failed"}"#.to_vec());
    let mut resp = Response::from_data(body).with_status_code(StatusCode(status));
    if matches!(
        request.url().split('?').next(),
        Some("/api/commute-zone" | "/api/route-detail")
    ) {
        resp.add_header(Header::from_bytes("Cache-Control", "no-store").unwrap());
    }
    if let Ok(header) = Header::from_bytes("Content-Type", "application/json; charset=utf-8") {
        resp.add_header(header);
    }
    let _ = request.respond(resp);
}
