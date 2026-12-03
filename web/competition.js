(() => {
  "use strict";

  const byId = (id) => document.getElementById(id);
  const form = byId("search-form");
  const tabs = [byId("commute-tab"), byId("competition-tab")];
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

  async function getJSON(url, signal) {
    const response = await fetch(url, { signal });
    const body = await response.json();
    if (!response.ok) throw new Error(body.error || "조회에 실패했습니다 (HTTP " + response.status + ").");
    return body;
  }

  function selectTab(tab) {
    const active = tab === tabs[1];
    tabs.forEach((button) => {
      button.setAttribute("aria-selected", String(button === tab));
      button.tabIndex = button === tab ? 0 : -1;
    });
    panel.hidden = !active;
    byId("commute-panel").hidden = active;
    document.body.classList.toggle("competition-active", active);
    address.required = !active;
    if (active) {
      address.setAttribute("aria-describedby", "distance-hint");
      loadCompetition();
    } else {
      address.removeAttribute("aria-describedby");
    }
  }

  tabs.forEach((tab, i) => {
    tab.addEventListener("click", () => selectTab(tab));
    tab.addEventListener("keydown", (event) => {
      let next;
      switch (event.key) {
        case "Home": next = tabs[0]; break;
        case "End": next = tabs[1]; break;
        case "ArrowLeft":
        case "ArrowRight": next = tabs[1 - i]; break;
        default: return;
      }
      event.preventDefault();
      next.focus();
      selectTab(next);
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
      const data = await getJSON("/api/competition?" + key, request.signal);
      if (request.signal.aborted) return;
      report = data;
      sort.querySelector('[value="odds"]').disabled = !params.has("myStack");
      sort.querySelector('[value="distance"]').disabled = !params.has("address");
      if (sort.selectedOptions[0].disabled) sort.value = "low";
      renderSummary(data.summary);
      renderRows();
      status.textContent = "";
      byId("comp-results").hidden = false;
    } catch (err) {
      if (request.signal.aborted) return;
      queryKey = "";
      status.textContent = err.message;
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
    if (event.target === stack) sort.value = stack.value === "" ? "low" : "odds";
    loadCompetition();
  });

  function rateText(rate) {
    return rate.toFixed(1) + ":1";
  }

  function renderSummary(s) {
    const list = byId("comp-summary");
    list.replaceChildren();
    const metrics = [
      ["조건 부합 / 전체 소집일", s.eligibleSlots + " / " + s.totalSlots, "배정 제한 제외 " + s.filteredOut + "건"],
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
    const button = element("button", y + "(" + (y + 1) + " 소집) " + roundName(r), "secondary-action");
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
      empty.append(element("p", y + "년 " + roundName(r) + "의 공개된 모집 자료가 없습니다."));
      const actions = element("div", null, "empty-actions");
      actions.append(switchButton(y > 2021 ? y - 1 : y + 1, r), switchButton(y, r === 1 ? 2 : 1));
      empty.append(actions);
    } else {
      empty.textContent = report.items.length ? "입력한 기관명과 일치하는 소집일이 없습니다." : "선택한 배정 제한을 적용하면 남는 소집일이 없습니다.";
    }
  }

  function compare(a, b) {
    const dateOrder = a.startDate.localeCompare(b.startDate) || a.insName.localeCompare(b.insName, "ko");
    if (sort.value === "date") return dateOrder;
    if (sort.value === "odds") return b.myStackOdds.winProbPct - a.myStackOdds.winProbPct || dateOrder;
    if (sort.value === "distance") return (a.distanceM ?? Infinity) - (b.distanceM ?? Infinity) || dateOrder;
    if (!a.vacancy || !b.vacancy) return Number(!a.vacancy) - Number(!b.vacancy) || dateOrder;
    const rateOrder = a.firstChoiceApplicants / a.vacancy - b.firstChoiceApplicants / b.vacancy;
    return (sort.value === "high" ? -rateOrder : rateOrder) || dateOrder;
  }

  function rateBadge(item, choice) {
    if (!item.vacancy) return element("span", "정원 없음", "type-pill");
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
  window.competition = { institutionButton };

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
    const needle = search.value.trim().toLocaleLowerCase();
    const items = report.items.filter((s) => s.insName.toLocaleLowerCase().includes(needle)).sort(compare);
    const request = new URLSearchParams(queryKey);
    const showOdds = request.has("myStack");
    const showDistance = request.has("address");
    byId("comp-count").textContent = items.length + "개 소집일" + (showOdds && items.length ? " · 당첨 확률은 본인이 1지망으로 추가 지원할 때의 스택 기준 추정치입니다." : "");
    byId("comp-table").hidden = !items.length;
    byId("comp-empty").hidden = !!items.length;
    if (!items.length) {
      showEmpty();
      return;
    }
    const stacks = "1지망 3+ / 2 / 1 / 0스택";
    const labels = ["기관명", "소집일", "정원", "1지망 경쟁률", stacks];
    if (showOdds) labels.push("내 스택 당첨 확률");
    if (second.checked) labels.push("2지망 경쟁률", "2지망 3+ / 2 / 1 / 0스택");
    if (showDistance) labels.push("직선거리");
    headingRow(byId("comp-head"), labels);
    const body = document.createDocumentFragment();
    for (const item of items) {
      const row = element("tr");
      const name = element("div");
      name.append(institutionButton(item.institutionCode, item.insName), element("span", item.insType, "inst-meta"));
      if (item.restrictions.length) name.append(element("span", "제한 · " + item.restrictions.join(", "), "inst-meta restrict-meta"));
      const first = element("div");
      first.append(rateBadge(item, "first"), element("small", item.firstChoiceApplicants + "명 지원", "sub-detail"));
      const stackCell = element("div");
      stackCell.append(breakdown(item, "first"), element("small",
        item.maxStackLabel + (item.vacancy && item.maxStackLabel !== "지원자 없음" ? " · " + rateText(item.maxStackRate) : ""), "sub-detail"));
      row.append(cell(labels[0], name), cell(labels[1], element("time", item.startDate)),
        cell(labels[2], element("span", item.vacancy + "명")), cell(labels[3], first), cell(stacks, stackCell));
      if (showOdds) {
        const odds = item.myStackOdds;
        const colors = { safe: "odds-safe", favorable: "odds-safe", contended: "odds-contended", reach: "rate-high", impossible: "rate-high" };
        const badge = element("span", odds.label, "rate-badge " + colors[odds.tier]);
        const detail = element("div");
        detail.append(badge, element("small", "잔여 " + odds.remainingSeats + "석 · 같은 스택 " + (odds.same + 1) + "명(본인 포함)", "sub-detail"));
        row.append(cell("내 스택 당첨 확률", detail));
      }
      if (second.checked) {
        const details = element("div");
        details.append(rateBadge(item, "second"), element("small", item.secondChoiceApplicants + "명 지원", "sub-detail"));
        row.append(cell("2지망 경쟁률", details), cell("2지망 3+ / 2 / 1 / 0스택", breakdown(item, "second")));
      }
      if (showDistance) {
        const m = item.distanceM;
        row.append(cell("직선거리", element("span", m == null ? "미확인" : m < 1000 ? m + " m" : (m / 1000).toFixed(2) + " km")));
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
