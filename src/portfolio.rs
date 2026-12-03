use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::ops::RangeInclusive;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tiny_http::{Method, Request};

use crate::service::{
    aggregate_2027_mob, clean_geocode_address, extract_restrictions, haversine_m, is_restricted_by,
    parallel_map, parse_car_response, Backend, CarRoute, GeocodedPoint, MobSlot2027, ProfileFilter,
    RawInstitution, RawNextMobSlot, SearchError, TransitRoute,
};

type Params = HashMap<String, String>;
type Result<T> = std::result::Result<T, SearchError>;
type Target = (u32, u64);
const GOV: &str = "https://apiv2.gongikmoa.com/gov";
const YEARS: [u32; 3] = [2026, 2025, 2024];
const CLOSED: &str = "과거 1지망 마감 (2지망 기회 희박)";

fn invalid(key: &str) -> SearchError {
    SearchError::BadRequest(format!("{key} 값이 올바르지 않습니다."))
}

pub(crate) fn request_params(request: &mut Request, query: &str) -> Result<Params> {
    let mut params = crate::parse_query(query);
    if *request.method() == Method::Post {
        let is_json = request.headers().iter().any(|header| {
            header.field.equiv("Content-Type")
                && header
                    .value
                    .as_str()
                    .split(';')
                    .next()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
        });
        let mut body = String::new();
        request
            .as_reader()
            .take(16_385)
            .read_to_string(&mut body)
            .map_err(|_| invalid("본문"))?;
        if body.len() > 16_384 {
            return Err(invalid("본문 크기"));
        }
        params.extend(post_params(&body, is_json)?);
    }
    Ok(params)
}

fn post_params(body: &str, is_json: bool) -> Result<Params> {
    if is_json {
        let mut params = Params::new();
        let object: HashMap<String, serde_json::Value> =
            serde_json::from_str(body).map_err(|_| invalid("JSON"))?;
        for (key, value) in object {
            let value = match value {
                serde_json::Value::String(s) => s,
                serde_json::Value::Number(n) => n.to_string(),
                _ => return Err(invalid(&key)),
            };
            params.insert(key, value);
        }
        Ok(params)
    } else {
        Ok(crate::parse_query(body))
    }
}

fn number(key: &str, value: &str, range: RangeInclusive<u32>) -> Result<u32> {
    if !value.trim().bytes().all(|c| c.is_ascii_digit()) {
        return Err(invalid(key));
    }
    value
        .trim()
        .parse()
        .ok()
        .filter(|n| range.contains(n))
        .ok_or_else(|| invalid(key))
}

fn csv_numbers(key: &str, raw: &str, range: RangeInclusive<u32>) -> Result<Vec<u32>> {
    raw.split(',')
        .map(|s| number(key, s, range.clone()))
        .collect()
}

struct Query {
    districts: Vec<u32>,
    round: u32,
    stack: usize,
    months: Vec<u32>,
    max_minutes: Option<u32>,
    filters: Vec<ProfileFilter>,
}

impl Query {
    fn parse(p: &Params) -> Result<Self> {
        let districts = if let Some(raw) = p.get("sigungus") {
            let values = csv_numbers("sigungus", raw, 1..=u32::MAX)?;
            if values.len() > 5 || values.iter().collect::<HashSet<_>>().len() != values.len() {
                return Err(invalid("sigungus"));
            }
            values
        } else {
            vec![number(
                "sigungu",
                p.get("sigungu").map_or("", String::as_str),
                1..=u32::MAX,
            )?]
        };
        Ok(Self {
            districts,
            round: number("round", p.get("round").map_or("1", String::as_str), 1..=2)?,
            stack: number(
                "myStack",
                p.get("myStack").map_or("0", String::as_str),
                0..=3,
            )? as usize,
            months: p
                .get("months")
                .map(|s| csv_numbers("months", s, 1..=12))
                .transpose()?
                .unwrap_or_default(),
            max_minutes: p
                .get("maxTransitMin")
                .map(|s| number("maxTransitMin", s, 15..=120))
                .transpose()?,
            filters: ProfileFilter::parse_csv(p.get("filters").map_or("", String::as_str))
                .map_err(SearchError::BadRequest)?,
        })
    }
}

