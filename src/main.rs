mod commute_zone;
mod competition;
mod portfolio;
mod route_detail;
mod service;

use std::collections::HashMap;
use std::fs;
use std::io::Read;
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
            scope.spawn(move || {
                while let Ok(request) = server.recv() {
                    handle_request(request, &backend);
                }
            });
        }
    });
}

fn handle_request(mut request: Request, backend: &Backend) {
    let raw_url = request.url().to_string();
    let (path, query_str) = match raw_url.split_once('?') {
        Some((p, q)) => (p, q),
        None => (raw_url.as_str(), ""),
    };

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
            "web/portfolio_compare.js",
            include_bytes!("../web/portfolio_compare.js"),
            "application/javascript; charset=utf-8",
        ),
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
            Err(e) => respond_json(
                request,
                502,
                &json!({ "error": format!("자치구 목록 조회 실패: {e}") }),
            ),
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
        Err(SearchError::Upstream(msg)) => respond_json(request, 502, &json!({ "error": msg })),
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
    resp.add_header(Header::from_bytes("Cache-Control", "no-store").unwrap());
    if let Ok(header) = Header::from_bytes("Content-Type", "application/json; charset=utf-8") {
        resp.add_header(header);
    }
    let _ = request.respond(resp);
}

#[cfg(test)]
mod tests {
    use super::*;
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
