use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::service::{
    all_fields, clean_geocode_address, date_month, extract_restrictions, haversine_m,
    is_restricted_by, parallel_map, round_1dp, workplace_note, Backend, ProfileFilter,
    RawInstitution, SearchError, SearchOpts, YearPlanEntry as YearPlan,
};

const MOB_URL: &str = "https://apiv2.gongikmoa.com/gov/mob";
type Params = HashMap<String, String>;

#[derive(Deserialize)]
struct RawSlot {
    #[serde(flatten)]
    institution: RawInstitution,
    #[serde(flatten)]
    plan: Plan,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Plan {
    #[serde(default)]
    pub(crate) seon_bok_mu_yn: String,
    #[serde(default)]
    pub(crate) budae: String,
    #[serde(default)]
    pub(crate) jeon_gong_applicants: u32,
    year: u32,
    round: u32,
    start_date: String,
    vacancy: u32,
    first_choice_applicants: u32,
    second_choice_applicants: u32,
    first3: u32,
    first2: u32,
    first1: u32,
    first0: u32,
    second3: u32,
    second2: u32,
    second1: u32,
    second0: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Slot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) workplace_note: Option<String>,
    pub(crate) is_hq_address: bool,
    #[serde(default)]
    pub(crate) service_fields: Vec<String>,
    institution_code: u64,
    ins_name: String,
    ins_type: String,
    #[serde(flatten)]
    plan: Plan,
    restrictions: Vec<String>,
    first_choice_rate: f64,
    second_choice_rate: f64,
    max_stack_label: &'static str,
    max_stack_rate: f64,
    my_stack_odds: Option<Odds>,
    distance_m: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Odds {
    higher: u64,
    same: u64,
    remaining_seats: u64,
    win_prob_pct: f64,
    tier: &'static str,
    label: String,
}

fn odds(vacancy: u32, first: [u32; 4], stack: usize) -> Odds {
    let higher = first[stack + 1..].iter().copied().map(u64::from).sum();
    let same = u64::from(first[stack]);
    let remaining_seats = u64::from(vacancy).saturating_sub(higher);
    let contenders = same + 1;
    let (win_prob_pct, tier, label) = if remaining_seats == 0 {
        (0.0, "impossible", "상위스택 마감 (0%)".into())
    } else if contenders <= remaining_seats {
        (100.0, "safe", "정원내 안정 (100%)".into())
    } else {
        let pct = round_1dp(remaining_seats as f64 / contenders as f64 * 100.0);
        let (tier, text) = if pct >= 50.0 {
            ("favorable", "추첨 유리")
        } else if pct >= 20.0 {
            ("contended", "추첨 경합")
        } else {
            ("reach", "추첨 도전")
        };
        (pct, tier, format!("{text} ({pct:.1}%)"))
    };
    Odds {
        higher,
        same,
        remaining_seats,
        win_prob_pct,
        tier,
        label,
    }
}

fn rate(applicants: u64, vacancy: u64) -> f64 {
    if vacancy == 0 {
        return 0.0;
    }
    round_1dp(applicants as f64 / vacancy as f64)
}

impl RawSlot {
    fn analyze(self, my_stack: Option<usize>) -> Slot {
        let Self { institution, plan } = self;
        let (max_stack_label, count) = [
            ("3스택+", plan.first3),
            ("2스택", plan.first2),
            ("1스택", plan.first1),
            ("0스택", plan.first0),
            ("3스택(2지망)", plan.second3),
            ("2스택(2지망)", plan.second2),
            ("1스택(2지망)", plan.second1),
            ("0스택(2지망)", plan.second0),
        ]
        .into_iter()
        .find(|(_, count)| *count > 0)
        .unwrap_or(("지원자 없음", 0));
        let vacancy = u64::from(plan.vacancy);
        let note = institution
            .address
            .as_deref()
            .and_then(workplace_note)
            .map(str::to_owned);
        Slot {
            is_hq_address: note.is_some(),
            workplace_note: note,
            service_fields: vec![],
            restrictions: extract_restrictions(&institution),
            institution_code: institution.institution_code,
            ins_name: institution.name,
            ins_type: institution.inst_type,
            first_choice_rate: rate(plan.first_choice_applicants.into(), vacancy),
            second_choice_rate: rate(plan.second_choice_applicants.into(), vacancy),
            max_stack_label,
            max_stack_rate: rate(count.into(), vacancy),
            my_stack_odds: my_stack.map(|stack| {
                odds(
                    plan.vacancy,
                    [plan.first0, plan.first1, plan.first2, plan.first3],
                    stack,
                )
            }),
            distance_m: None,
            plan,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    total_slots: usize,
    eligible_slots: usize,
    filtered_out: usize,
    total_vacancy: u64,
    total_first_choice: u64,
    avg_first_choice_rate: f64,
    low_competition_slots: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Competition {
    pub(crate) fetched_at_ms: u64,
    pub(crate) month_vacancy: [u64; 12],
    pub(crate) available_service_fields: Vec<String>,
    total: usize,
    filtered_out: usize,
    summary: Summary,
    items: Vec<Slot>,
}

fn summarize(slots: &[Slot], total: usize) -> Summary {
    let total_vacancy = slots.iter().map(|s| u64::from(s.plan.vacancy)).sum();
    let total_first_choice = slots
        .iter()
        .map(|s| u64::from(s.plan.first_choice_applicants))
        .sum();
    Summary {
        total_slots: total,
        eligible_slots: slots.len(),
        filtered_out: total - slots.len(),
        total_vacancy,
        total_first_choice,
        avg_first_choice_rate: rate(total_first_choice, total_vacancy),
        low_competition_slots: slots
            .iter()
            .filter(|s| s.plan.vacancy > 0 && s.plan.first_choice_applicants <= s.plan.vacancy)
            .count(),
    }
}

fn analyze(raw: Vec<RawSlot>, filters: &[ProfileFilter], my_stack: Option<usize>) -> Competition {
    let total = raw.len();
    let items: Vec<_> = raw
        .into_iter()
        .filter(|s| !filters.iter().any(|&f| is_restricted_by(&s.institution, f)))
        .map(|s| s.analyze(my_stack))
        .collect();
    let summary = summarize(&items, total);
    Competition {
        fetched_at_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        month_vacancy: [0; 12],
        available_service_fields: vec![],
        total,
        filtered_out: summary.filtered_out,
        summary,
        items,
    }
}

fn fetch_rows<T: DeserializeOwned>(backend: &Backend, path: &str) -> Result<Vec<T>, SearchError> {
    let text = backend
        .get_text_with_retry(&format!("{MOB_URL}/{path}"), false)
        .map_err(|e| SearchError::Upstream(format!("모집 자료 조회 실패: {e}")))?;
    serde_json::from_str(&text)
        .map_err(|e| SearchError::Upstream(format!("모집 자료 형식 오류: {e}")))
}

fn number(
    params: &Params,
    key: &str,
    range: RangeInclusive<u32>,
) -> Result<Option<u32>, SearchError> {
    params
        .get(key)
        .map(|s| {
            s.trim()
                .parse()
                .ok()
                .filter(|v| range.contains(v))
                .ok_or_else(|| {
                    SearchError::BadRequest(format!(
                        "{key} 값의 범위는 {}~{}입니다.",
                        range.start(),
                        range.end()
                    ))
                })
        })
        .transpose()
}

struct Query<'a> {
    opts: SearchOpts,
    seon_bok_mu: Option<&'a str>,
    sigungu: u32,
    year: u32,
    round: u32,
    filters: Vec<ProfileFilter>,
    my_stack: Option<usize>,
    address: Option<&'a str>,
}

impl<'a> Query<'a> {
    fn parse(params: &'a Params) -> Result<Self, SearchError> {
        Ok(Self {
            opts: SearchOpts::parse(params)?,
            seon_bok_mu: match params.get("seonBokMu").map(String::as_str) {
                None | Some("all") => None,
                Some(s @ ("Y" | "N")) => Some(s),
                _ => {
                    return Err(SearchError::BadRequest(
                        "선복무 값이 올바르지 않습니다.".into(),
                    ))
                }
            },
            sigungu: number(params, "sigungu", 1..=u32::MAX)?
                .ok_or_else(|| SearchError::BadRequest("시·군·구 코드가 필요합니다.".into()))?,
            year: number(params, "year", 2021..=2026)?.unwrap_or(2026),
            round: number(params, "round", 1..=2)?.unwrap_or(1),
            filters: ProfileFilter::parse_csv(
                params.get("filters").map(String::as_str).unwrap_or(""),
            )
            .map_err(SearchError::BadRequest)?,
            my_stack: number(params, "myStack", 0..=3)?.map(|v| v as usize),
            address: params
                .get("address")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty()),
        })
    }
}

fn filter_calendar(
    report: &mut Competition,
    q: &Query,
    fetch_fields: impl FnOnce(&[u64]) -> HashMap<u64, Vec<String>>,
) {
    report.items.retain(|s| {
        let budae = s.plan.budae.trim();
        q.opts.budae.matches((!budae.is_empty()).then_some(budae))
            && q.seon_bok_mu.is_none_or(|v| v == s.plan.seon_bok_mu_yn)
    });
    let fields = fetch_fields(
        &report
            .items
            .iter()
            .map(|s| s.institution_code)
            .collect::<Vec<_>>(),
    );
    report.available_service_fields = all_fields(&fields);
    report.items.retain_mut(|s| {
        s.service_fields = fields.get(&s.institution_code).cloned().unwrap_or_default();
        if q.opts
            .service_field
            .as_ref()
            .is_some_and(|f| !s.service_fields.contains(f))
        {
            return false;
        }
        let month = date_month(&s.plan.start_date);
        if let Some(m) = month {
            report.month_vacancy[(m - 1) as usize] += u64::from(s.plan.vacancy);
        }
        q.opts.month.is_none() || q.opts.month == month
    });
    report.summary = summarize(&report.items, report.total);
    report.filtered_out = report.summary.filtered_out;
}

pub(crate) fn competition(backend: &Backend, params: &Params) -> Result<Competition, SearchError> {
    let q = Query::parse(params)?;
    let records = fetch_rows(
        backend,
        &format!(
            "plans?year={}&round={}&sigunguCode={}",
            q.year, q.round, q.sigungu
        ),
    )?;
    let mut result = analyze(records, &q.filters, q.my_stack);
    filter_calendar(&mut result, &q, |codes| {
        backend.fetch_service_fields_for_codes(codes)
    });
    if let Some(address) = q.address.filter(|_| !result.items.is_empty()) {
        let origin = backend
            .geocode_origin(address)
            .map_err(|e| SearchError::Upstream(format!("기준 주소 조회 실패: {e}")))?
            .ok_or_else(|| {
                SearchError::BadRequest(
                    "기준 주소를 찾을 수 없습니다. 도로명 또는 지번 주소를 확인해 주세요.".into(),
                )
            })?;
        let institutions = backend
            .fetch_institutions(q.sigungu)
            .map_err(SearchError::Upstream)?;
        attach_distances(&mut result.items, &institutions, |address| {
            let p = backend.geocode(address).ok().flatten()?;
            Some(haversine_m(origin.y, origin.x, p.y, p.x).round() as i64)
        });
    }
    Ok(result)
}

fn attach_distances(
    items: &mut [Slot],
    institutions: &[RawInstitution],
    distance: impl Fn(&str) -> Option<i64> + Sync,
) {
    let addresses: HashMap<_, _> = institutions
        .iter()
        .filter_map(|inst| {
            let address = clean_geocode_address(inst.address.as_deref()?);
            (!address.is_empty()).then_some((inst.institution_code, address))
        })
        .collect();
    let needed: HashSet<_> = items
        .iter()
        .filter_map(|s| addresses.get(&s.institution_code).copied())
        .collect();
    let distances: HashMap<_, _> =
        parallel_map(needed.into_iter().collect(), |addr| (addr, distance(addr)))
            .into_iter()
            .collect();
    let notes: HashMap<_, _> = institutions
        .iter()
        .filter_map(|i| Some((i.institution_code, workplace_note(i.address.as_deref()?)?)))
        .collect();
    for item in items {
        if let Some(note) = notes.get(&item.institution_code) {
            item.workplace_note = Some((*note).to_owned());
            item.is_hq_address = true;
        }
        item.distance_m = addresses
            .get(&item.institution_code)
            .and_then(|addr| distances[addr]);
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistorySummary {
    total_records: usize,
    total_vacancy: u64,
    total_first_choice: u64,
    avg_first_choice_rate: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct History {
    records: Vec<Slot>,
    year_plans: Vec<YearPlan>,
    summary: HistorySummary,
}

fn history_report(raw: Vec<RawSlot>, mut year_plans: Vec<YearPlan>) -> History {
    let mut records: Vec<_> = raw.into_iter().map(|s| s.analyze(None)).collect();
    records.sort_by(|a, b| {
        (b.plan.year, &b.plan.start_date, b.plan.round).cmp(&(
            a.plan.year,
            &a.plan.start_date,
            a.plan.round,
        ))
    });
    year_plans.sort_by_key(|p| Reverse(p.year));
    let stats = summarize(&records, records.len());
    History {
        summary: HistorySummary {
            total_records: records.len(),
            total_vacancy: stats.total_vacancy,
            total_first_choice: stats.total_first_choice,
            avg_first_choice_rate: stats.avg_first_choice_rate,
        },
        records,
        year_plans,
    }
}

pub(crate) fn history(backend: &Backend, params: &Params) -> Result<History, SearchError> {
    let code = params
        .get("code")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&c| c > 0)
        .ok_or_else(|| SearchError::BadRequest("유효한 기관 코드가 필요합니다.".into()))?;
    let records = fetch_rows(backend, &format!("plans/{code}"))?;
    let year_plans = backend.fetch_year_plans_cached(code).unwrap_or_default();
    Ok(history_report(records, year_plans))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_query;
    use serde_json::{json, Value};

    const FIXTURE: &str = r#"[{"institutionCode":30000556,"insType":"지방자치단체","insName":"강남구청",
        "restrictDiseases":[{"id":22,"name":"정신과질환"}],"sexualOffenseRestrictedYn":"N",
        "startDate":"2027-01-07","round":1,"year":2026,"vacancy":1,"firstChoiceApplicants":181,
        "secondChoiceApplicants":91,"first3":23,"first2":34,"first1":53,"first0":71,
        "second3":15,"second2":24,"second1":27,"second0":25,"seonBokMuYn":"N",
        "budae":"육군훈련소","jeonGongApplicants":0}]"#;

    fn raw() -> RawSlot {
        serde_json::from_str::<Vec<RawSlot>>(FIXTURE)
            .unwrap()
            .pop()
            .unwrap()
    }

    #[test]
    fn calendar_filters_and_separate_major_applicants() {
        let params = parse_query("sigungu=1&budae=nonsan&seonBokMu=N&month=2&serviceField=field");
        let q = Query::parse(&params).unwrap();
        let mut matching = raw();
        matching.plan.jeon_gong_applicants = 99;
        let mut feb = raw();
        feb.plan.start_date = "2027-02-01".into();
        feb.plan.jeon_gong_applicants = 99;
        let mut y = raw();
        y.plan.seon_bok_mu_yn = "Y".into();
        let mut other = raw();
        other.plan.budae = "other".into();
        let mut r = analyze(vec![matching, feb, y, other], &[], Some(0));
        filter_calendar(&mut r, &q, |_| {
            HashMap::from([(30000556, vec!["field".into()])])
        });
        assert_eq!(r.month_vacancy[..2], [1, 1]);
        assert_eq!(r.items.len(), 1);
        let j = serde_json::to_value(&r).unwrap();
        assert!(r.fetched_at_ms > 0);
        for (k, v) in [
            ("seonBokMuYn", json!("N")),
            ("budae", json!("육군훈련소")),
            ("jeonGongApplicants", json!(99)),
            ("firstChoiceApplicants", json!(181)),
            ("secondChoiceApplicants", json!(91)),
            ("firstChoiceRate", json!(181.0)),
        ] {
            assert_eq!(j["items"][0][k], v);
        }
        for invalid in ["month=0", "month=13", "budae=invalid", "seonBokMu=X"] {
            assert!(matches!(
                Query::parse(&parse_query(&format!("sigungu=1&{invalid}"))),
                Err(SearchError::BadRequest(_))
            ));
        }
    }

    #[test]
    fn slot_json_matches_the_upstream_fixture_and_clients() {
        let slot = serde_json::to_value(raw().analyze(Some(3))).unwrap();
        assert_eq!(slot["institutionCode"], 30000556);
        assert_eq!(slot["insName"], "강남구청");
        assert_eq!(slot["insType"], "지방자치단체");
        assert_eq!(slot["restrictions"], json!(["정신과질환"]));
        assert_eq!(slot["firstChoiceRate"], 181.0);
        assert_eq!(slot["secondChoiceRate"], 91.0);
        assert_eq!(slot["maxStackLabel"], "3스택+");
        assert_eq!(slot["maxStackRate"], 23.0);
        assert_eq!(slot["myStackOdds"]["winProbPct"], 4.2);
        assert_eq!(slot["distanceM"], Value::Null);
    }

    #[test]
    fn highest_tier_checks_all_first_choices_before_second_choices() {
        let labels = [
            "3스택+",
            "2스택",
            "1스택",
            "0스택",
            "3스택(2지망)",
            "2스택(2지망)",
            "1스택(2지망)",
            "0스택(2지망)",
            "지원자 없음",
        ];
        for (index, label) in labels.into_iter().enumerate() {
            let mut slot = raw();
            let p = &mut slot.plan;
            p.vacancy = 3;
            for (i, field) in [
                &mut p.first3,
                &mut p.first2,
                &mut p.first1,
                &mut p.first0,
                &mut p.second3,
                &mut p.second2,
                &mut p.second1,
                &mut p.second0,
            ]
            .into_iter()
            .enumerate()
            {
                *field = if i >= index { 5 } else { 0 };
            }
            let slot = slot.analyze(None);
            assert_eq!(slot.max_stack_label, label);
            assert_eq!(slot.max_stack_rate, if index == 8 { 0.0 } else { 1.7 });
            assert!(slot.my_stack_odds.is_none());
        }
    }

    #[test]
    fn prospective_applicant_competes_only_after_higher_stacks() {
        let first = [12, 15, 9, 4];
        for (stack, higher, same, seats, pct, tier) in [
            (0, 28, 12, 0, 0.0, "impossible"),
            (1, 13, 15, 2, 12.5, "reach"),
            (2, 4, 9, 11, 100.0, "safe"),
            (3, 0, 4, 15, 100.0, "safe"),
        ] {
            let o = odds(15, first, stack);
            assert_eq!(
                (o.higher, o.same, o.remaining_seats, o.win_prob_pct, o.tier),
                (higher, same, seats, pct, tier)
            );
        }
        for (same, pct, tier) in [
            (0, 100.0, "safe"),
            (1, 50.0, "favorable"),
            (4, 20.0, "contended"),
            (5, 16.7, "reach"),
        ] {
            let o = odds(1, [0, 0, 0, same], 3);
            assert_eq!((o.win_prob_pct, o.tier), (pct, tier));
        }
        assert_eq!(odds(1, [u32::MAX; 4], 3).same + 1, 1 + u64::from(u32::MAX));
        assert_eq!(odds(1, [u32::MAX; 4], 0).higher, 3 * u64::from(u32::MAX));
    }

    #[test]
    fn zero_vacancy_and_empty_round_are_defined() {
        let mut slot = raw();
        slot.plan.vacancy = 0;
        let result = analyze(vec![slot], &[], Some(3));
        assert_eq!(result.summary.low_competition_slots, 0);
        assert_eq!(result.summary.avg_first_choice_rate, 0.0);
        let s = &result.items[0];
        assert_eq!(
            (s.first_choice_rate, s.second_choice_rate, s.max_stack_rate),
            (0.0, 0.0, 0.0)
        );
        let odds = s.my_stack_odds.as_ref().unwrap();
        assert_eq!(
            (odds.win_prob_pct, odds.tier, odds.label.as_str()),
            (0.0, "impossible", "상위스택 마감 (0%)")
        );

        let empty = analyze(serde_json::from_str("[]").unwrap(), &[], None);
        assert_eq!(empty.total, 0);
        assert!(empty.items.is_empty());
        assert_eq!(empty.summary.total_vacancy, 0);
        assert_eq!(empty.summary.avg_first_choice_rate, 0.0);
    }

    #[test]
    fn restrictions_exclude_slots_from_all_summary_metrics() {
        let mut welfare = raw();
        welfare.institution.inst_type = "사회복지시설".into();
        welfare.institution.restrict_diseases.clear();
        let mut eligible = raw();
        eligible.institution.restrict_diseases.clear();
        eligible.plan.vacancy = 3;
        eligible.plan.first_choice_applicants = 2;
        let mut busy = raw();
        busy.institution.restrict_diseases.clear();
        let result = analyze(
            vec![raw(), welfare, eligible, busy],
            &[ProfileFilter::Mental, ProfileFilter::NoWelfare],
            None,
        );
        assert_eq!((result.total, result.filtered_out), (4, 2));
        let s = result.summary;
        assert_eq!((s.total_slots, s.eligible_slots, s.filtered_out), (4, 2, 2));
        assert_eq!(
            (
                s.total_vacancy,
                s.total_first_choice,
                s.low_competition_slots
            ),
            (4, 183, 1)
        );
        assert_eq!(s.avg_first_choice_rate, 45.8);
    }

    #[test]
    fn history_fixture_orders_plans_and_records_and_handles_missing_plans() {
        let mut old = raw();
        old.plan.year = 2021;
        old.plan.start_date = "2022-01-24".into();
        let mut later = raw();
        later.plan.start_date = "2027-03-01".into();
        let year_plans = serde_json::from_value(json!([
            {"id":1,"institutionCode":30000556,"year":2025,"vacancy":9,"serviceFieldCode":559,"serviceFieldName":"일반행정 지원"},
            {"year":2026,"vacancy":35,"serviceFieldName":"복지 지원"}
        ])).unwrap();
        let report = history_report(vec![old, raw(), later], year_plans);
        assert_eq!(
            report
                .records
                .iter()
                .map(|s| s.plan.start_date.as_str())
                .collect::<Vec<_>>(),
            ["2027-03-01", "2027-01-07", "2022-01-24"]
        );
        assert_eq!(
            (
                report.year_plans[0].year,
                report.year_plans[0].service_field_name.as_str()
            ),
            (2026, "복지 지원")
        );
        assert_eq!(report.summary.total_records, 3);
        assert_eq!(report.summary.avg_first_choice_rate, 181.0);
        let report = history_report(vec![raw()], vec![]);
        assert!(report.year_plans.is_empty());
        assert_eq!(report.records.len(), 1);
    }

    #[test]
    fn distances_join_by_code_and_geocode_each_eligible_address_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut items: Vec<_> = [11, 12, 13, 14, 15, 11]
            .map(|code| {
                let mut slot = raw().analyze(None);
                slot.institution_code = code;
                slot
            })
            .into();
        let institutions: Vec<_> = [
            (12, "같은 주소"),
            (11, "같은 주소, *근무지"),
            (13, "검색 실패"),
            (14, "*참고"),
            (999, "필터 제외"),
        ]
        .map(|(code, address)| RawInstitution {
            institution_code: code,
            address: Some(address.into()),
            ..Default::default()
        })
        .into();
        let called = AtomicUsize::new(0);
        attach_distances(&mut items, &institutions, |address| {
            called.fetch_add(1, Ordering::Relaxed);
            match address {
                "같은 주소" => Some(1234),
                "검색 실패" => None,
                _ => panic!("unexpected address: {address}"),
            }
        });
        assert_eq!(called.load(Ordering::Relaxed), 2);
        assert_eq!(
            items.iter().map(|s| s.distance_m).collect::<Vec<_>>(),
            [Some(1234), Some(1234), None, None, None, Some(1234)]
        );
    }