fn targets(p: &Params) -> Result<Vec<Target>> {
    let mut targets = Vec::new();
    for token in p
        .get("targets")
        .ok_or_else(|| invalid("targets"))?
        .split(',')
    {
        let (district, code) = token
            .trim()
            .split_once(':')
            .ok_or_else(|| invalid("targets"))?;
        let district = number("targets", district, 1..=u32::MAX)?;
        if !code.trim().bytes().all(|c| c.is_ascii_digit()) {
            return Err(invalid("targets"));
        }
        let code = code
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&c| c > 0)
            .ok_or_else(|| invalid("targets"))?;
        if targets.len() == 20 {
            return Err(invalid("targets"));
        }
        targets.push((district, code));
    }
    let mut seen = HashSet::new();
    targets.retain(|t| seen.insert(*t));
    Ok(targets)
}

fn rows<T: DeserializeOwned>(backend: &Backend, path: &str) -> Result<Vec<T>> {
    let body = backend
        .get_text_with_retry(&format!("{GOV}/{path}"), false)
        .map_err(|_| SearchError::Upstream("기관 모집 자료 조회 실패".into()))?;
    serde_json::from_str(&body)
        .map_err(|_| SearchError::Upstream("기관 모집 자료 형식 오류".into()))
}

#[derive(Deserialize)]
struct DistrictName {
    name: String,
}

