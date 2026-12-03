use std::collections::HashMap;

use serde::Serialize;
use serde_json::Value;

use crate::commute_zone::{fetch_slots, required_address};
use crate::service::{
    clean_geocode_address, haversine_m, round_1dp, Backend, CarRoute, GeocodedPoint, SearchError,
    TransitRoute, TRANSIT_REASON_KEY_MISSING, TRANSIT_REASON_NO_ROUTE,
    TRANSIT_REASON_UPSTREAM_ERROR,
};

pub(crate) fn workplace_note(address: &str) -> Option<&str> {
    address
        .split_once('*')
        .map(|(_, n)| n.trim())
        .filter(|n| !n.is_empty())
}

pub(crate) fn car_url(origin: [f64; 2], dest: [f64; 2]) -> String {
    format!("https://k-skill-proxy.nomadamas.org/v1/kakao-mobility/directions?origin={},{}&destination={},{}", origin[0], origin[1], dest[0], dest[1])
}

pub(crate) fn geocode_origin(
    backend: &Backend,
    address: &str,
) -> Result<GeocodedPoint, SearchError> {
    backend
        .geocode(address)
        .map_err(|_| SearchError::Upstream("출발지 주소 조회에 실패했습니다.".into()))?
        .ok_or_else(|| SearchError::BadRequest("출발지 주소를 찾을 수 없습니다.".into()))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VehicleInfo {
    name: String,
    vehicle_type: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TransitStep {
    step_type: String,
    mode_label: &'static str,
    guidance: String,
    distance_m: Option<i64>,
    minutes: Option<f64>,
    vehicles: Vec<VehicleInfo>,
    start_stop: Option<String>,
    end_stop: Option<String>,
    stop_count: usize,
    stops: Vec<String>,
    path_points: Vec<[f64; 2]>,
}

#[derive(Serialize)]
pub(crate) struct TransitDetail {
    #[serde(flatten)]
    summary: TransitRoute,
    steps: Vec<TransitStep>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CarGuideStep {
    name: String,
    guidance: String,
    distance_m: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CarDetail {
    #[serde(flatten)]
    summary: CarRoute,
    guides: Vec<CarGuideStep>,
    path_points: Vec<[f64; 2]>,
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn label(v: &Value) -> &str {
    v.as_str().unwrap_or_default().trim()
}

fn positive_or_zero(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite() && *n >= 0.0)
}

fn point(pair: &[Value]) -> Option<[f64; 2]> {
    let [x, y] = pair else { return None };
    let (x, y) = (x.as_f64()?, y.as_f64()?);
    ((120.0..=135.0).contains(&x) && (30.0..=45.0).contains(&y)).then_some([x, y])
}

fn sample(points: Vec<[f64; 2]>, limit: usize) -> Vec<[f64; 2]> {
    if points.len() <= limit {
        return points;
    }
    (0..limit)
        .map(|i| points[i * (points.len() - 1) / (limit - 1)])
        .collect()
}

pub(crate) fn parse_publictraffic_detail(
    body: &str,
) -> Result<Option<TransitDetail>, serde_json::Error> {
    let data: Value = serde_json::from_str(body)?;
    if data["status"].as_str().is_some_and(|s| s != "OK") {
        return Ok(None);
    }
    let Some((seconds, route)) = list(&data["routes"])
        .iter()
        .filter_map(|route| Some((positive_or_zero(&route["properties"]["totalTime"])?, route)))
        .min_by(|a, b| a.0.total_cmp(&b.0))
    else {
        return Ok(None);
    };
    let p = &route["properties"];
    let fare = &p["fare"];
    let summary = TransitRoute {
        minutes: round_1dp(seconds / 60.0),
        mode: label(&p["type"]).into(),
        fare: fare["value"]
            .as_i64()
            .or_else(|| fare["min"].as_i64())
            .unwrap_or_default(),
        transfers: p["transfers"].as_i64().unwrap_or_default(),
    };
    let steps = list(&route["steps"])
        .iter()
        .map(|step| {
            let p = &step["properties"];
            let stops: Vec<_> = list(&p["stops"])
                .iter()
                .map(|s| label(&s["name"]))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            let step_type = label(&p["type"]);
            TransitStep {
                step_type: step_type.into(),
                mode_label: match step_type {
                    "WALKING" => "도보",
                    "SUBWAY" => "지하철",
                    "BUS" => "버스",
                    _ => "기타",
                },
                guidance: label(&p["guidance"]).into(),
                distance_m: positive_or_zero(&p["distance"]).map(|n| n.round() as i64),
                minutes: positive_or_zero(&p["time"]).map(|n| round_1dp(n / 60.0)),
                vehicles: list(&p["vehicles"])
                    .iter()
                    .map(|v| VehicleInfo {
                        name: label(&v["name"]).into(),
                        vehicle_type: label(v.get("vehicleType").unwrap_or(&v["type"])).into(),
                    })
                    .collect(),
                start_stop: stops.first().cloned(),
                end_stop: stops.last().cloned(),
                stop_count: stops.len(),
                stops,
                path_points: sample(
                    list(&step["path"]["points"])
                        .iter()
                        .filter_map(|v| point(list(v)))
                        .collect(),
                    250,
                ),
            }
        })
        .collect();
    Ok(Some(TransitDetail { summary, steps }))
}

pub(crate) fn parse_car_detail(body: &str) -> Result<Option<CarDetail>, serde_json::Error> {
    let data: Value = serde_json::from_str(body)?;
    let route = &data["routes"][0];
    if route["result_code"].as_i64().is_some_and(|c| c != 0) {
        return Ok(None);
    }
    let (Some(seconds), Some(meters)) = (
        positive_or_zero(&route["summary"]["duration"]),
        positive_or_zero(&route["summary"]["distance"]),
    ) else {
        return Ok(None);
    };
    let summary = CarRoute {
        minutes: round_1dp(seconds / 60.0),
        km: (meters / 10.0).round() / 100.0,
    };
    let mut guides = Vec::new();
    let mut points = Vec::new();
    for section in list(&route["sections"]) {
        guides.extend(list(&section["guides"]).iter().map(|g| CarGuideStep {
            name: label(&g["name"]).into(),
            guidance: label(&g["guidance"]).into(),
            distance_m: positive_or_zero(&g["distance"]).map(|n| n.round() as i64),
        }));
        for road in list(&section["roads"]) {
            points.extend(list(&road["vertexes"]).chunks(2).filter_map(point));
        }
    }
    Ok(Some(CarDetail {
        summary,
        guides,
        path_points: sample(points, 400),
    }))
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct Destination {
    code: Option<u64>,
    name: String,
    #[serde(rename = "type")]
    inst_type: String,
    address: String,
    workplace_note: Option<String>,
    is_hq_address: bool,
    x: Option<f64>,
    y: Option<f64>,
}

struct Request<'a> {
    address: &'a str,
    sigungu: Option<u32>,
    dest: Destination,
}

fn parse_request(p: &HashMap<String, String>) -> Result<Request<'_>, SearchError> {
    let address = required_address(p)?;
    let code = p
        .get("code")
        .map(|v| {
            v.trim()
                .parse::<u64>()
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| SearchError::BadRequest("유효한 기관 코드가 필요합니다.".into()))
        })
        .transpose()?;
    let sigungu = p
        .get("sigungu")
        .map(|v| {
            v.trim()
                .parse::<u32>()
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| SearchError::BadRequest("유효한 시·군·구 코드가 필요합니다.".into()))
        })
        .transpose()?;
    let inst_address = p.get("instAddress").map(|s| s.trim()).unwrap_or_default();
    if inst_address.is_empty() && (code.is_none() || sigungu.is_none()) {
        return Err(SearchError::BadRequest(
            "기관 주소 또는 시·군·구와 기관 코드가 필요합니다.".into(),
        ));
    }
    Ok(Request {
        address,
        sigungu,
        dest: Destination {
            code,
            name: p.get("name").cloned().unwrap_or_default(),
            address: inst_address.into(),
            workplace_note: p
                .get("workplaceNote")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            ..Default::default()
        },
    })
}

#[derive(Serialize)]
struct Origin {
    label: String,
    x: f64,
    y: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RouteDetailResponse {
    origin: Origin,
    destination: Destination,
    unlocated: bool,
    reason: Option<String>,
    straight_distance_m: Option<i64>,
    transit: Option<TransitDetail>,
    transit_reason: Option<&'static str>,
    car: Option<CarDetail>,
    car_reason: Option<&'static str>,
}

fn route_result<T>(result: Result<Option<T>, ()>) -> (Option<T>, Option<&'static str>) {
    match result {
        Ok(Some(v)) => (Some(v), None),
        Ok(None) => (None, Some(TRANSIT_REASON_NO_ROUTE)),
        Err(()) => (None, Some(TRANSIT_REASON_UPSTREAM_ERROR)),
    }
}

pub(crate) fn detail(
    backend: &Backend,
    has_key: bool,
    params: &HashMap<String, String>,
) -> Result<RouteDetailResponse, SearchError> {
    let Request {
        address,
        sigungu,
        mut dest,
    } = parse_request(params)?;
    if dest.address.is_empty() {
        let district = sigungu.unwrap();
        let code = dest.code.unwrap();
        let list = backend.fetch_institutions(district);
        let lookup_failed = list.is_err();
        let mut inst = list
            .unwrap_or_default()
            .into_iter()
            .find(|i| i.institution_code == code);
        if inst
            .as_ref()
            .is_none_or(|i| i.address.as_deref().unwrap_or_default().trim().is_empty())
        {
            let fallback = fetch_slots(backend, district)?;
            if let Some(i) = fallback
                .into_iter()
                .filter_map(|s| s.institution)
                .find(|i| i.institution_code == code)
            {
                inst = Some(i);
            }
        }
        let inst = inst.ok_or_else(|| {
            if lookup_failed {
                SearchError::Upstream("기관 목록을 확인할 수 없습니다.".into())
            } else {
                SearchError::BadRequest("시·군·구에서 기관을 찾을 수 없습니다.".into())
            }
        })?;
        dest.name = inst.name;
        dest.inst_type = inst.inst_type;
        dest.address = inst.address.unwrap_or_default();
    }
    dest.workplace_note = workplace_note(&dest.address)
        .map(str::to_owned)
        .or(dest.workplace_note);
    let pt = geocode_origin(backend, address)?;
    let origin = Origin {
        label: pt.address,
        x: pt.x,
        y: pt.y,
    };
    let clean = clean_geocode_address(&dest.address);
    let dest_point = backend.geocode(clean);
    let mut response = RouteDetailResponse {
        origin,
        destination: dest,
        unlocated: true,
        reason: None,
        straight_distance_m: None,
        transit: None,
        transit_reason: None,
        car: None,
        car_reason: None,
    };
    let dest_point = match dest_point {
        Ok(Some(point)) => point,
        result => {
            response.reason = Some(
                if result.is_err() {
                    "기관 위치 조회에 실패했습니다."
                } else {
                    "확인할 수 있는 근무지 주소가 없습니다."
                }
                .into(),
            );
            return Ok(response);
        }
    };
    let (dx, dy) = (dest_point.x, dest_point.y);
    response.destination.is_hq_address = response.destination.workplace_note.is_some();
    response.destination.x = Some(dx);
    response.destination.y = Some(dy);
    response.unlocated = false;
    response.straight_distance_m = Some(haversine_m(pt.y, pt.x, dy, dx).round() as i64);
    if has_key {
        let url = format!("https://dapi.kakao.com/v2/routing/publictraffic?start_x={}&start_y={}&end_x={dx}&end_y={dy}", pt.x, pt.y);
        (response.transit, response.transit_reason) = route_result(
            backend
                .get_text_with_retry(&url, true)
                .map_err(|_| ())
                .and_then(|s| parse_publictraffic_detail(&s).map_err(|_| ())),
        );
    } else {
        response.transit_reason = Some(TRANSIT_REASON_KEY_MISSING);
    }
    (response.car, response.car_reason) = route_result(
        backend
            .get_text_with_retry(&car_url([pt.x, pt.y], [dx, dy]), false)
            .map_err(|_| ())
            .and_then(|s| parse_car_detail(&s).map_err(|_| ())),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn get_and_post_need_origin_and_destination() {
        for query in [
            "address=x",
            "address=x&code=3",
            "address=x&sigungu=1",
            "address=x&instAddress=%20",
            "address=x&sigungu=0&code=3",
            "address=x&sigungu=1&code=abc",
            "instAddress=A",
        ] {
            let p = crate::parse_query(query);
            assert!(
                matches!(parse_request(&p), Err(SearchError::BadRequest(_))),
                "{query}"
            );
            let body = serde_json::to_vec(&p).unwrap();
            let json = crate::commute_zone::read_params(&mut &body[..]).unwrap();
            assert!(matches!(
                parse_request(&json),
                Err(SearchError::BadRequest(_))
            ));
        }
        let p = crate::parse_query("address=x&sigungu=11680&code=30000556");
        assert_eq!(parse_request(&p).unwrap().dest.code, Some(30000556));
        let p = crate::parse_query("address=x&instAddress=%20A%20&name=office");
        assert_eq!(parse_request(&p).unwrap().dest.address, "A");
    }

    #[test]
    fn fastest_route_steps_stops_and_real_geometry() {
        let mut points = vec![json!([0, 0]), json!([128, 46]), json!([127])];
        points.extend((0..501).map(|i| json!([127.0 + f64::from(i) / 10000.0, 37.5])));
        let body = json!({"status":"OK", "routes":[
        {"properties":{"totalTime":-5}}, {"properties":{"totalTime":400}},
        {"properties":{"totalTime":61,"fare":{"min":1500},"transfers":1},"steps":[
          {"properties":{"type":"BUS","guidance":"401 승차","time":40,"distance":123.8,
           "vehicles":[{"name":"401","type":"간선"}],"stops":[{"name":"  A "},{"name":" "},{"name":"B"}]},"path":{"points":points}},
          {"properties":{"type":"WALKING"}},{"properties":{"type":"SUBWAY"},"path":{"points":[]}}
        ]}]});
        let r = parse_publictraffic_detail(&body.to_string())
            .unwrap()
            .unwrap();
        assert_eq!(
            (r.summary.minutes, r.summary.transfers, r.summary.fare),
            (1.0, 1, 1500)
        );
        let s = &r.steps[0];
        assert_eq!(
            (s.mode_label, s.guidance.as_str(), s.distance_m, s.minutes),
            ("버스", "401 승차", Some(124), Some(0.7))
        );
        assert_eq!(
            (
                s.vehicles[0].name.as_str(),
                s.vehicles[0].vehicle_type.as_str()
            ),
            ("401", "간선")
        );
        assert_eq!(
            (s.start_stop.as_deref(), s.end_stop.as_deref(), s.stop_count),
            (Some("A"), Some("B"), 2)
        );
        assert_eq!(s.path_points.len(), 250);
        assert_eq!(s.path_points[0], [127.0, 37.5]);
        assert_eq!(s.path_points[249], [127.05, 37.5]);
        assert!(s
            .path_points
            .iter()
            .all(|p| p[0] >= 127.0 && p[0] <= 127.05));
        assert_eq!(
            (r.steps[1].mode_label, r.steps[2].mode_label),
            ("도보", "지하철")
        );
        assert!(r.steps[1..].iter().all(|s| s.path_points.is_empty()));
        assert!(
            parse_publictraffic_detail(r#"{"routes":[{"properties":{"totalTime":-1}}]}"#)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn car_sections_guides_and_geometry() {
        let mut vertices = vec![0.0, 0.0];
        for i in 0..500 {
            vertices.extend([127.0 + f64::from(i) / 1000.0, 37.5]);
        }
        vertices.push(5.0);
        let body = json!({"routes":[{"result_code":0,"summary":{"distance":1235,"duration":90},"sections":[
            {"roads":[{"vertexes":vertices}],"guides":[{"name":"선릉역","guidance":"좌회전","distance":25}]},
            {"roads":[{"vertexes":[127.5,37.5]}]}
        ]}]});
        let r = parse_car_detail(&body.to_string()).unwrap().unwrap();
        assert_eq!((r.summary.minutes, r.summary.km), (1.5, 1.24));
        assert_eq!(
            (
                r.guides[0].name.as_str(),
                r.guides[0].guidance.as_str(),
                r.guides[0].distance_m
            ),
            ("선릉역", "좌회전", Some(25))
        );
        assert_eq!(r.path_points.len(), 400);
        assert_eq!(r.path_points[0], [127.0, 37.5]);
        assert_eq!(r.path_points[399], [127.5, 37.5]);
        let summary_only = r#"{"routes":[{"summary":{"distance":100,"duration":60}}]}"#;
        assert!(parse_car_detail(summary_only)
            .unwrap()
            .unwrap()
            .path_points
            .is_empty());
        assert!(parse_car_detail(r#"{"routes":[{"result_code":103}]}"#)
            .unwrap()
            .is_none());
    }
}
