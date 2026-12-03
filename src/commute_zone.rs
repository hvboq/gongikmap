use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::route_detail::geocode_origin;
use crate::service::{
    aggregate_2027_mob, clean_geocode_address, extract_restrictions, haversine_m, is_restricted_by,
    parallel_map, workplace_note, Backend, CarRoute, GeocodedPoint, MobSlot2027, ProfileFilter,
    RawNextMobSlot, SearchError, TransitRoute, TRANSIT_REASON_KEY_MISSING, TRANSIT_REASON_NO_ROUTE,
    TRANSIT_REASON_UPSTREAM_ERROR,
};

const ROUTE_BUDGET: usize = 36;
const HQ_ROUTE_BUDGET: usize = 10;
const SECONDARY_BUDGET: usize = 24;
type Params = HashMap<String, String>;

pub(crate) fn required_address(params: &Params) -> Result<&str, SearchError> {
    params
        .get("address")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| SearchError::BadRequest("출발지 주소가 필요합니다.".into()))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Transit,
    Car,
}

impl Mode {
    fn secondary(self) -> Self {
        match self {
            Self::Car => Self::Transit,
            Self::Transit => Self::Car,
        }
    }
}

struct Query<'a> {
    address: &'a str,
    sigungus: Vec<u32>,
    mode: Mode,
    max_minutes: u32,
    filters: Vec<ProfileFilter>,
    month: Option<u32>,
    budae: &'a str,
    service_field: &'a str,
}

impl<'a> Query<'a> {
    fn parse(params: &'a Params) -> Result<Self, SearchError> {
        let get = |k: &str| params.get(k).map(|s| s.trim());
        let address = required_address(params)?;
        let mut sigungus = Vec::new();
        let bad_districts =
            || SearchError::BadRequest("서로 다른 시·군·구 코드 1~6개가 필요합니다.".into());
        for part in get("sigungus").unwrap_or("").split(',') {
            let code = part
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(bad_districts)?;
            if sigungus.len() == 6 || sigungus.contains(&code) {
                return Err(bad_districts());
            }
            sigungus.push(code);
        }
        let int = |k: &str, lo, hi| {
            get(k)
                .map(|s| {
                    s.parse::<u32>()
                        .ok()
                        .filter(|n| (lo..=hi).contains(n))
                        .ok_or_else(|| {
                            SearchError::BadRequest(format!(
                                "{k} 값은 {lo}~{hi} 사이의 정수여야 합니다."
                            ))
                        })
                })
                .transpose()
        };
        let mode = match get("mode").unwrap_or("transit") {
            "transit" => Mode::Transit,
            "car" => Mode::Car,
            _ => {
                return Err(SearchError::BadRequest(
                    "교통수단이 올바르지 않습니다.".into(),
                ))
            }
        };
        let budae = get("budae").unwrap_or("all");
        if !matches!(budae, "all" | "nonsan" | "other" | "none") {
            return Err(SearchError::BadRequest(
                "부대 구분이 올바르지 않습니다.".into(),
            ));
        }
        Ok(Self {
            address,
            sigungus,
            mode,
            max_minutes: int("maxMinutes", 15, 120)?.unwrap_or(45),
            filters: ProfileFilter::parse_csv(get("filters").unwrap_or(""))
                .map_err(SearchError::BadRequest)?,
            month: int("month", 1, 12)?,
            budae,
            service_field: get("serviceField").unwrap_or(""),
        })
    }
}

pub(crate) fn fetch_slots(
    backend: &Backend,
    district: u32,
) -> Result<Vec<RawNextMobSlot>, SearchError> {
    backend.fetch_next_mob(district).map_err(|_| {
        SearchError::Upstream(format!(
            "{district} 시·군·구의 소집 계획을 읽을 수 없습니다."
        ))
    })
}

