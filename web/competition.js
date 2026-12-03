(() => {
  "use strict";

  const byId = (id) => document.getElementById(id);
  const form = byId("search-form");
  const tabs = [...document.querySelectorAll('.view-tabs [role="tab"]')];
  const district = byId("sigungu-select");
  const panel = byId("competition-panel");
  const address = byId("address-input");
  const year = byId("comp-year");
  const round = byId("comp-round");
  const stack = byId("comp-stack");
  const sort = byId("comp-sort");
  const search = byId("comp-search");
  const second = byId("comp-second");
  const dialog = byId("institution-history");
  let report = null;
  let queryKey = "";
  let pending = null;
  let historyRequest = null;

  function element(tag, text, className) {
    const node = document.createElement(tag);
    if (text != null) node.textContent = text;
    if (className) node.className = className;
    return node;
  }

  function calendarControls(prefix, refresh) {
    const strip = byId(prefix + "-months");
    const field = byId(prefix + "-field");
    const budae = byId(prefix + "-budae");
    let month = "";
    let totals = [];
    function months() {
      strip.replaceChildren(...Array.from({ length: 13 }, (_, i) => {
        const value = i ? String(i) : "";
        const label = i ? i + "월" + (totals.length ? " (" + totals[i - 1] + ")" : "") : "전체";
        const button = element("button", label, "month-chip");
        button.type = "button";
        if (i && totals.length && prefix === "comp") {
          const bar = element("progress");
          bar.max = Math.max(1, ...totals);
          bar.value = totals[i - 1];
          bar.setAttribute("aria-hidden", "true");
          button.append(bar);
        }
        button.setAttribute("aria-pressed", String(month === value));
        button.onclick = () => {
          month = value;
          months();
          strip.children[i].focus();
          refresh();
        };
        return button;
      }));
    }
    function fields(names, selected) {
      field.replaceChildren(new Option("전체 분야", ""));
      for (const name of new Set([...names, selected].filter(Boolean))) field.add(new Option(name, name));
      field.value = selected;
    }
    months();
    return {
      values: () => ({ month, budae: budae.value, serviceField: field.value }),
      apply(state) {
        if ("month" in state) month = /^(?:[1-9]|1[0-2])$/.test(state.month) ? String(state.month) : "";
        if (["all","nonsan","other","none"].includes(state.budae)) budae.value = state.budae;
        if ("serviceField" in state) fields(Array.from(field.options, o => o.value), state.serviceField || "");
        months();
      },
      render(counts, names) {
        totals = counts || [];
        months();
        fields(names || [], field.value);
      }
    };
  }
  const calendar = calendarControls("comp", () => loadCompetition());

  function fieldPills(names) {
    return (names || []).map(name => {
      const pill = element("span", name, "type-pill");
      pill.title = "기관 연간 계획 기준";
      return pill;
    });
  }

  async function getJSON(url, signal, payload) {
    const response = await fetch(url, payload ? {signal, method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(payload)} : {signal});
    const body = await response.json();
    if (!response.ok) throw new Error(body.error || "조회에 실패했습니다 (HTTP " + response.status + ").");
    return body;
  }

  function selectTabById(tabId) {
    const tab = tabs.find(b => b.id === tabId);
    if (!tab) return;
    for (const b of tabs) {
      const active = b === tab;
      b.setAttribute("aria-selected", String(active));
      b.tabIndex = active ? 0 : -1;
      byId(b.getAttribute("aria-controls")).hidden = !active;
      document.body.classList.toggle(b.id.replace("-tab", "-active"), active);
    }
    const hints = {"competition-tab": "distance-hint", "zone-tab": "zone-address-hint", "portfolio-tab": "portfolio-address-hint"};
    address.required = tabId === "commute-tab" || tabId === "zone-tab";
    address.setAttribute("aria-describedby", ["privacy-hint", hints[tabId]].filter(Boolean).join(" "));
    if (tabId === "competition-tab") loadCompetition();
    if (tabId === "zone-tab") window.gongikZoneMap.onSelect();
    if (tabId === "portfolio-tab") window.gongikPortfolio.onSelect();
  }
  window.gongikTabs = { selectTabById };
  tabs.forEach((tab, i) => {
    tab.addEventListener("click", () => selectTabById(tab.id));
    tab.addEventListener("keydown", event => {
      const next = {Home: 0, End: tabs.length - 1, ArrowLeft: (i + tabs.length - 1) % tabs.length,
        ArrowRight: (i + 1) % tabs.length}[event.key];
      if (next == null) return;
      event.preventDefault();
      tabs[next].focus();
      selectTabById(tabs[next].id);
    });
  });

  async function loadCompetition(force = false) {
    if (panel.hidden) return;
    const sigungu = byId("sigungu-select").value;
    const status = byId("comp-status");
    if (!sigungu) {
      status.textContent = "경쟁률을 조회할 시·군·구를 선택해 주세요.";
      return;
    }
    const params = new URLSearchParams({ sigungu, year: year.value, round: round.value });
    if (address.value.trim()) params.set("address", address.value.trim());
    if (stack.value !== "") params.set("myStack", stack.value);
    const filters = new FormData(form).getAll("filter");
    if (filters.length) params.set("filters", filters.join(","));
    for (const [name, value] of Object.entries(calendar.values())) if (value) params.set(name, value);
    params.set("seonBokMu", byId("comp-seon").value);
    const key = params.toString();
    if (key === queryKey && (!force || pending)) return;
    if (pending) pending.abort();
    const request = new AbortController();
    pending = request;
    queryKey = key;
    report = null;
    byId("comp-results").hidden = true;
    byId("comp-summary").hidden = true;
    status.textContent = params.has("address") ? "경쟁률과 직선거리를 조회하고 있습니다…" : "경쟁률을 조회하고 있습니다…";
    try {
      const data = await getJSON("/api/competition", request.signal, Object.fromEntries(params));
      if (request.signal.aborted) return;
      report = data;
      sort.querySelector('[value="stack"]').disabled = !params.has("myStack");
      sort.querySelector('[value="distance"]').disabled = !params.has("address");
      if (sort.selectedOptions[0].disabled) sort.value = "low";
      calendar.render(data.monthVacancy, data.availableServiceFields);
      renderSummary(data.summary);
      renderRows();
      status.textContent = "";
      byId("comp-results").hidden = false;
    } catch (err) {
      if (request.signal.aborted) return;
      queryKey = "";
      status.textContent = "조회 실패 · 다시 시도 (" + err.message + ") ";
      const retry = element("button", "다시 시도", "secondary-action");
      retry.type = "button";
      retry.onclick = () => loadCompetition(true);
      status.append(retry);
    } finally {
      if (pending === request) pending = null;
    }
  }

  form.addEventListener("submit", (event) => {
    if (!panel.hidden) {
      event.preventDefault();
      loadCompetition(true);
    }
  });
  form.addEventListener("change", (event) => {
    if (event.target === stack) sort.value = stack.value === "" ? "low" : "stack";
    loadCompetition();
  });

  function rateText(rate) {
    return rate.toFixed(1) + ":1";
  }

  function fetchedTime() {
    return new Date(report.fetchedAtMs).toLocaleTimeString("ko-KR", {hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23"});
  }

  function renderSummary(s) {
    const list = byId("comp-summary");
    list.replaceChildren();
    const metrics = [
      ["조건 부합 / 전체 소집일", s.eligibleSlots + " / " + s.totalSlots, "필터 제외 " + s.filteredOut + "건"],
      ["마지막 조회 시각:", fetchedTime()],
      ["총 정원", s.totalVacancy + "명"],
      ["1지망 지원", s.totalFirstChoice + "명"],
      ["평균 1지망 경쟁률", s.totalVacancy ? rateText(s.avgFirstChoiceRate) : "—", "1지망 지원자 합계 ÷ 정원 합계"],
      ["1지망 정원 이하", s.lowCompetitionSlots + "건"],
    ];
    for (const [label, value, detail] of metrics) {
      const group = element("div");
      group.append(element("dt", label), element("dd", value));
      if (detail) group.lastChild.append(element("small", detail));
      list.append(group);
    }
    list.hidden = false;
  }

  function roundName(value) {
    return Number(value) === 1 ? "재학생입영원" : "본인선택";
  }

  function switchButton(y, r) {
    const button = element("button", r === Number(round.value) ? y + "년 같은 회차 보기" : roundName(r) + " 보기", "secondary-action");
    button.type = "button";
    button.addEventListener("click", () => {
      year.value = String(y);
      round.value = String(r);
      year.focus();
      loadCompetition();
    });
    return button;
  }

  function showEmpty() {
    const empty = byId("comp-empty");
    empty.replaceChildren();
    if (report.total === 0) {
      const y = Number(year.value);
      const r = Number(round.value);
      empty.append(element("p", byId("sigungu-select").selectedOptions[0].textContent + " " + y + "년 " + roundName(r) + " 집계 자료가 없습니다"));
      const actions = element("div", null, "empty-actions");
      actions.append(switchButton(y > 2021 ? y - 1 : y + 1, r), switchButton(y, r === 1 ? 2 : 1));
      empty.append(element("small", "마지막 조회 시각: " + fetchedTime()), actions);
    } else {
      empty.append(element("p", "조건에 맞는 소집일 없음"));
      const reset = element("button", "로컬 필터 초기화", "secondary-action");
      reset.type = "button";
      reset.onclick = () => {
        search.value = "";
        calendar.apply({month: "", budae: "all", serviceField: ""});
        byId("comp-seon").value = "all";
        byId("filter-reset-btn").click();
        loadCompetition(true);
      };
      empty.append(reset);
    }
  }

  function compare(a, b) {
    const dateOrder = a.startDate.localeCompare(b.startDate) || a.insName.localeCompare(b.insName, "ko");
    if (sort.value === "date") return dateOrder;
    if (sort.value === "stack") return a.myStackCounts.same - b.myStackCounts.same || dateOrder;
    if (sort.value === "distance") return (a.distanceM ?? Infinity) - (b.distanceM ?? Infinity) || dateOrder;
    if (!a.vacancy || !b.vacancy) return Number(!a.vacancy) - Number(!b.vacancy) || dateOrder;
    const rateOrder = a.firstChoiceApplicants / a.vacancy - b.firstChoiceApplicants / b.vacancy;
    return (sort.value === "high" ? -rateOrder : rateOrder) || dateOrder;
  }

  function rateBadge(item, choice) {
    if (!item.vacancy) return element("span", "산출 불가", "type-pill");
    const count = item[choice + "ChoiceApplicants"];
    const color = count >= item.vacancy * 5 ? "rate-high" : count <= item.vacancy ? "rate-low" : "";
    return element("span", rateText(item[choice + "ChoiceRate"]), "rate-badge " + color);
  }

  function breakdown(item, choice) {
    const counts = [3, 2, 1, 0].map((n) => item[choice + n]);
    return element("span", counts.join(" / "), "stack-counts");
  }

  function institutionButton(code, name) {
    if (!code) return element("span", name || "기관명 미상", "inst-name");
    const button = element("button", name || "기관 이력", "inst-name institution-link");
    button.type = "button";
    button.setAttribute("aria-haspopup", "dialog");
    button.addEventListener("click", () => openHistory(code, button));
    return button;
  }
  function getState() {
    const {month, budae, serviceField} = calendar.values();
    return {year: year.value, round: round.value, month, budae, field: serviceField, seonBokMu: byId("comp-seon").value};
  }
  function applyPublicState(state) {
    for (const [control, value] of [[year,state.year], [round,state.round], [byId("comp-seon"),state.seonBokMu]]) {
      if ([...control.options].some(o => o.value === value)) control.value = value;
    }
    calendar.apply({...state, serviceField: state.field});
  }
  function visibleItems() {
    const needle = search.value.trim().toLocaleLowerCase();
    return (report?.items || []).filter(s => s.insName.toLocaleLowerCase().includes(needle)).sort(compare);
  }
  function exportCsvData() {
    return {filename: "소집일별-경쟁률.csv", headers: ["기관 코드","기관명","소집일","부대","정원","1지망 지원","2지망 지원","전공자 (별도)"],
      rows: visibleItems().map(i => [i.institutionCode,i.insName,i.startDate,i.budae,i.vacancy,i.firstChoiceApplicants,i.secondChoiceApplicants,i.jeonGongApplicants])};
  }
  window.competition = { institutionButton, calendarControls, fieldPills, getState, applyPublicState, exportCsvData };

  function cell(label, ...parts) {
    const td = element("td");
    td.dataset.label = label;
    td.append(...parts);
    return td;
  }

  function headingRow(row, labels) {
    row.replaceChildren(...labels.map((label) => {
      const th = element("th", label);
      th.scope = "col";
      return th;
    }));
  }

  function renderRows() {
    if (!report) return;
    const items = visibleItems();
    const request = new URLSearchParams(queryKey);
    const showStack = request.has("myStack");
    const showDistance = request.has("address");
    byId("comp-count").textContent = items.length + "개 소집일";
    byId("comp-table").hidden = !items.length;
    byId("comp-empty").hidden = !!items.length;
    if (!items.length) {
      showEmpty();
      return;
    }
    const stacks = "1지망 원천분류 3 / 2 / 1 / 0스택";
    const labels = ["기관명", "소집일", "정원", "1지망 경쟁률", stacks];
    if (showStack) labels.push("내 스택 지원 현황");
    if (second.checked) labels.push("2지망 경쟁률", "2지망 3 / 2 / 1 / 0스택");
    if (showDistance) labels.push("직선거리");
    headingRow(byId("comp-head"), labels);
    const body = document.createDocumentFragment();
    for (const item of items) {
      const row = element("tr");
      const name = element("div");
      name.append(institutionButton(item.institutionCode, item.insName), element("span", item.insType, "inst-meta"));
      name.append(...fieldPills(item.serviceFields), element("span", item.budae || "부대 미기재", "type-pill"));
      if (item.seonBokMuYn === "Y") name.append(element("span", "선복무", "type-pill"));
      if (item.jeonGongApplicants > 0) name.append(element("span", "전공 " + item.jeonGongApplicants + "명 (합계 별도)", "type-pill"));
      const commute = element("button", "통근·경로 확인", "secondary-action");
      commute.type = "button";
      commute.onclick = () => {
        if (address.value.trim()) {
          window.gongikZoneMap.openRouteDetail({address: address.value.trim(), sigungu: Number(district.value),
            code: item.institutionCode, name: item.name || item.insName, instAddress: item.address, workplaceNote: item.workplaceNote});
          return;
        }
        window.gongikTabs.selectTabById("commute-tab");
        byId("error-banner").textContent = "통근 경로를 확인하려면 출발지를 입력해 주세요.";
        byId("error-banner").classList.remove("hidden");
        address.focus();
      };
      name.append(commute, window.gongikPortfolio.bookmarkButton({institutionCode: item.institutionCode,
        sigunguCode: Number(request.get("sigungu")), name: item.insName, type: item.insType}));
      if (item.restrictions.length) name.append(element("span", "제한 · " + item.restrictions.join(", "), "inst-meta restrict-meta"));
      const first = element("div");
      first.append(rateBadge(item, "first"), element("small", item.firstChoiceApplicants + "명 지원", "sub-detail"));
      const stackCell = element("div");
      stackCell.append(breakdown(item, "first"), element("small",
        item.maxStackLabel + (item.vacancy && item.maxStackLabel !== "지원자 없음" ? " · " + rateText(item.maxStackRate) : ""), "sub-detail"));
      row.append(cell(labels[0], name), cell(labels[1], element("time", item.startDate)),
        cell(labels[2], element("span", item.vacancy + "명")), cell(labels[3], first), cell(stacks, stackCell));
      if (showStack) {
        const counts = item.myStackCounts;
        row.append(cell("내 스택 지원 현황", element("span", "같은 스택 " + counts.same + "명 · 상위 스택 " + counts.higher + "명")));
      }
      if (second.checked) {
        const details = element("div");
        details.append(rateBadge(item, "second"), element("small", item.secondChoiceApplicants + "명 지원", "sub-detail"));
        row.append(cell("2지망 경쟁률", details), cell("2지망 3 / 2 / 1 / 0스택", breakdown(item, "second")));
      }
      if (showDistance) {
        const m = item.distanceM;
        row.append(cell("직선거리", element("span", m == null ? "미확인" : item.isHqAddress ? "본청 약 " + (m / 1000).toFixed(2) + " km (실제 배치지 미정)" : m < 1000 ? m + " m" : (m / 1000).toFixed(2) + " km")));
      }
      body.append(row);
    }
    byId("comp-body").replaceChildren(body);
  }
  sort.addEventListener("change", renderRows);
  search.addEventListener("input", renderRows);
  second.addEventListener("change", renderRows);

  function historyTable(title, headers, rows) {
    const section = element("section");
    section.append(element("h3", title));
    if (!rows.length) {
      section.append(element("p", "표시할 자료가 없습니다.", "muted"));
      return section;
    }
    const wrap = element("div", null, "table-wrap");
    const table = element("table", null, "results-table");
    table.setAttribute("aria-label", title);
    headingRow(table.createTHead().insertRow(), headers);
    const body = table.createTBody();
    for (const values of rows) {
      const tr = body.insertRow();
      values.forEach((value, i) => tr.append(cell(headers[i], element("span", value))));
    }
    wrap.append(table);
    section.append(wrap);
    return section;
  }

  async function openHistory(code, button) {
    if (historyRequest) historyRequest.abort();
    const request = new AbortController();
    historyRequest = request;
    const content = byId("history-content");
    byId("history-title").textContent = button.textContent + " · 모집 이력";
    const status = element("p", "기관 이력을 조회하고 있습니다…");
    status.setAttribute("role", "status");
    content.replaceChildren(status);
    button.focus();
    if (!dialog.open) dialog.showModal();
    try {
      const data = await getJSON("/api/institution-history?code=" + encodeURIComponent(code), request.signal);
      if (request.signal.aborted) return;
      const s = data.summary;
      status.textContent = "모집 기록 " + s.totalRecords + "건 · 평균 1지망 경쟁률 " + (s.totalVacancy ? rateText(s.avgFirstChoiceRate) : "—");
      content.append(historyTable("연도별 복무분야 · 정원", ["연도", "복무분야", "정원"],
        data.yearPlans.map((p) => [p.year, p.serviceFieldName, p.vacancy + "명"])));
      content.append(historyTable("소집일별 역대 경쟁률", ["접수년도", "회차", "소집일", "정원", "1지망 경쟁률", "2지망 경쟁률"],
        data.records.map((r) => [r.year, roundName(r.round), r.startDate, r.vacancy + "명",
          r.vacancy ? rateText(r.firstChoiceRate) : "정원 없음", r.vacancy ? rateText(r.secondChoiceRate) : "정원 없음"])));
    } catch (err) {
      if (!request.signal.aborted) status.textContent = err.message;
    }
  }

  dialog.addEventListener("close", () => {
    if (historyRequest) historyRequest.abort();
    historyRequest = null;
  });
  dialog.addEventListener("click", (event) => {
    if (event.target !== dialog) return;
    const box = dialog.getBoundingClientRect();
    if (event.clientX < box.left || event.clientX > box.right || event.clientY < box.top || event.clientY > box.bottom) dialog.close();
  });
})();