#[derive(Deserialize)]
struct Opening {
    #[serde(flatten)]
    slot: RawNextMobSlot,
    sigungu: Option<DistrictName>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Institution {
    institution_code: u64,
    sigungu_code: u32,
    sigungu_name: String,
    name: String,
    inst_type: String,
    address: String,
    workplace_note: Option<String>,
    is_hq_address: bool,
    phone: Option<String>,
    restrictions: Vec<String>,
    service_fields: Vec<String>,
    slots_2027: Vec<MobSlot2027>,
    #[serde(flatten)]
    commute: Commute,
}

impl Institution {
    fn new(
        inst: RawInstitution,
        district: u32,
        district_name: &str,
        slots: Vec<MobSlot2027>,
    ) -> Self {
        let restrictions = extract_restrictions(&inst);
        let address = inst.address.unwrap_or_default();
        let workplace_note = address
            .split_once('*')
            .map(|(_, s)| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Self {
            institution_code: inst.institution_code,
            sigungu_code: district,
            sigungu_name: district_name.into(),
            name: inst.name,
            inst_type: inst.inst_type,
            address,
            is_hq_address: workplace_note.is_some(),
            workplace_note,
            phone: inst.phone_number,
            restrictions,
            service_fields: Vec::new(),
            slots_2027: slots,
            commute: Commute::default(),
        }
    }
}

struct Openings {
    district_name: String,
    institutions: Vec<(RawInstitution, u32, Vec<MobSlot2027>)>,
}

fn openings(backend: &Backend, district: u32) -> Result<Openings> {
    let data: Vec<Opening> = rows(backend, &format!("next-mob?sigunguCode={district}"))?;
    let district_name = data
        .iter()
        .find_map(|r| r.sigungu.as_ref().map(|s| s.name.clone()))
        .unwrap_or_else(|| district.to_string());
    Ok(Openings {
        district_name,
        institutions: aggregate_2027_mob(data.into_iter().map(|r| r.slot).collect()),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Field {
    service_field_name: String,
}

fn fields(backend: &Backend, code: u64) -> Vec<String> {
    rows::<Field>(backend, &format!("mob/year-plans/{code}"))
        .unwrap_or_default()
        .into_iter()
        .map(|f| f.service_field_name)
        .filter(|s| !s.trim().is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Commute {
    distance_m: Option<i64>,
    car: Option<CarRoute>,
    transit: Option<TransitRoute>,
    transit_reason: Option<String>,
}

fn commutes<'a>(
    backend: &Backend,
    origin: Option<&GeocodedPoint>,
    addresses: impl Iterator<Item = &'a str>,
) -> HashMap<String, Commute> {
    let Some(o) = origin else {
        return HashMap::new();
    };
    let addresses: BTreeSet<_> = addresses
        .map(clean_geocode_address)
        .filter(|s| !s.is_empty())
        .collect();
    parallel_map(addresses.into_iter().collect(), |address| {
        let value = backend.geocode(address).ok().flatten().map(|d| {
            let url = format!("https://k-skill-proxy.nomadamas.org/v1/kakao-mobility/directions?origin={},{}&destination={},{}", o.x, o.y, d.x, d.y);
            let car = backend.get_text_with_retry(&url, false).ok().and_then(|s| parse_car_response(&s).ok().flatten());
            let (transit, transit_reason) = backend.fetch_transit(o.x, o.y, d.x, d.y);
            Commute {
                distance_m: Some(haversine_m(o.y, o.x, d.y, d.x).round() as i64),
                car, transit, transit_reason,
            }
        }).unwrap_or_default();
        (address.to_owned(), value)
    }).into_iter().collect()
}

fn address(p: &Params) -> Option<&str> {
    p.get("address").map(|s| s.trim()).filter(|s| !s.is_empty())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Record {
    institution_code: u64,
    year: u32,
    round: u32,
    start_date: String,
    vacancy: u32,
    first_choice_applicants: u32,
    second_choice_applicants: u32,
    first0: u32,
    first1: u32,
    first2: u32,
    first3: u32,
    jeon_gong_applicants: u32,
}

impl Record {
    fn unfilled(&self) -> bool {
        self.vacancy > self.first_choice_applicants
    }
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct YearEvidence {
    year: u32,
    round: u32,
    slot_count: u32,
    total_vacancy: u64,
    total_first_choice: u64,
    total_second_choice: u64,
    first_choice_rate: Option<f64>,
    higher_stack_applicants: u64,
    same_stack_applicants: u64,
    zero_stack_applicants: u64,
    jeon_gong_applicants: u64,
    unfilled_slots: u32,
    cleared_higher_stack_slots: u32,
}

fn ratio(count: u64, seats: u64) -> Option<f64> {
    (seats > 0).then(|| count as f64 / seats as f64)
}

fn evidence(records: &[Record], query: &Query) -> Vec<YearEvidence> {
    let mut years = BTreeMap::new();
    for r in records
        .iter()
        .filter(|r| r.round == query.round && YEARS.contains(&r.year))
    {
        let e = years
            .entry(Reverse(r.year))
            .or_insert_with(|| YearEvidence {
                year: r.year,
                round: r.round,
                ..Default::default()
            });
        let stacks = [r.first0, r.first1, r.first2, r.first3];
        let higher: u64 = stacks[query.stack + 1..]
            .iter()
            .copied()
            .map(u64::from)
            .sum();
        e.slot_count += 1;
        e.total_vacancy += u64::from(r.vacancy);
        e.total_first_choice += u64::from(r.first_choice_applicants);
        e.total_second_choice += u64::from(r.second_choice_applicants);
        e.higher_stack_applicants += higher;
        e.same_stack_applicants += u64::from(stacks[query.stack]);
        e.zero_stack_applicants += u64::from(r.first0);
        e.jeon_gong_applicants += u64::from(r.jeon_gong_applicants);
        e.unfilled_slots += u32::from(r.unfilled());
        e.cleared_higher_stack_slots += u32::from(higher < u64::from(r.vacancy));
        e.first_choice_rate = ratio(e.total_first_choice, e.total_vacancy);
    }
    years.into_values().collect()
}

fn month(slot: &MobSlot2027) -> Option<u32> {
    slot.start_date
        .get(5..7)?
        .parse()
        .ok()
        .filter(|m| (1..=12).contains(m))
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PortfolioCandidate {
    #[serde(flatten)]
    inst: Institution,
    matching_slots_2027: Vec<MobSlot2027>,
    month_matched: bool,
    total_quota_2027: u32,
    matching_quota_2027: u32,
    year_evidence: Vec<YearEvidence>,
    observed_years: Vec<u32>,
    observed_round: u32,
    first_choice_unfilled_years: Vec<u32>,
    total_unfilled_history_slots: u32,
    same_stack_contest_ratio: f64,
    historical_first_choice_rate: Option<f64>,
    within_commute_limit: Option<bool>,
    suitability: &'static str,
    warnings: Vec<&'static str>,
    insufficient_evidence_reasons: Vec<&'static str>,
    #[serde(skip)]
    cleared_ratio: f64,
}

impl PortfolioCandidate {
    fn new(inst: Institution, quota: u32, records: &[Record], q: &Query) -> Self {
        let matching_slots: Vec<_> = inst
            .slots_2027
            .iter()
            .filter(|s| q.months.is_empty() || month(s).is_some_and(|m| q.months.contains(&m)))
            .cloned()
            .collect();
        let years = evidence(records, q);
        let seats = years.iter().map(|e| e.total_vacancy).sum();
        let first_rate = ratio(years.iter().map(|e| e.total_first_choice).sum(), seats);
        let same_rate = ratio(years.iter().map(|e| e.same_stack_applicants).sum(), seats);
        let cleared_ratio = ratio(
            years
                .iter()
                .map(|e| u64::from(e.cleared_higher_stack_slots))
                .sum(),
            years.iter().map(|e| u64::from(e.slot_count)).sum(),
        )
        .unwrap_or(-1.0);
        let unfilled_years: Vec<_> = years
            .iter()
            .filter(|e| e.unfilled_slots > 0)
            .map(|e| e.year)
            .collect();
        let mut reasons = Vec::new();
        match years.len() {
            0 => reasons.push("동일 회차 과거 이력 없음"),
            1 => reasons.push("관측 연도 1년 이하"),
            _ => (),
        }
        if years.iter().any(|e| e.jeon_gong_applicants > 0) {
            reasons.push("전공자 지원 포함 (기관별 우선순위 미공개)");
        }
        if inst.is_hq_address {
            reasons.push("본청 주소 기준 (실제 배치지 미정)");
        }
        if !q.months.is_empty() && matching_slots.is_empty() {
            reasons.push("2027 희망 월 공석 불일치");
        }
        Self {
            inst,
            matching_quota_2027: matching_slots.iter().map(|s| s.vacancy).sum(),
            month_matched: !matching_slots.is_empty(),
            matching_slots_2027: matching_slots,
            total_quota_2027: quota,
            observed_years: years.iter().map(|e| e.year).collect(),
            observed_round: q.round,
            total_unfilled_history_slots: years.iter().map(|e| e.unfilled_slots).sum(),
            warnings: if unfilled_years.is_empty() {
                vec![CLOSED]
            } else {
                Vec::new()
            },
            first_choice_unfilled_years: unfilled_years,
            suitability: if years.len() < 2 || first_rate.is_none() {
                "근거 부족 참고"
            } else if cleared_ratio >= 0.75 && first_rate.is_some_and(|r| r <= 1.0) {
                "안정권 참고"
            } else if cleared_ratio >= 0.5 {
                "적정 경합"
            } else {
                "소신 지원"
            },
            year_evidence: years,
            historical_first_choice_rate: first_rate,
            same_stack_contest_ratio: same_rate.unwrap_or_default(),
            insufficient_evidence_reasons: reasons,
            within_commute_limit: None,
            cleared_ratio,
        }
    }
}

fn first_order(a: &PortfolioCandidate, b: &PortfolioCandidate) -> Ordering {
    let pref = |c: &PortfolioCandidate| {
        (
            c.within_commute_limit != Some(true),
            c.inst.is_hq_address,
            !c.month_matched,
            c.within_commute_limit == Some(false),
        )
    };
    pref(a)
        .cmp(&pref(b))
        .then_with(|| b.cleared_ratio.total_cmp(&a.cleared_ratio))
        .then_with(|| {
            a.same_stack_contest_ratio
                .total_cmp(&b.same_stack_contest_ratio)
        })
        .then_with(|| {
            a.inst
                .commute
                .distance_m
                .unwrap_or(i64::MAX)
                .cmp(&b.inst.commute.distance_m.unwrap_or(i64::MAX))
        })
        .then_with(|| a.inst.institution_code.cmp(&b.inst.institution_code))
}

fn second_order(a: &PortfolioCandidate, b: &PortfolioCandidate) -> Ordering {
    a.first_choice_unfilled_years
        .is_empty()
        .cmp(&b.first_choice_unfilled_years.is_empty())
        .then_with(|| {
            a.historical_first_choice_rate
                .unwrap_or(f64::INFINITY)
                .total_cmp(&b.historical_first_choice_rate.unwrap_or(f64::INFINITY))
        })
        .then_with(|| first_order(a, b))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Pair {
    first_choice_code: u64,
    second_choice_code: u64,
    rationale: Vec<String>,
    warnings: Vec<String>,
    combined_months: BTreeSet<u32>,
}

fn pairs(first: &[&PortfolioCandidate], second: &[&PortfolioCandidate]) -> Vec<Pair> {
    let mut result = Vec::new();
    for a in first {
        let dates: HashSet<_> = a
            .matching_slots_2027
            .iter()
            .map(|s| &s.start_date)
            .collect();
        let complementary = |b: &PortfolioCandidate| {
            b.matching_slots_2027
                .iter()
                .any(|s| !dates.contains(&s.start_date))
        };
        let best = second
            .iter()
            .copied()
            .filter(|b| b.inst.institution_code != a.inst.institution_code)
            .min_by_key(|b| {
                (
                    b.first_choice_unfilled_years.is_empty(),
                    !b.month_matched,
                    !complementary(b),
                )
            });
        let Some(b) = best else { continue };
        let mut rationale = vec![
            format!(
                "1지망 · {} · 희망 조건 공석 {}명",
                a.suitability, a.matching_quota_2027
            ),
            format!(
                "2지망 · 동일 회차 과거 1지망 미달 {}건",
                b.total_unfilled_history_slots
            ),
        ];
        if complementary(b) {
            rationale.push("두 후보의 소집일 선택지에 다른 날짜가 있습니다.".into());
        }
        let warnings = a
            .insufficient_evidence_reasons
            .iter()
            .map(|s| format!("1지망 · {s}"))
            .chain(
                b.insufficient_evidence_reasons
                    .iter()
                    .chain(&b.warnings)
                    .map(|s| format!("2지망 · {s}")),
            )
            .collect();
        result.push((
            b.first_choice_unfilled_years.is_empty(),
            Pair {
                first_choice_code: a.inst.institution_code,
                second_choice_code: b.inst.institution_code,
                rationale,
                warnings,
                combined_months: a
                    .matching_slots_2027
                    .iter()
                    .chain(&b.matching_slots_2027)
                    .filter_map(month)
                    .collect(),
            },
        ));
    }
    result.sort_by_key(|(without_history, _)| *without_history);
    result.into_iter().take(6).map(|(_, pair)| pair).collect()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Portfolio {
    origin: Option<GeocodedPoint>,
    failed_history_queries: Vec<(u32, u32)>,
    first_choice_candidates: Vec<PortfolioCandidate>,
    second_choice_candidates: Vec<PortfolioCandidate>,
    recommended_pairs: Vec<Pair>,
}

pub(crate) fn portfolio(backend: &Backend, p: &Params) -> Result<Portfolio> {
    let q = Query::parse(p)?;
    let regions = parallel_map(q.districts.clone(), |d| openings(backend, d))
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    let queries = q
        .districts
        .iter()
        .flat_map(|&d| YEARS.map(|year| (d, year)))
        .collect();
    let history = parallel_map(queries, |(d, year)| {
        let path = format!("mob/plans?year={year}&round={}&sigunguCode={d}", q.round);
        ((d, year), rows::<Record>(backend, &path))
    });
    let mut failed = Vec::new();
    let mut records: HashMap<Target, Vec<Record>> = HashMap::new();
    for ((d, year), result) in history {
        match result {
            Ok(rows) => {
                for r in rows
                    .into_iter()
                    .filter(|r| r.year == year && r.round == q.round)
                {
                    records.entry((d, r.institution_code)).or_default().push(r);
                }
            }
            Err(_) => failed.push((d, year)),
        }
    }
    if failed.len() == q.districts.len() * YEARS.len() {
        return Err(SearchError::Upstream(
            "모든 지역·연도의 모집 이력 조회에 실패했습니다.".into(),
        ));
    }
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for (&district, area) in q.districts.iter().zip(regions) {
        for (inst, quota, slots) in area.institutions {
            if inst.institution_code == 0
                || q.filters.iter().any(|&f| is_restricted_by(&inst, f))
                || !seen.insert(inst.institution_code)
            {
                continue;
            }
            let history = records
                .remove(&(district, inst.institution_code))
                .unwrap_or_default();
            let info = Institution::new(inst, district, &area.district_name, slots);
            let mut candidate = PortfolioCandidate::new(info, quota, &history, &q);
            if failed.iter().any(|&(d, _)| d == district) {
                candidate
                    .insufficient_evidence_reasons
                    .push("일부 연도 모집 이력 조회 실패");
            }
            candidates.push(candidate);
        }
    }
    let origin_address = address(p);
    let origin = origin_address.and_then(|s| backend.geocode(s).ok().flatten());
    if origin_address.is_some() {
        candidates.sort_by(|a, b| {
            b.month_matched
                .cmp(&a.month_matched)
                .then_with(|| first_order(a, b))
        });
        let resolved = commutes(
            backend,
            origin.as_ref(),
            candidates.iter().take(28).map(|c| c.inst.address.as_str()),
        );
        for c in &mut candidates {
            if let Some(route) = resolved.get(clean_geocode_address(&c.inst.address)) {
                c.inst.commute = route.clone();
            }
            c.within_commute_limit = q
                .max_minutes
                .zip(c.inst.commute.transit.as_ref())
                .map(|(m, t)| t.minutes <= f64::from(m));
            if c.inst.commute.car.is_none() || c.inst.commute.transit.is_none() {
                c.insufficient_evidence_reasons.push("통근 경로 미확인");
            }
        }
    }
    candidates.sort_by(first_order);
    let first: Vec<_> = (0..candidates.len().min(15)).collect();
    let mut second: Vec<_> = (0..candidates.len()).collect();
    second.sort_by(|&a, &b| second_order(&candidates[a], &candidates[b]));
    second.truncate(15);
    let mut seen = HashSet::new();
    let top = first
        .iter()
        .zip(&second)
        .flat_map(|(&a, &b)| [a, b])
        .filter(|i| seen.insert(*i))
        .take(25)
        .collect();
    for (i, fields) in parallel_map(top, |i| {
        (i, fields(backend, candidates[i].inst.institution_code))
    }) {
        candidates[i].inst.service_fields = fields;
    }
    let selected = |indices: &[usize]| indices.iter().map(|&i| &candidates[i]).collect::<Vec<_>>();
    let first = selected(&first);
    let second = selected(&second);
    Ok(Portfolio {
        origin,
        failed_history_queries: failed,
        recommended_pairs: pairs(&first, &second),
        first_choice_candidates: first.into_iter().cloned().collect(),
        second_choice_candidates: second.into_iter().cloned().collect(),
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SlotSummary {
    year: u32,
    round: u32,
    start_date: String,
    vacancy: u32,
    first_choice_applicants: u32,
    second_choice_applicants: u32,
    first_choice_rate: Option<f64>,
    second_choice_rate: Option<f64>,
}

fn latest(history: &[Record], round: u32) -> Option<SlotSummary> {
    history
        .iter()
        .filter(|r| r.round == round)
        .max_by_key(|r| (r.year, &r.start_date))
        .map(|r| SlotSummary {
            year: r.year,
            round,
            start_date: r.start_date.clone(),
            vacancy: r.vacancy,
            first_choice_applicants: r.first_choice_applicants,
            second_choice_applicants: r.second_choice_applicants,
            first_choice_rate: ratio(r.first_choice_applicants.into(), r.vacancy.into()),
            second_choice_rate: ratio(r.second_choice_applicants.into(), r.vacancy.into()),
        })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompareItem {
    #[serde(flatten)]
    inst: Institution,
    r#type: String,
    service_field_basis: &'static str,
    quota_2027: u32,
    latest_round1: Option<SlotSummary>,
    latest_round2: Option<SlotSummary>,
    unfilled_history_count: usize,
    observed_years: BTreeSet<Reverse<u32>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Comparison {
    origin_address: Option<String>,
    items: Vec<CompareItem>,
}

pub(crate) fn compare(backend: &Backend, p: &Params) -> Result<Comparison> {
    let targets = targets(p)?;
    let requested: HashSet<_> = targets.iter().copied().collect();
    let districts: BTreeSet<_> = targets.iter().map(|t| t.0).collect();
    let regions = parallel_map(districts.into_iter().collect(), |d| {
        let area = openings(backend, d)?;
        let mut directory: HashMap<_, _> = backend
            .fetch_institutions(d)
            .map_err(|_| SearchError::Upstream("기관 목록 조회 실패".into()))?
            .into_iter()
            .filter(|i| requested.contains(&(d, i.institution_code)))
            .map(|i| (i.institution_code, i))
            .collect();
        let mut plans = HashMap::new();
        for (inst, _, slots) in area.institutions {
            let code = inst.institution_code;
            if requested.contains(&(d, code)) {
                plans.insert(code, slots);
                directory.entry(code).or_insert(inst);
            }
        }
        let mut district_name = area.district_name;
        if district_name == d.to_string() {
            if let Some(s) = backend
                .fetch_sigungus()
                .ok()
                .and_then(|res| res.items.into_iter().find(|s| s.code == d))
            {
                district_name = s.name;
            }
        }
        Ok(directory
            .into_iter()
            .map(|(code, i)| {
                (
                    (d, code),
                    Institution::new(
                        i,
                        d,
                        &district_name,
                        plans.remove(&code).unwrap_or_default(),
                    ),
                )
            })
            .collect::<Vec<_>>())
    })
    .into_iter()
    .collect::<Result<Vec<_>>>()?;
    let mut directory: HashMap<_, _> = regions.into_iter().flatten().collect();
    let selected = targets
        .iter()
        .map(|t| {
            directory.remove(t).ok_or_else(|| {
                SearchError::BadRequest(format!(
                    "선택한 시·군·구에서 기관 {}을 찾을 수 없습니다.",
                    t.1
                ))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let origin_address = address(p);
    let origin = origin_address.and_then(|s| backend.geocode(s).ok().flatten());
    let routes = commutes(
        backend,
        origin.as_ref(),
        selected.iter().map(|i| i.address.as_str()),
    );
    let items = parallel_map(selected, |mut inst| {
        let code = inst.institution_code;
        let mut history: Vec<Record> = rows(backend, &format!("mob/plans/{code}"))?;
        history.retain(|r| r.institution_code == code);
        inst.service_fields = fields(backend, code);
        inst.commute = routes
            .get(clean_geocode_address(&inst.address))
            .cloned()
            .unwrap_or_default();
        Ok(CompareItem {
            r#type: inst.inst_type.clone(),
            service_field_basis: "기관 연간 계획 기준",
            quota_2027: inst.slots_2027.iter().map(|s| s.vacancy).sum(),
            latest_round1: latest(&history, 1),
            latest_round2: latest(&history, 2),
            unfilled_history_count: history.iter().filter(|r| r.unfilled()).count(),
            observed_years: history.iter().map(|r| Reverse(r.year)).collect(),
            inst,
        })
    })
    .into_iter()
    .collect::<Result<Vec<_>>>()?;
    Ok(Comparison {
        origin_address: origin_address.map(str::to_owned),
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_get_and_post() {
        for (key, raw) in [
            ("sigungus", ""),
            ("sigungus", "1,2,3,4,5,6"),
            ("sigungus", "1,1"),
            ("sigungu", "1,2"),
            ("sigungus", "0"),
            ("sigungus", "1,x"),
            ("round", "3"),
            ("round", "0"),
            ("myStack", "4"),
            ("myStack", "-1"),
            ("months", "0"),
            ("months", "1,13"),
            ("months", "2,"),
            ("maxTransitMin", "14"),
            ("maxTransitMin", "121"),
            ("filters", "other"),
        ] {
            let mut params = crate::parse_query("sigungu=1");
            params.insert(key.into(), raw.into());
            let json = serde_json::to_string(&params).unwrap();
            for input in [params, post_params(&json, true).unwrap()] {
                assert!(
                    matches!(Query::parse(&input), Err(SearchError::BadRequest(_))),
                    "{key}={raw}"
                );
            }
        }
        for raw in [
            "",
            "1",
            "1:0",
            "0:1",
            "1:3:4",
            "1:3,",
            &["1:2"; 21].join(","),
        ] {
            for p in [
                crate::parse_query(&format!("targets={raw}")),
                post_params(&serde_json::json!({"targets":raw}).to_string(), true).unwrap(),
            ] {
                assert!(matches!(targets(&p), Err(SearchError::BadRequest(_))));
            }
        }
        assert!(targets(&Params::new()).is_err());
        assert!(post_params("{", true).is_err());
        assert!(post_params(r#"{"sigungus":{}}"#, true).is_err());
        let q = Query::parse(&post_params("sigungus=1%2C2&months=2%2C12", false).unwrap()).unwrap();
        assert_eq!(
            (q.districts, q.months, q.round, q.stack),
            (vec![1, 2], vec![2, 12], 1, 0)
        );
        assert_eq!(
            targets(&post_params(r#"{"targets":"1:2,1:3"}"#, true).unwrap()).unwrap(),
            [(1, 2), (1, 3)]
        );
    }

    fn candidate(code: u64, records: &[Record], addr: &str) -> PortfolioCandidate {
        let q = Query::parse(&crate::parse_query("sigungu=1&myStack=1&months=2")).unwrap();
        let inst = RawInstitution {
            institution_code: code,
            address: Some(addr.into()),
            ..Default::default()
        };
        let slots = vec![MobSlot2027 {
            start_date: "2027-03-01".into(),
            vacancy: 1,
            budae: None,
        }];
        PortfolioCandidate::new(Institution::new(inst, 1, "구", slots), 1, records, &q)
    }

    #[test]
    fn sums_slot_evidence_and_distinguishes_missing_years() {
        let record = |year, round, vacancy, first0, first1, first2, first3| Record {
            year,
            round,
            vacancy,
            first0,
            first1,
            first2,
            first3,
            first_choice_applicants: first0 + first1 + first2 + first3,
            second_choice_applicants: 3,
            jeon_gong_applicants: 1,
            ..Default::default()
        };
        let c = candidate(
            1,
            &[
                record(2025, 1, 7, 0, 3, 1, 1),
                record(2025, 1, 1, 1, 2, 3, 4),
                record(2025, 1, 0, 0, 0, 0, 0),
                record(2024, 1, 1, 0, 0, 1, 0),
                record(2026, 2, 4, 0, 0, 0, 0),
            ],
            "주소",
        );
        let y = &c.year_evidence[0];
        assert_eq!(
            (
                y.year,
                y.round,
                y.slot_count,
                y.total_vacancy,
                y.total_first_choice,
                y.total_second_choice
            ),
            (2025, 1, 3, 8, 15, 9)
        );
        assert_eq!(
            (
                y.higher_stack_applicants,
                y.same_stack_applicants,
                y.zero_stack_applicants,
                y.jeon_gong_applicants
            ),
            (9, 5, 1, 3)
        );
        assert_eq!(
            (
                y.unfilled_slots,
                y.cleared_higher_stack_slots,
                y.first_choice_rate
            ),
            (1, 1, Some(15.0 / 8.0))
        );
        assert_eq!(
            (
                c.observed_years,
                c.first_choice_unfilled_years,
                c.total_unfilled_history_slots
            ),
            (vec![2025, 2024], vec![2025], 1)
        );
        assert_eq!(c.same_stack_contest_ratio, 5.0 / 9.0);
    }

    #[test]
    fn labels_evidence_gaps() {
        let c = candidate(1, &[], "주소 * 학교 배정");
        assert_eq!(
            c.insufficient_evidence_reasons,
            [
                "동일 회차 과거 이력 없음",
                "본청 주소 기준 (실제 배치지 미정)",
                "2027 희망 월 공석 불일치"
            ]
        );
        let c = candidate(
            1,
            &[Record {
                year: 2025,
                round: 1,
                jeon_gong_applicants: 1,
                ..Default::default()
            }],
            "",
        );
        assert_eq!(
            c.insufficient_evidence_reasons,
            [
                "관측 연도 1년 이하",
                "전공자 지원 포함 (기관별 우선순위 미공개)",
                "2027 희망 월 공석 불일치"
            ]
        );
    }

    #[test]
    fn pairs_distinct_codes_with_unfilled_evidence_first() {
        let a = candidate(1, &[], "");
        let b = candidate(2, &[], "");
        let safety = candidate(
            3,
            &[Record {
                year: 2026,
                round: 1,
                vacancy: 1,
                ..Default::default()
            }],
            "",
        );
        let second = [&a, &b, &safety];
        let result = pairs(&[&safety, &a], &second);
        assert_eq!(result[0].second_choice_code, 3);
        assert!(result
            .iter()
            .all(|p| p.first_choice_code != p.second_choice_code));
        assert!(pairs(&[&a], &[&a]).is_empty());
    }
}