#[derive(Clone, Serialize)]
struct District {
    code: u32,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DistrictSlot {
    sigungu_code: u32,
    sigungu_name: String,
    #[serde(flatten)]
    slot: MobSlot2027,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ZoneItem {
    institution_code: u64,
    sigungu_code: u32,
    sigungu_name: String,
    name: String,
    #[serde(rename = "type")]
    inst_type: String,
    address: String,
    workplace_note: Option<String>,
    is_hq_address: bool,
    restrictions: Vec<String>,
    slots_2027: Vec<DistrictSlot>,
    quota_2027: u32,
    service_fields: Vec<String>,
    service_field_year: Option<u32>,
    point: Option<[f64; 2]>,
    distance_m: Option<i64>,
    transit: Option<TransitRoute>,
    transit_reason: Option<String>,
    car: Option<CarRoute>,
    car_reason: Option<String>,
    budget_skipped: bool,
    reason: Option<&'static str>,
}

impl ZoneItem {
    fn minutes(&self, mode: Mode) -> Option<f64> {
        match mode {
            Mode::Car => self.car.as_ref().map(|r| r.minutes),
            Mode::Transit => self.transit.as_ref().map(|r| r.minutes),
        }
    }
    fn distance_key(&self) -> (Option<i64>, u64) {
        (self.distance_m, self.institution_code)
    }
}

fn eligible(
    districts: Vec<(District, Vec<RawNextMobSlot>)>,
    q: &Query,
) -> (Vec<ZoneItem>, [u32; 12]) {
    let mut items: Vec<ZoneItem> = Vec::new();
    let mut seen = HashMap::<u64, usize>::new();
    let mut months = [0; 12];
    for (d, rows) in districts {
        for (inst, _, slots) in aggregate_2027_mob(rows) {
            if q.filters.iter().any(|&f| is_restricted_by(&inst, f)) {
                continue;
            }
            let mut matches = Vec::new();
            for slot in slots {
                let unit = match slot.budae.as_deref() {
                    None => "none",
                    Some(b) if b.contains("육군훈련소") || b.contains("논산") => "nonsan",
                    _ => "other",
                };
                if q.budae != "all" && q.budae != unit {
                    continue;
                }
                let month = slot
                    .start_date
                    .get(5..7)
                    .and_then(|m| m.parse::<u32>().ok())
                    .filter(|m| (1..=12).contains(m));
                if let Some(m) = month {
                    months[(m - 1) as usize] += slot.vacancy;
                }
                if q.month.is_some() && q.month != month {
                    continue;
                }
                matches.push(DistrictSlot {
                    sigungu_code: d.code,
                    sigungu_name: d.name.clone(),
                    slot,
                });
            }
            if matches.is_empty() {
                continue;
            }
            let idx = seen
                .get(&inst.institution_code)
                .copied()
                .unwrap_or_else(|| {
                    let idx = items.len();
                    if inst.institution_code != 0 {
                        seen.insert(inst.institution_code, idx);
                    }
                    let restrictions = extract_restrictions(&inst);
                    let address = inst.address.unwrap_or_default();
                    let note = workplace_note(&address).map(str::to_owned);
                    items.push(ZoneItem {
                        institution_code: inst.institution_code,
                        sigungu_code: d.code,
                        sigungu_name: d.name.clone(),
                        name: inst.name,
                        inst_type: inst.inst_type,
                        workplace_note: note,
                        address,
                        restrictions,
                        ..Default::default()
                    });
                    idx
                });
            let item = &mut items[idx];
            item.quota_2027 += matches.iter().map(|s| s.slot.vacancy).sum::<u32>();
            item.slots_2027.extend(matches);
        }
    }
    for item in &mut items {
        item.slots_2027
            .sort_by(|a, b| a.slot.start_date.cmp(&b.slot.start_date));
    }
    (items, months)
}

fn attach_fields(backend: &Backend, mut item: ZoneItem) -> ZoneItem {
    if item.institution_code == 0 {
        return item;
    }
    if let Ok(plans) = backend.fetch_year_plans_cached(item.institution_code) {
        item.service_field_year = plans.iter().map(|p| p.year).filter(|y| *y <= 2027).max();
        item.service_fields = plans
            .into_iter()
            .filter(|p| Some(p.year) == item.service_field_year)
            .map(|p| p.service_field_name.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        item.service_fields.sort();
        item.service_fields.dedup();
    }
    item
}

#[derive(Default)]
struct Buckets {
    confirmed: Vec<ZoneItem>,
    hq: Vec<ZoneItem>,
    unlocated: Vec<ZoneItem>,
}

fn locate(
    items: Vec<ZoneItem>,
    origin: &GeocodedPoint,
    coords: &HashMap<String, GeocodedPoint>,
) -> Buckets {
    let mut buckets = Buckets::default();
    for mut item in items {
        if let Some(p) = coords.get(clean_geocode_address(&item.address)) {
            item.point = Some([p.x, p.y]);
            item.distance_m = Some(haversine_m(origin.y, origin.x, p.y, p.x).round() as i64);
            if item.workplace_note.is_some() {
                item.is_hq_address = true;
                buckets.hq.push(item);
            } else {
                buckets.confirmed.push(item);
            }
        } else {
            buckets.unlocated.push(item);
        }
    }
    buckets
}

fn select_routes(
    mut items: Vec<ZoneItem>,
    districts: &[u32],
    reach: i64,
) -> (Vec<ZoneItem>, Vec<ZoneItem>) {
    items.sort_by_key(ZoneItem::distance_key);
    let mut checked = Vec::new();
    let (mut nearby, mut unchecked): (Vec<_>, Vec<_>) = items
        .into_iter()
        .partition(|i| i.distance_m.is_some_and(|d| d <= reach));
    for item in &mut unchecked {
        item.reason = Some("beyond_reach");
    }
    for _ in 0..4 {
        for code in districts {
            if let Some(index) = nearby.iter().position(|i| i.sigungu_code == *code) {
                checked.push(nearby.remove(index));
            }
        }
    }
    for mut i in nearby {
        if checked.len() < ROUTE_BUDGET {
            checked.push(i);
        } else {
            i.budget_skipped = true;
            i.reason = Some("budget_skipped");
            unchecked.push(i);
        }
    }
    (checked, unchecked)
}

fn attach_route(backend: &Backend, mode: Mode, [ox, oy]: [f64; 2], item: &mut ZoneItem) {
    let [dx, dy] = item.point.expect("located routing candidate");
    match mode {
        Mode::Transit => {
            (item.transit, item.transit_reason) = backend.fetch_transit_cached(ox, oy, dx, dy)
        }
        Mode::Car => match backend.fetch_car_cached(ox, oy, dx, dy) {
            Ok(Some(route)) => item.car = Some(route),
            Ok(None) => item.car_reason = Some(TRANSIT_REASON_NO_ROUTE.into()),
            Err(_) => item.car_reason = Some(TRANSIT_REASON_UPSTREAM_ERROR.into()),
        },
    }
}

fn rank(
    checked: Vec<ZoneItem>,
    mode: Mode,
    cutoff: u32,
    unchecked: &mut Vec<ZoneItem>,
) -> (Vec<ZoneItem>, usize) {
    let mut within = Vec::new();
    let mut over = 0;
    for i in checked {
        match i.minutes(mode) {
            Some(m) if m <= f64::from(cutoff) => within.push(i),
            Some(_) => over += 1,
            None => unchecked.push(i),
        }
    }
    let transfers = |i: &ZoneItem| {
        if mode == Mode::Transit {
            i.transit.as_ref().map_or(0, |t| t.transfers)
        } else {
            0
        }
    };
    within.sort_by(|a, b| {
        a.minutes(mode)
            .unwrap()
            .total_cmp(&b.minutes(mode).unwrap())
            .then_with(|| transfers(a).cmp(&transfers(b)))
            .then_with(|| a.distance_key().cmp(&b.distance_key()))
    });
    (within, over)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommuteZoneResponse {
    origin_label: String,
    origin: [f64; 2],
    selected_sigungus: Vec<District>,
    mode: Mode,
    max_minutes: u32,
    candidate_count: usize,
    route_checked_count: usize,
    over_cutoff_count: usize,
    transit_key_missing: bool,
    month_summary_2027: [u32; 12],
    within_cutoff_items: Vec<ZoneItem>,
    hq_items: Vec<ZoneItem>,
    route_unavailable_items: Vec<ZoneItem>,
    unlocated_items: Vec<ZoneItem>,
}

pub(crate) fn search(
    backend: &Backend,
    params: &Params,
) -> Result<CommuteZoneResponse, SearchError> {
    let q = Query::parse(params)?;
    let origin = geocode_origin(backend, q.address)?;
    let labels = backend
        .fetch_sigungus()
        .map(|s| {
            s.items
                .into_iter()
                .map(|i| (i.code, i.name))
                .collect::<HashMap<_, _>>()
        })
        .unwrap_or_default();
    let districts: Vec<_> = q
        .sigungus
        .iter()
        .map(|&code| District {
            code,
            name: labels
                .get(&code)
                .cloned()
                .unwrap_or_else(|| code.to_string()),
        })
        .collect();
    let rows = parallel_map(districts.clone(), |d| {
        fetch_slots(backend, d.code).map(|rows| (d, rows))
    })
    .into_iter()
    .collect::<Result<Vec<_>, _>>()?;
    let (mut items, months) = eligible(rows, &q);
    if !q.service_field.is_empty() {
        items = parallel_map(items, |i| attach_fields(backend, i))
            .into_iter()
            .filter(|i| i.service_fields.iter().any(|f| f.contains(q.service_field)))
            .collect();
    }
    let addresses: HashSet<_> = items
        .iter()
        .map(|i| clean_geocode_address(&i.address))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let coords = parallel_map(addresses.into_iter().collect(), |s| {
        backend.geocode(&s).ok().flatten().map(|p| (s, p))
    })
    .into_iter()
    .flatten()
    .collect();
    let buckets = locate(items, &origin, &coords);
    let candidate_count = buckets.confirmed.len();
    let (checked, mut unavailable) = select_routes(
        buckets.confirmed,
        &q.sigungus,
        i64::from(q.max_minutes) * 1150,
    );
    let route_checked_count = checked.len();
    let o = [origin.x, origin.y];
    let check = |mut i: ZoneItem| {
        attach_route(backend, q.mode, o, &mut i);
        if i.transit_reason.as_deref() == Some(TRANSIT_REASON_KEY_MISSING) {
            attach_route(backend, Mode::Car, o, &mut i);
        }
        i
    };
    let (mut within, over_cutoff_count) = rank(
        parallel_map(checked, check),
        q.mode,
        q.max_minutes,
        &mut unavailable,
    );
    let rest = within.split_off(SECONDARY_BUDGET.min(within.len()));
    within = parallel_map(within, |mut i| {
        attach_route(backend, q.mode.secondary(), o, &mut i);
        if q.service_field.is_empty() {
            attach_fields(backend, i)
        } else {
            i
        }
    });
    within.extend(rest);
    let mut hq = buckets.hq;
    hq.sort_by_key(ZoneItem::distance_key);
    let mut extra_hq = hq.split_off(HQ_ROUTE_BUDGET.min(hq.len()));
    for i in &mut extra_hq {
        i.budget_skipped = true;
        i.reason = Some("budget_skipped");
    }
    let mut hq = parallel_map(hq, check);
    hq.extend(extra_hq);
    Ok(CommuteZoneResponse {
        origin_label: origin.address,
        origin: o,
        selected_sigungus: districts,
        mode: q.mode,
        max_minutes: q.max_minutes,
        candidate_count,
        route_checked_count,
        over_cutoff_count,
        transit_key_missing: !backend.has_kakao_key(),
        month_summary_2027: months,
        within_cutoff_items: within,
        hq_items: hq,
        route_unavailable_items: unavailable,
        unlocated_items: buckets.unlocated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validate_get_and_post() {
        let base = "address=%20Seoul%20&sigungus=1,2";
        let params = crate::parse_query(base);
        let q = Query::parse(&params).unwrap();
        assert_eq!(
            (q.address, q.max_minutes, q.sigungus),
            ("Seoul", 45, vec![1, 2])
        );
        assert!(q.mode == Mode::Transit);
        for key_value in [
            "sigungus=",
            "sigungus=0",
            "sigungus=1,",
            "sigungus=a",
            "sigungus=1,1",
            "sigungus=1,2,3,4,5,6,7",
            "sigungus=4294967296",
            "maxMinutes=14",
            "maxMinutes=121",
            "maxMinutes=30.5",
            "mode=walking",
            "month=0",
            "month=13",
            "budae=x",
            "address=%20",
            "filters=other",
        ] {
            let p = crate::parse_query(&format!("{base}&{key_value}"));
            assert!(
                matches!(Query::parse(&p), Err(SearchError::BadRequest(_))),
                "{key_value}"
            );
            let body = serde_json::to_vec(&p).unwrap();
            let p = crate::post_params(&body[..], true).unwrap();
            assert!(matches!(Query::parse(&p), Err(SearchError::BadRequest(_))));
        }
        assert!(Query::parse(&crate::parse_query("address=a")).is_err());
        let p = crate::post_params(
            br#"{"address":"a","sigungus":"1","maxMinutes":120,"month":12}"#.as_slice(),
            true,
        )
        .unwrap();
        assert_eq!(Query::parse(&p).unwrap().month, Some(12));
        for v in [
            json!([]),
            json!({"address":3}),
            json!({"maxMinutes":{"value":15}}),
            json!({"sigungus":[true]}),
        ] {
            assert!(crate::post_params(v.to_string().as_bytes(), true).is_err());
        }
        let mut body = b"{}".to_vec();
        body.resize(32 * 1024, b' ');
        assert!(crate::post_params(&body[..], true).is_ok());
        body.push(b' ');
        assert!(crate::post_params(&body[..], true).is_err());
    }

    fn row(
        code: u64,
        address: &str,
        date: &str,
        vacancy: u32,
        budae: Option<&str>,
    ) -> RawNextMobSlot {
        serde_json::from_value(json!({"institution": {"institutionCode":code, "address":address, "name":"기관"}, "startDate":date, "vacancy":vacancy, "budae":budae})).unwrap()
    }

    #[test]
    fn slot_filtering_preserves_district_and_month_totals() {
        let p = crate::parse_query("address=A&sigungus=1,2&month=3&budae=nonsan");
        let q = Query::parse(&p).unwrap();
        let a = District {
            code: 1,
            name: "A".into(),
        };
        let b = District {
            code: 2,
            name: "B".into(),
        };
        let (items, months) = eligible(
            vec![
                (
                    a,
                    vec![
                        row(1, "a", "2027-03-02", 2, Some("육군훈련소")),
                        row(1, "a", "2027-06-15", 3, Some("육군훈련소")),
                        row(3, "c", "2027-03-18", 5, None),
                    ],
                ),
                (
                    b,
                    vec![
                        row(1, "a", "2027-03-07", 1, Some("육군훈련소")),
                        row(2, "b", "2026-03-02", 6, Some("육군훈련소")),
                    ],
                ),
            ],
            &q,
        );
        assert_eq!(items.len(), 1);
        assert_eq!((items[0].quota_2027, months[2], months[5]), (3, 3, 3));
        assert_eq!(
            items[0]
                .slots_2027
                .iter()
                .map(|s| s.sigungu_code)
                .collect::<Vec<_>>(),
            [1, 2]
        );
    }

    fn candidate(code: u64, district: u32, meters: i64) -> ZoneItem {
        ZoneItem {
            institution_code: code,
            sigungu_code: district,
            distance_m: Some(meters),
            ..Default::default()
        }
    }

    #[test]
    fn fair_budget_and_actual_minutes_rank_express_first() {
        let mut items: Vec<_> = (1..=40).map(|n| candidate(n, 1, n as i64 * 10)).collect();
        items.extend((41..=46).map(|n| candidate(n, 2, n as i64 * 100)));
        items.push(candidate(47, 3, 8000));
        items.push(candidate(48, 3, 60000));
        let (mut checked, mut skipped) = select_routes(items, &[1, 2, 3], 45 * 1150);
        assert_eq!(checked.len(), ROUTE_BUDGET);
        assert_eq!(
            checked
                .iter()
                .take(9)
                .map(|i| i.institution_code)
                .collect::<Vec<_>>(),
            [1, 41, 47, 2, 42, 3, 43, 4, 44]
        );
        assert_eq!(skipped.iter().filter(|i| i.budget_skipped).count(), 11);
        assert_eq!(
            skipped
                .iter()
                .filter(|i| i.reason == Some("beyond_reach"))
                .count(),
            1
        );
        let count = checked.len() + skipped.len();
        for item in &mut checked {
            let (minutes, transfers) = match item.institution_code {
                47 => (18.0, 1),
                41 | 2 => (45.0, 0),
                1 => (45.0, 2),
                3 => continue,
                _ => (46.0, 0),
            };
            item.transit = Some(TransitRoute {
                minutes,
                transfers,
                mode: "SUBWAY".into(),
                fare: 1500,
            });
        }
        let (within, over) = rank(checked, Mode::Transit, 45, &mut skipped);
        assert_eq!(
            within
                .iter()
                .map(|i| i.institution_code)
                .collect::<Vec<_>>(),
            [47, 2, 41, 1]
        );
        assert_eq!((within.len() + over + skipped.len(), count), (48, 48));
        assert!(skipped
            .iter()
            .any(|i| i.institution_code == 3 && !i.budget_skipped));
    }

    #[test]
    fn hq_and_unlocated_never_enter_rank() {
        let p = crate::parse_query("address=A&sigungus=1");
        let rows = vec![
            "confirmed",
            "hq *근무지: 학교",
            "*근무지: 별도 배정",
            "unknown",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, address)| row(i as u64 + 1, address, "2027-01-01", 1, None))
        .collect();
        let (items, _) = eligible(
            vec![(
                District {
                    code: 1,
                    name: "구".into(),
                },
                rows,
            )],
            &Query::parse(&p).unwrap(),
        );
        let p = GeocodedPoint {
            x: 127.0,
            y: 37.0,
            address: "A".into(),
        };
        let coords = HashMap::from([("confirmed".into(), p.clone()), ("hq".into(), p.clone())]);
        let b = locate(items, &p, &coords);
        assert_eq!(
            (b.confirmed.len(), b.hq.len(), b.unlocated.len()),
            (1, 1, 2)
        );
        assert_eq!(b.confirmed[0].institution_code, 1);
        assert!(b.hq[0].is_hq_address);
        assert_eq!(b.hq[0].workplace_note.as_deref(), Some("근무지: 학교"));
        assert!(b.unlocated.iter().all(|i| i.point.is_none()));
    }
}
