(() => {
  "use strict";
  const id = (s) => document.getElementById(s);
  const el = (tag, text, cls) => {
    const n = document.createElement(tag);
    if (text != null) n.textContent = text;
    if (cls) n.className = cls;
    return n;
  };
  const svg = (tag, attrs = {}) => {
    const n = document.createElementNS("http://www.w3.org/2000/svg", tag);
    for (const [k, v] of Object.entries(attrs)) n.setAttribute(k, v);
    return n;
  };
  function button(text, run) {
    const n = el("button", text, "secondary-action");
    n.type = "button";
    n.addEventListener("click", run);
    return n;
  }
  const distance = (m) => m == null ? "미확인" : m < 1000 ? m + " m" : (m / 1000).toFixed(1) + " km";
  const modeText = { WALKING: "도보", SUBWAY: "지하철", BUS: "버스", BUS_AND_SUBWAY: "버스·지하철", CAR: "자동차" };
  const reasons = { auth_error: "경로 제공처 인증 오류", rate_limited: "경로 호출 한도 도달", no_route: "경로 없음", upstream_error: "경로 제공처 응답 오류", transit_key_missing: "대중교통 키 미설정", key_missing: "카카오 키 미설정", budget_skipped: "예산 초과로 경로 미조회", beyond_reach: "최대 탐색 거리 밖" };
  const {requestJson} = window.gongikApi;

  function makeMap(host, pins, legs = [], highlight = () => {}) {
    const width = 720, height = 320;
    const map = svg("svg", { viewBox: "0 0 720 320", class: "zone-svg", tabindex: 0, role: "group", "aria-label": "위치 지도. 방향키로 이동하고 더하기·빼기 키로 확대·축소합니다." });
    const controls = el("div", null, "zone-actions map-tools");
    let zoom = 1, cx = width / 2, cy = height / 2;
    function view() {
      map.setAttribute("viewBox", [cx - width / (2 * zoom), cy - height / (2 * zoom), width / zoom, height / zoom].join(" "));
    }
    const scale = (factor) => { zoom = Math.max(0.5, Math.min(12, zoom * factor)); view(); };
    const reset = () => { zoom = 1; cx = width / 2; cy = height / 2; view(); };
    for (const [text, label, action] of [["+", "지도 확대", () => scale(1.5)], ["−", "지도 축소", () => scale(1 / 1.5)], ["원래대로", "지도 원래대로", reset]]) {
      const b = button(text, action);
      b.setAttribute("aria-label", label);
      controls.append(b);
    }
    let drag;
    map.addEventListener("pointerdown", (e) => {
      if (e.button !== 0 || e.target.closest('[role="button"]')) return;
      drag = [e.clientX, e.clientY];
      map.setPointerCapture(e.pointerId);
    });
    map.addEventListener("pointermove", (e) => {
      if (!drag) return;
      const units = map.getScreenCTM()?.a || 1;
      cx -= (e.clientX - drag[0]) / units;
      cy -= (e.clientY - drag[1]) / units;
      drag = [e.clientX, e.clientY];
      view();
    });
    map.addEventListener("lostpointercapture", () => { drag = null; });
    map.addEventListener("keydown", (e) => {
      const delta = 40 / zoom;
      switch (e.key) {
        case "ArrowLeft": cx -= delta; break;
        case "ArrowRight": cx += delta; break;
        case "ArrowUp": cy -= delta; break;
        case "ArrowDown": cy += delta; break;
        case "+": case "=": scale(1.5); break;
        case "-": scale(1 / 1.5); break;
        case "Home": reset(); break;
        default: return;
      }
      e.preventDefault();
      view();
    });
    const points = pins.map((p) => p.at).concat(legs.flatMap((l) => l.points));
    const cos = Math.cos(points[0][1] * Math.PI / 180);
    let minX = Infinity, maxX = -Infinity, minY = Infinity, maxY = -Infinity;
    for (const [x, y] of points) {
      minX = Math.min(minX, x); maxX = Math.max(maxX, x);
      minY = Math.min(minY, y); maxY = Math.max(maxY, y);
    }
    const ratio = Math.min((width - 84) / Math.max(0.001, (maxX - minX) * cos), (height - 66) / Math.max(0.001, maxY - minY));
    const project = ([x, y]) => [width / 2 + (x - (minX + maxX) / 2) * cos * ratio, height / 2 - (y - (minY + maxY) / 2) * ratio];
    legs.forEach((leg, i) => {
      if (leg.points.length < 2) return;
      const line = svg("polyline", { points: leg.points.map((p) => project(p).join(",")).join(" "), class: "zone-leg", "data-mode": leg.mode, "data-leg": i, tabindex: 0, role: "img", "aria-label": leg.label });
      for (const ev of ["pointerenter", "focus"]) line.addEventListener(ev, () => highlight(i));
      for (const ev of ["pointerleave", "blur"]) line.addEventListener(ev, () => highlight(null));
      map.append(line);
    });
    for (const pin of pins) {
      const [x, y] = project(pin.at);
      const g = svg("g", { transform: "translate(" + x + " " + y + ")", class: "zone-pin", "data-kind": pin.kind, "aria-label": pin.label, role: pin.open ? "button" : "img" });
      const title = svg("title");
      title.textContent = pin.label;
      g.append(title);
      if (pin.open) g.append(svg("circle", { r: 14, fill: "transparent", stroke: "none" }));
      if (pin.kind === "hq") {
        g.append(svg("circle", { r: 12, class: "hq-halo" }), svg("path", { d: "M0 -8L8 0L0 8L-8 0Z" }));
      } else {
        g.append(svg("circle", { r: pin.kind === "origin" ? 8 : 6 }));
        if (pin.kind === "origin") g.append(svg("circle", { r: 2.5, class: "origin-center" }));
      }
      if (pin.open) {
        g.setAttribute("tabindex", "0");
        g.addEventListener("click", pin.open);
        g.addEventListener("keydown", (e) => {
          if (e.key === "Enter" || e.key === " ") { e.preventDefault(); pin.open(); }
        });
      }
      map.append(g);
    }
    host.replaceChildren(controls, map);
  }

  const dialog = id("route-detail-dialog");
  let detailRequest;
  dialog.addEventListener("close", () => detailRequest?.abort());
  dialog.addEventListener("click", (event) => {
    if (event.target !== dialog || (event.clientX === 0 && event.clientY === 0)) return;
    const box = dialog.getBoundingClientRect();
    if (event.clientX < box.left || event.clientX > box.right || event.clientY < box.top || event.clientY > box.bottom) dialog.close();
  });
  function detailView(data, host) {
    const dest = data.destination;
    const heading = el("p", data.origin.label + " → " + (dest.name || dest.address));
    host.replaceChildren(heading);
    if (dest.isHqAddress && !data.unlocated) host.append(el("p", "본청 주소 기준 핀 · 실제 배치 학교/역사는 소집 후 지정됩니다.", "zone-warning"));
    if (dest.workplaceNote) host.append(el("p", dest.workplaceNote));
    if (data.unlocated) { host.append(el("p", data.reason)); return; }
    const tabs = el("div", null, "zone-actions route-tabs");
    tabs.setAttribute("role", "tablist");
    tabs.setAttribute("aria-label", "상세 교통수단");
    const panel = el("section");
    panel.id = "route-mode-panel";
    panel.setAttribute("role", "tabpanel");
    host.append(tabs, panel);
    function show(mode) {
      Array.from(tabs.children).forEach((b) => {
        b.setAttribute("aria-selected", String(b.dataset.mode === mode));
        b.tabIndex = b.dataset.mode === mode ? 0 : -1;
      });
      panel.setAttribute("aria-labelledby", "detail-" + mode);
      const route = data[mode];
      const steps = route ? (mode === "car" ? route.guides : route.steps) : [];
      const legs = !route ? [] : mode === "car"
        ? [{ mode: "CAR", label: "자동차 경로", points: route.pathPoints }]
        : steps.map((s, i) => ({ mode: s.stepType, label: (i + 1) + "구간 " + s.modeLabel, points: s.pathPoints }));
      const mapHost = el("div"), list = el("ol", null, "route-step-list");
      function highlight(i) {
        mapHost.querySelectorAll("[data-leg]").forEach((node) => node.classList.toggle("leg-active", Number(node.dataset.leg) === i));
        Array.from(list.children).forEach((li, j) => li.classList.toggle("leg-active", i != null && (mode === "car" || i === j)));
      }
      panel.replaceChildren();
      if (route) {
        const info = [route.minutes + "분", mode === "car" ? route.km + " km" : "환승 " + route.transfers + "회", "직선 " + distance(data.straightDistanceM)];
        if (mode === "transit") info.push(route.fare.toLocaleString() + "원");
        panel.append(el("p", info.join(" · ")));
      } else panel.append(el("p", reasons[data[mode + "Reason"]] || "경로 미확인"));
      const missing = legs.flatMap((l, index) => l.points.length < 2 ? [index + 1] : []);
      if (!legs.length || missing.length) {
        const banner = "상세 경로 도형이 제공되지 않아 출발지·기관 핀만 표시합니다.";
        panel.append(el("p", missing.length === legs.length ? banner
          : missing.join(", ") + "번 구간은 " + banner + " 다른 구간은 제공된 도형을 표시합니다.", "banner banner-info"));
      }
      panel.append(mapHost, list);
      const pins = [{ at: [data.origin.x, data.origin.y], kind: "origin", label: "내 출발지" },
        { at: [dest.x, dest.y], kind: dest.isHqAddress ? "hq" : "site", label: dest.name + (dest.isHqAddress ? " · 본청 주소 기준" : " · 확정 근무지") }];
      makeMap(mapHost, pins, legs, highlight);
      for (const [i, s] of steps.entries()) {
        const li = el("li");
        li.tabIndex = 0;
        if (mode === "transit") {
          const labels = [s.modeLabel, ...s.vehicles.map((v) => [v.vehicleType, v.name].filter(Boolean).join(" "))];
          li.append(el("strong", labels.join(" · "), "type-pill"));
          if (s.startStop) li.append(el("p", s.startStop + " → " + s.endStop));
          const metrics = [];
          if (s.minutes != null) metrics.push(s.minutes + "분");
          if (s.distanceM != null) metrics.push(distance(s.distanceM));
          if (metrics.length) li.append(el("span", metrics.join(" · "), "inst-meta"));
          if (s.stops.length) {
            const details = el("details"), stops = el("ol");
            details.append(el("summary", "총 " + s.stopCount + "개 정거장 펼치기"), stops);
            s.stops.forEach((name) => stops.append(el("li", name)));
            li.append(details);
          }
        } else {
          li.append(el("strong", s.name || "자동차 안내"));
          if (s.distanceM != null) li.append(el("span", distance(s.distanceM), "inst-meta"));
        }
        if (s.guidance) li.append(el("p", s.guidance));
        for (const ev of ["pointerenter", "focusin"]) li.addEventListener(ev, () => highlight(mode === "car" ? 0 : i));
        for (const ev of ["pointerleave", "focusout"]) li.addEventListener(ev, () => highlight(null));
        list.append(li);
      }
      if (route && !steps.length) panel.append(el("p", "제공된 구간 안내가 없습니다.", "hint"));
    }
    for (const [mode, name] of [["transit", "대중교통 상세"], ["car", "자동차 경로"]]) {
      const tab = button(name, () => show(mode));
      tab.id = "detail-" + mode;
      tab.dataset.mode = mode;
      tab.setAttribute("role", "tab");
      tab.setAttribute("aria-controls", panel.id);
      tabs.append(tab);
    }
    tabKeys(tabs);
    show(data.transit || !data.car ? "transit" : "car");
  }
  async function openRouteDetail(params) {
    detailRequest?.abort();
    const req = new AbortController();
    detailRequest = req;
    const host = id("route-detail-content");
    host.textContent = "상세 경로를 조회하고 있습니다…";
    id("route-detail-title").textContent = (params.name || "기관") + " · 경로·지도 상세";
    if (!dialog.open) dialog.showModal();
    try {
      const fields = Object.fromEntries(Object.entries(params).filter(([, v]) => v != null && v !== ""));
      // Published addresses can include lengthy assignment notes. Look these up by institution code.
      if (fields.code && fields.sigungu && new TextEncoder().encode(fields.instAddress || "").length > 256) {
        delete fields.instAddress;
      }
      const data = await requestJson("/api/route-detail", {signal: req.signal, body: fields});
      if (!req.signal.aborted) detailView(data, host);
    } catch (err) {
      if (!req.signal.aborted) host.replaceChildren(el("p", err.message, "banner banner-error"), button("다시 시도", () => openRouteDetail(params)));
    }
  }

  // Use the existing region picker and national directory so cross-province neighbors can be added safely.
  const districts = new Map();
  const district = id("sigungu-select"), region = id("region-select");
  const neighbors = {
    11680: [11650,11710,11200,11590,"경기도 성남시 분당구","경기도 성남시 수정구"],
    11650: [11680,11590,11620,11170,"경기도 과천시","경기도 성남시 수정구","경기도 안양시 동안구"],
    11710: [11680,11740,11215,"경기도 성남시 수정구","경기도 하남시","경기도 성남시 분당구"],
    11740: [11710,11215,"경기도 하남시","경기도 구리시","경기도 남양주시"],
    11200: [11680,11215,11230,11140],
    11590: [11650,11620,11560,11170],
    11170: [11140,11440,11590,11650],
    11440: [11410,11170,11560,11380,"경기도 고양시 덕양구"],
    11380: [11410,11440,11110,"경기도 고양시 덕양구"],
    11215: [11200,11710,11260,11740,"경기도 구리시"],
    11260: [11230,11215,11350,"경기도 구리시","경기도 남양주시"],
    11350: [11320,11290,11260,"경기도 의정부시","경기도 구리시","경기도 남양주시"],
    11500: [11470,11440,11560,"경기도 김포시","경기도 부천시","인천광역시 계양구"],
    11470: [11500,11530,11560,"경기도 부천시","경기도 광명시"],
    11530: [11470,11560,11545,"경기도 광명시","경기도 부천시"],
    11545: [11530,11620,11560,"경기도 광명시","경기도 안양시 만안구"],
    11620: [11650,11590,11545,"경기도 과천시","경기도 안양시 동안구"],
    41135: ["경기도 성남시 수정구","경기도 성남시 중원구","경기도 용인시 수지구",11680,11710],
    41131: ["경기도 성남시 중원구","경기도 성남시 분당구",11710,11680,"경기도 하남시"],
    41290: [11650,11620,"경기도 안양시 동안구","경기도 의왕시","경기도 성남시 수정구"],
    41450: [11740,11710,"경기도 구리시","경기도 남양주시","경기도 성남시 수정구"],
    41310: [11260,11215,11740,"경기도 남양주시","경기도 하남시"],
    41210: [11530,11545,11470,"경기도 안양시 만안구","경기도 부천시"],
    41570: [11500,"인천광역시 계양구","인천광역시 서구","경기도 고양시 일산동구"],
    41281: [11380,11440,"경기도 고양시 일산동구","경기도 파주시"],
    41150: [11350,11320,"경기도 양주시","경기도 남양주시"],
    26350: [26500,26260,26710], 26500: [26350,26290,26470], 27260: [27140,27200,27110],
    28237: [28245,28200,28260,"경기도 부천시"],
    28245: [28237,28260,11500,"경기도 부천시","경기도 김포시"],
    30200: [30170,30230,30140], 29170: [29200,29155,29110], 31140: [31110,31200,31710],
  };
  function resetZoneMeta() {
    const monthSel = id("zone-month");
    if (monthSel) {
      for (const opt of monthSel.options) {
        const m = Number(opt.value);
        if (m >= 1 && m <= 12) opt.textContent = m + "월";
      }
    }
    const fieldList = id("zone-field-list");
    if (fieldList) fieldList.replaceChildren();
  }
  function updateChips() {
    const root = id("zone-chips");
    root.replaceChildren();
    for (const [code, name] of districts) {
      const b = button(name + " ×", () => { districts.delete(code); resetZoneMeta(); updateChips(); });
      b.setAttribute("aria-label", name + " 삭제");
      root.append(b);
    }
    id("zone-add").disabled = !district.value || districts.has(district.value) || districts.size >= 6;
    id("zone-neighbors").disabled = !district.value || districts.size >= 6;
  }
  function resolveDistrict(target) {
    const directory = window.gongikCommute?.getDirectory?.() || [];
    const key = String(target ?? "").trim();
    if (!key) return null;
    if (/^\d+$/.test(key)) {
      const fromDir = directory.find((d) => String(d.code) === key);
      if (fromDir) return { code: String(fromDir.code), name: fromDir.name };
      const opt = Array.from(district.options).find((o) => o.value === key);
      if (opt?.value) {
        const name = opt.textContent.startsWith(region.value) ? opt.textContent : region.value + " " + opt.textContent;
        return { code: opt.value, name };
      }
      return null;
    }
    const exact = directory.find((d) => d.name === key || d.subName === key);
    if (exact) return { code: String(exact.code), name: exact.name };
    const pref = directory.find((d) => d.name.startsWith(key));
    return pref ? { code: String(pref.code), name: pref.name } : null;
  }
  function add(target) {
    if (districts.size >= 6) return;
    const entry = resolveDistrict(target);
    if (entry && !districts.has(entry.code)) {
      districts.set(entry.code, entry.name);
    }
  }
  function recommendDistricts(seedCode, maxCount = 6) {
    const out = [];
    const seen = new Set();
    const pushTarget = (target) => {
      if (out.length >= maxCount) return;
      const entry = resolveDistrict(target);
      if (entry && !seen.has(entry.code)) {
        seen.add(entry.code);
        out.push(entry);
      }
    };
    pushTarget(seedCode);
    for (const target of neighbors[seedCode] || []) pushTarget(target);
    for (const opt of Array.from(district.options)) pushTarget(opt.value);
    return out;
  }
  function tabKeys(tabs) {
    tabs.addEventListener("keydown", (e) => {
      const buttons = Array.from(tabs.querySelectorAll('[role="tab"]'));
      const i = buttons.indexOf(e.target);
      if (i < 0) return;
      const next = { Home: 0, End: buttons.length - 1, ArrowLeft: (i + buttons.length - 1) % buttons.length, ArrowRight: (i + 1) % buttons.length }[e.key];
      if (next == null) return;
      e.preventDefault();
      e.stopPropagation();
      buttons[next].focus();
      buttons[next].click();
    }, true);
  }
  let zoneRequest;
  let lastZone;
  function routeText(i, mode) {
    const r = i[mode];
    if (!r) return reasons[i.reason || i[mode + "Reason"]] || "상세에서 조회";
    return mode === "car" ? "자동차 " + r.minutes + "분 · " + r.km + " km" :
      (modeText[r.mode] || "대중교통") + " " + r.minutes + "분 · 환승 " + r.transfers + "회 · " + r.fare.toLocaleString() + "원";
  }
  function itemActions(i, address) {
    const actions = el("div", null, "zone-actions");
    if (i.point) actions.append(button("경로·지도 상세", () => openRouteDetail({ address, sigungu: i.sigunguCode, code: i.institutionCode || undefined, name: i.name, instAddress: i.address, workplaceNote: i.workplaceNote })));
    if (!i.institutionCode) return actions;
    actions.append(window.gongikPortfolio.bookmarkButton(i), window.competition.institutionButton(i.institutionCode, i.name));
    return actions;
  }
  function renderZone(data, address) {
    lastZone = data;
    const monthSel = id("zone-month");
    if (Array.isArray(data.monthSummary2027)) {
      for (const opt of monthSel.options) {
        const m = Number(opt.value);
        if (m >= 1 && m <= 12) opt.textContent = m + "월 (" + (data.monthSummary2027[m - 1] || 0) + "명)";
      }
    }
    const fieldList = id("zone-field-list");
    if (fieldList) {
      fieldList.replaceChildren(...(data.availableServiceFields || []).map((f) => {
        const opt = document.createElement("option");
        opt.value = f;
        return opt;
      }));
    }
    const results = id("zone-results"), status = id("zone-status");
    const mode = data.mode, unknown = data.routeUnavailableItems.length + data.unlocatedItems.length;
    const summary = ["경로 확인 " + data.routeCheckedCount + "/" + data.candidateCount + "곳", data.maxMinutes + "분 이내 확정 " + data.withinCutoffItems.length + "곳", "시간 초과 " + data.overCutoffCount + "곳", "본청 기준 " + data.hqItems.length + "곳", "미확인/위치미정 " + unknown + "곳"];
    const scope = data.selectedSigungus.map((d) => d.name).join(", ");
    status.replaceChildren(el("strong", scope + " · " + (mode === "car" ? "자동차" : "대중교통")), el("div", summary.join(" · ")));
    results.replaceChildren();
    if (data.transitKeyMissing && mode === "transit") results.append(el("p", "대중교통 키가 없어 자동차 경로를 확인했습니다. 자동차 시간은 대중교통 순위에 포함하지 않습니다.", "banner banner-info"));
    const pins = [{ at: data.origin, kind: "origin", label: "내 출발지" }];
    const groups = [
      ["확정 근무지 " + data.maxMinutes + "분 이내 추천 랭킹", data.withinCutoffItems],
      ["본청 주소 기준 기관 (확정 순위 외 별도 표시)", data.hqItems],
      ["경로 미확인 후보", data.routeUnavailableItems],
      ["위치 미확정 · 별도 배정 기관", data.unlocatedItems],
    ];
    for (const [index, [title, items]] of groups.entries()) {
      const box = el(index === 2 ? "details" : "section", null, "card zone-card");
      box.append(el(index === 2 ? "summary" : "h2", title + " · " + items.length + "곳"));
      if (!items.length) box.append(el("p", "해당 기관이 없습니다.", "muted"));
      const list = el(index === 0 ? "ol" : "ul", null, "zone-list");
      for (const item of items) {
        const row = el("li"), name = el("h3", item.name);
        row.tabIndex = -1;
        row.append(name, el("span", [item.sigunguName, item.type].filter(Boolean).join(" · "), "inst-meta"));
        if (Array.isArray(item.restrictions) && item.restrictions.length > 0) {
          row.append(el("span", "제한 · " + item.restrictions.join(", "), "inst-meta restrict-meta"));
        }
        if (index === 1) row.append(el("strong", "본청까지 " + (mode === "transit" ? "대중교통" : "자동차") + " " + (item[mode] ? item[mode].minutes + "분" : routeText(item, mode)) + " · 실제 배치 학교/역 미정", "zone-hq-text"));
        else if (index !== 3) row.append(el("strong", routeText(item, mode)));
        if (item.point) {
          const secondary = mode === "transit" ? "car" : "transit";
          const label = secondary === "transit" ? "대중교통" : "자동차";
          row.append(el("span", "직선 " + distance(item.distanceM) + " · " + (item[secondary] ? routeText(item, secondary) : label + " " + routeText({ ...item, reason: null }, secondary)), "inst-meta"));
        }
        if (item.workplaceNote) row.append(el("p", item.workplaceNote, "hint"));
        if (item.serviceFields.length) row.append(el("p", item.serviceFieldYear + "년 기관 연간 계획 · " + item.serviceFields.join(", "), "hint"));
        const slots = el("details"), slotList = el("ul");
        slots.append(el("summary", "2027 티오 " + item.quota2027 + "명 · 소집 일정 " + item.slots2027.length + "건"), slotList);
        for (const s of item.slots2027) slotList.append(el("li", [s.startDate, s.budae || "부대 미기재", s.vacancy + "명", s.sigunguName].join(" · ")));
        row.append(slots, itemActions(item, address));
        list.append(row);
        if (index < 2 && item.point) {
          const mins = item[mode]?.minutes;
          const kind = index === 1 ? "hq" : mins <= 30 ? "near" : mins <= 45 ? "site" : "far";
          pins.push({ at: item.point, kind, label: item.name + (index === 1 ? " · 본청 주소 기준" : " · " + mins + "분"),
            open: () => { row.focus(); row.scrollIntoView({ block: "center" }); } });
        }
      }
      box.append(list);
      results.append(box);
    }
    makeMap(id("zone-map"), pins);
  }
  async function searchZone() {
    const input = id("address-input"), status = id("zone-status");
    zoneRequest?.abort();
    status.className = "status";
    if (!input.value.trim()) {
      lastZone = null;
      resetZoneMeta();
      id("zone-map").replaceChildren();
      id("zone-results").replaceChildren();
      input.focus();
      status.textContent = "출발지 주소를 입력하세요.";
      return;
    }
    if (!districts.size) {
      lastZone = null;
      resetZoneMeta();
      id("zone-map").replaceChildren();
      id("zone-results").replaceChildren();
      id("zone-add").focus();
      status.textContent = "시·군·구를 한 곳 이상 추가하세요.";
      return;
    }
    const params = { address: input.value.trim(), sigungus: [...districts.keys()].join(","), mode: id("zone-mode").value, maxMinutes: Number(id("zone-minutes").value), budae: id("zone-budae").value, serviceField: id("zone-field").value.trim(), filters: new FormData(id("search-form")).getAll("filter").join(",") };
    if (id("zone-month").value) params.month = Number(id("zone-month").value);
    const req = new AbortController();
    zoneRequest = req;
    lastZone = null;
    resetZoneMeta();
    id("zone-map").replaceChildren();
    id("zone-results").replaceChildren();
    status.textContent = "선택한 지역의 2027년 소집 계획과 경로를 확인하고 있습니다…";
    try {
      const data = await requestJson("/api/commute-zone", {signal: req.signal, body: params});
      if (!req.signal.aborted) {
        status.className = "status";
        renderZone(data, params.address);
      }
    } catch (err) {
      if (!req.signal.aborted) {
        status.className = "status banner banner-error";
        status.replaceChildren(el("span", err.message), button("다시 시도", () => searchZone()));
      }
    }
  }
  let seeded = false;
  function onSelect() {
    if (!id("zone-panel").hidden && district.value && !seeded) {
      add(district.value);
      seeded = true;
    }
    updateChips();
  }
  function getState() {
    return {sigungus: [...districts.keys()].join(","), mode: id("zone-mode").value, maxMin: id("zone-minutes").value,
      month: id("zone-month").value, budae: id("zone-budae").value, field: id("zone-field").value.trim()};
  }
  function applyPublicState(state, directory = []) {
    const dir = directory.length ? directory : (window.gongikCommute?.getDirectory?.() || []);
    const codes = (state.sigungus || "").split(",").filter(Boolean);
    let zoneCapNotice = "";
    if (codes.length && codes.every(v => /^\d+$/.test(v) && Number(v) > 0 && Number(v) <= 4294967295)) {
      seeded = true;
      districts.clear();
      for (const code of codes.slice(0, 6)) districts.set(code, dir.find(d => String(d.code) === code)?.name || [...district.options].find(o => o.value === code)?.textContent || code);
      if (codes.length > 6) {
        zoneCapNotice = "공유 링크의 통근권 지역은 최대 6곳까지 지원되어 앞의 6곳만 반영했습니다.";
      }
    }
    for (const [key, suffix] of [["month","month"], ["mode","mode"], ["maxMin","minutes"], ["budae","budae"]]) {
      const control = id("zone-" + suffix);
      if ([...control.options].some(o => o.value === state[key])) control.value = state[key];
    }
    id("zone-field").value = state.field || "";
    resetZoneMeta();
    updateChips();
    const status = id("zone-status");
    status.className = "status";
    if (zoneCapNotice) status.textContent = zoneCapNotice;
  }
  function exportCsvData() {
    const headers = ["구분","시·군·구","기관 코드","기관명","기관유형","2027 티오","직선거리(m)","자동차(분)","대중교통(분)"];
    const rows = [];
    for (const [key,label] of [["withinCutoffItems","확정"], ["hqItems","본청"], ["routeUnavailableItems","경로 미확인"], ["unlocatedItems","위치 미확정"]]) {
      for (const i of lastZone?.[key] || []) rows.push([label,i.sigunguName,i.institutionCode,i.name,i.type,i.quota2027,i.distanceM,i.car?.minutes,i.transit?.minutes]);
    }
    return {filename: "통합-통근권.csv", headers, rows};
  }
  for (let m = 1; m <= 12; m++) id("zone-month").add(new Option(m + "월", String(m)));
  district.addEventListener("change", onSelect);
  id("zone-add").addEventListener("click", () => { add(district.value); resetZoneMeta(); updateChips(); });
  id("zone-neighbors").addEventListener("click", () => {
    for (const entry of recommendDistricts(district.value, 6)) {
      if (districts.size >= 6) break;
      if (!districts.has(entry.code)) districts.set(entry.code, entry.name);
    }
    for (const opt of Array.from(district.options)) {
      if (districts.size >= 6) break;
      add(opt.value);
    }
    resetZoneMeta();
    updateChips();
  });
  id("search-form").addEventListener("submit", (e) => {
    if (id("zone-panel").hidden) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    searchZone();
  }, true);
  updateChips();
  window.gongikZoneMap = { reasons, onSelect, openRouteDetail, recommendDistricts, getState, applyPublicState, exportCsvData };
})();