    #[test]
    fn invalid_queries_fail_before_network_access() {
        for query in [
            "",
            "sigungu=abc",
            "sigungu=4294967296",
            "sigungu=11680&year=",
            "sigungu=1&year=2020",
            "sigungu=1&year=2027",
            "sigungu=1&round=0",
            "sigungu=1&round=3",
            "sigungu=1&myStack=-1",
            "sigungu=1&myStack=4",
            "sigungu=1&filters=unknown",
        ] {
            assert!(
                matches!(
                    Query::parse(&parse_query(query)),
                    Err(SearchError::BadRequest(_))
                ),
                "{query}"
            );
        }
        let params = parse_query("sigungu=11680&address=++");
        let q = Query::parse(&params).unwrap();
        assert_eq!(
            (q.year, q.round, q.my_stack, q.address),
            (2026, 1, None, None)
        );
        let params =
            parse_query("sigungu=1&year=2021&round=2&myStack=0&filters=mental&filters=no_welfare");
        let q = Query::parse(&params).unwrap();
        assert_eq!(
            (q.year, q.round, q.my_stack, q.filters.len()),
            (2021, 2, Some(0), 2)
        );
        let backend = Backend::new(crate::service::KakaoKey::from_option(None));
        for query in ["", "code=0", "code=-2", "code=1.5", "code=abc"] {
            assert!(matches!(
                history(&backend, &parse_query(query)),
                Err(SearchError::BadRequest(_))
            ));
        }
    }
}
