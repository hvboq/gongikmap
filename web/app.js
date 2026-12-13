(function () {
  "use strict";

  var form = document.getElementById("search-form");
  var addressInput = document.getElementById("address-input");
  var regionSelect = document.getElementById("region-select");
  var sigunguSelect = document.getElementById("sigungu-select");
  var limitSelect = document.getElementById("limit-select");
  var searchBtn = document.getElementById("search-btn");
  var allSigungus = [];
  var searchController = null;
  var searchSequence = 0;
  var only2027Input = document.getElementById("only-2027-input");
  var filterCheckboxes = Array.prototype.slice.call(
    form.querySelectorAll('input[name="filter"]')
  );
  var filterResetBtn = document.getElementById("filter-reset-btn");

  var errorBanner = document.getElementById("error-banner");
  var odsayBanner = document.getElementById("odsay-banner");
  var summarySection = document.getElementById("summary-section");
  var summaryOrigin = document.getElementById("summary-origin");
  var summaryStats = document.getElementById("summary-stats");
  var loadingSection = document.getElementById("loading-section");
  var resultsSection = document.getElementById("results-section");
  var resultsBody = document.getElementById("results-body");
  var emptyState = document.getElementById("empty-state");

  const calendar = window.competition.calendarControls("commute", refresh);
  const {requestJson} = window.gongikApi;
  const dateInput = document.getElementById("commute-start-date");
  const commutePanel = document.getElementById("commute-panel");
  let pendingPublicState;
  let lastSearch;
  let lastSearchSigungu = "";
  let lastSearchAddress = "";
  let lastSearchSignature = "";
  let commuteDebounce = null;
  function currentSearchSignature() {
    return [getSelectedFilters().join(","), String(only2027Input.checked), limitSelect.value].join("|");
  }
  for (const id of ["commute-budae", "commute-field", "commute-start-date"]) {
    document.getElementById(id).addEventListener("change", () => {
      if (addressInput.value.trim()) refresh();
    });
  }

  function refresh() { form.requestSubmit(searchBtn); }
  function scheduleCommuteRefresh() {
    if (!commutePanel || commutePanel.hidden || !(lastSearch || searchController) || !addressInput.value.trim()) return;
    clearTimeout(commuteDebounce);
    commuteDebounce = setTimeout(function () {
      if (!commutePanel.hidden && (lastSearch || searchController) && addressInput.value.trim()) {
        refresh();
      }
    }, 180);
  }
  limitSelect.addEventListener("change", scheduleCommuteRefresh);
  function getState() {
    return {region: regionSelect.value, sigungu: sigunguSelect.value, limit: limitSelect.value,
      only2027: only2027Input.checked, ...calendar.values(), startDate: dateInput.value};
  }
  function applyPublicState(state) {
    if (!allSigungus.length) { pendingPublicState = state; return; }
    const district = allSigungus.find(i => String(i.code) === String(state.sigungu));
    const targetRegion = district?.region || state.region;
    if (targetRegion && [...regionSelect.options].some(o => o.value === targetRegion)) {
      regionSelect.value = targetRegion;
      populateSigungusForRegion(regionSelect.value, state.sigungu);
    }
    if (["10","20","30"].includes(String(state.limit))) limitSelect.value = String(state.limit);
    if ("only2027" in state) only2027Input.checked = ![false, "false", "0", 0].includes(state.only2027);
    if ("startDate" in state) dateInput.value = state.startDate || "";
    calendar.apply(state);
    syncFilterUI();
  }
  function exportCsvData() {
    const headers = ["구분","기관 코드","기관명","기관유형","기관 주소","2027 티오","소집일","복무분야 (기관 연간 계획)","직선거리(m)","자동차(분)","대중교통(분)"];
    const rows = [];
    for (const [key, label] of [["items","확정"], ["unlocatedItems","위치 미확정"]]) {
      for (const i of lastSearch?.[key] || []) rows.push([i.isHqAddress ? "본청" : label,i.institutionCode,i.name,i.type,i.address,
        lastSearch.quota2027Known ? i.quota2027 : "미확인",i.slots2027.map(s => s.startDate).join(", "),i.serviceFields?.join(", "),i.distanceM,i.car?.minutes,i.transit?.minutes]);
    }
    return {filename: "티오-통근.csv", headers, rows};
  }
  window.gongikCommute = {
    getState,
    applyPublicState,
    refresh,
    onSelect: function () {
      if ((lastSearch || searchController) && addressInput.value.trim() && currentSearchSignature() !== lastSearchSignature) {
        refresh();
      }
    },
    exportCsvData,
    getDirectory: function () { return allSigungus.slice(); },
    getLastSearch: function () { return lastSearch ? { ...lastSearch, sigunguCode: lastSearchSigungu, originInput: lastSearchAddress } : null; },
  };

  function getSelectedFilters() {
    return filterCheckboxes
      .filter(function (cb) {
        return cb.checked;
      })
      .map(function (cb) {
        return cb.value;
      });
  }

  function syncFilterUI() {
    if (only2027Input) {
      var chip2027 = only2027Input.closest(".filter-chip");
      if (chip2027) {
        chip2027.classList.toggle("is-checked", only2027Input.checked);
      }
    }
    var anyChecked = false;
    filterCheckboxes.forEach(function (cb) {
      if (cb.checked) {
        anyChecked = true;
      }
      var chip = cb.closest(".filter-chip");
      if (chip) {
        chip.classList.toggle("is-checked", cb.checked);
      }
    });
    if (filterResetBtn) {
      filterResetBtn.classList.toggle("hidden", !anyChecked);
    }
  }

  if (only2027Input) {
    only2027Input.addEventListener("change", function () {
      syncFilterUI();
      scheduleCommuteRefresh();
    });
  }

  filterCheckboxes.forEach(function (cb) {
    cb.addEventListener("change", function () {
      syncFilterUI();
      scheduleCommuteRefresh();
    });
  });

  if (filterResetBtn) {
    filterResetBtn.addEventListener("click", function () {
      filterCheckboxes.forEach(function (cb) {
        cb.checked = false;
      });
      syncFilterUI();
      scheduleCommuteRefresh();
      form.dispatchEvent(new Event("change", { bubbles: true }));
    });
  }

  function showError(message) {
    errorBanner.textContent = message;
    errorBanner.classList.remove("hidden");
  }

  function clearError() {
    errorBanner.textContent = "";
    errorBanner.classList.add("hidden");
  }

  function setLoading(isLoading) {
    searchBtn.disabled = sigunguSelect.disabled;
    searchBtn.textContent = isLoading ? "검색 중..." : "검색";
    var loadingText = document.getElementById("loading-text");
    if (loadingText) {
      loadingText.textContent = isLoading ? "기관 좌표를 확인하고 경로를 조회하는 중입니다..." : "";
    }
    if (isLoading) {
      loadingSection.classList.remove("hidden");
    } else {
      loadingSection.classList.add("hidden");
    }
  }

  function formatDistance(meters) {
    if (typeof meters !== "number" || !isFinite(meters)) {
      return "-";
    }
    if (meters < 1000) {
      return Math.round(meters) + " m";
    }
    return (meters / 1000).toFixed(2) + " km";
  }

  function formatMinutes(minutes) {
    if (typeof minutes !== "number" || !isFinite(minutes)) {
      return "-";
    }
    var rounded = Math.round(minutes);
    if (rounded < 60) {
      return rounded + "분";
    }
    var h = Math.floor(rounded / 60);
    var m = rounded % 60;
    return m > 0 ? h + "시간 " + m + "분" : h + "시간";
  }

  function formatWon(fare) {
    if (typeof fare !== "number" || !isFinite(fare) || fare <= 0) {
      return "";
    }
    return fare.toLocaleString("ko-KR") + "원";
  }

  function makeCell(label, className) {
    var td = document.createElement("td");
    td.setAttribute("data-label", label);
    if (className) {
      td.className = className;
    }
    return td;
  }

  function renderQuota2027Cell(item, quota2027Known) {
    var td = makeCell("2027 티오", "num");
    if (typeof item.quota2027 === "number" && item.quota2027 > 0) {
      var badge = document.createElement("span");
      badge.className = "quota-badge";
      badge.textContent = item.quota2027 + "명";
      td.appendChild(badge);

      if (Array.isArray(item.slots2027) && item.slots2027.length > 0) {
        var shortLabels = item.slots2027.map(function (s) {
          return (
            String(s.startDate || "").replace(/^2027-/, "") +
            "(" +
            s.vacancy +
            ")"
          );
        });
        var text = shortLabels.slice(0, 2).join(" · ");
        if (shortLabels.length > 2) {
          text += " 외 " + (shortLabels.length - 2) + "회";
        }
        var sub = document.createElement("span");
        sub.className = "sub-detail";
        sub.textContent = text;
        td.appendChild(sub);

        const labels = item.slots2027.map(slot => slot.startDate + " · " + slot.vacancy + "명 · " + (slot.budae || "부대 미기재"));
        if (labels.length > 2) {
          const toggle = document.createElement("button");
          toggle.type = "button";
          toggle.className = "slot-expand-btn";
          toggle.textContent = "전체 소집일 보기";
          toggle.setAttribute("aria-expanded", "false");
          const list = document.createElement("ul");
          list.className = "slot-detail-list";
          list.hidden = true;
          for (const label of labels) {
            const li = document.createElement("li");
            li.textContent = label;
            list.append(li);
          }
          toggle.onclick = () => {
            list.hidden = !list.hidden;
            toggle.setAttribute("aria-expanded", String(!list.hidden));
            toggle.textContent = list.hidden ? "전체 소집일 보기" : "소집일 접기";
          };
          td.append(toggle, list);
        } else {
          sub.textContent = labels.join(" / ");
        }
      }
    } else {
      var none = document.createElement("span");
      none.className = "muted";
      none.textContent = quota2027Known === false ? "조회 불가" : "없음";
      td.appendChild(none);
    }
    return td;
  }

  function renderCarCell(item) {
    var td = makeCell("자동차", "num");
    if (item.car && typeof item.car.minutes === "number") {
      var main = document.createElement("span");
      main.textContent = formatMinutes(item.car.minutes);
      td.appendChild(main);

      if (typeof item.car.km === "number") {
        var sub = document.createElement("span");
        sub.className = "sub-detail";
        sub.textContent = item.car.km.toFixed(1) + " km";
        td.appendChild(sub);
      }
    } else {
      var na = document.createElement("span");
      na.className = "muted";
      na.textContent = window.gongikZoneMap.reasons[item.carReason] || "조회 불가";
      if (item.carReason) {
        na.title = item.carReason;
      }
      td.appendChild(na);
    }
    return td;
  }

  function renderTransitCell(item, globalTransitReason) {
    var td = makeCell("대중교통", "num");
    var reason = item.transitReason || globalTransitReason;

    if (item.transit && typeof item.transit.minutes === "number") {
      var main = document.createElement("span");
      main.textContent = formatMinutes(item.transit.minutes);
      td.appendChild(main);

      var parts = [];
      switch (item.transit.mode) {
        case "BUS": parts.push("버스"); break;
        case "SUBWAY": parts.push("지하철"); break;
        case "BUS_AND_SUBWAY": parts.push("버스+지하철"); break;
      }
      var fareText = formatWon(item.transit.fare);
      if (fareText) {
        parts.push(fareText);
      }
      if (typeof item.transit.transfers === "number") {
        parts.push("환승 " + item.transit.transfers + "회");
      }
      if (parts.length > 0) {
        var sub = document.createElement("span");
        sub.className = "sub-detail";
        sub.textContent = parts.join(" · ");
        td.appendChild(sub);
      }
    } else if (reason === "transit_key_missing" || reason === "odsay_key_missing") {
      var pill = document.createElement("span");
      pill.className = "key-pill";
      pill.textContent = "키 필요";
      td.appendChild(pill);
    } else {
      var na = document.createElement("span");
      na.className = "muted";
      na.textContent = window.gongikZoneMap.reasons[reason] || "조회 불가";
      if (reason) {
        na.title = reason;
      }
      td.appendChild(na);
    }
    return td;
  }

  function renderResults(data) {
    lastSearch = data;
    lastSearchSigungu = sigunguSelect.value;
    const sigunguCode = Number(sigunguSelect.value);
    const bookmark = item => window.gongikPortfolio.bookmarkButton({...item, sigunguCode});
    resultsBody.replaceChildren();
    calendar.render(data.monthSummary2027, data.availableServiceFields);
    const unlocated = data.unlocatedItems || [];
    document.getElementById("unlocated-section").hidden = !unlocated.length;
    const unlocatedList = document.getElementById("unlocated-items");
    unlocatedList.replaceChildren();
    for (const item of unlocated) {
      const block = document.createElement("article");
      const meta = document.createElement("p");
      meta.textContent = [item.type, item.address || item.workplaceNote, item.phone].filter(Boolean).join(" · ");
      const restrictEl = document.createElement("span");
      if (Array.isArray(item.restrictions) && item.restrictions.length > 0) {
        restrictEl.className = "inst-meta restrict-meta";
        restrictEl.textContent = "제한: " + item.restrictions.join(" · ");
      } else {
        restrictEl.className = "inst-meta restrict-ok";
        restrictEl.textContent = "선발제한 없음";
      }
      block.append(window.competition.institutionButton(item.institutionCode, item.name), bookmark(item),
        restrictEl, ...window.competition.fieldPills(item.serviceFields), meta, ...renderQuota2027Cell(item, data.quota2027Known).childNodes);
      unlocatedList.append(block);
    }

    var items = Array.isArray(data.items) ? data.items : [];
    var missingKey =
      data.transitReason === "transit_key_missing" ||
      data.transitReason === "odsay_key_missing" ||
      items.some(function (it) {
        return (
          it.transitReason === "transit_key_missing" ||
          it.transitReason === "odsay_key_missing"
        );
      });

    if (missingKey) {
      odsayBanner.classList.remove("hidden");
    } else {
      odsayBanner.classList.add("hidden");
    }

    if (data.origin && data.origin.address) {
      summaryOrigin.textContent = "기준 주소: " + data.origin.address;
    } else {
      summaryOrigin.textContent = "";
    }

    var prefix = data.only2027 !== false ? "2027 티오 기관 " : "전체 ";
    var statParts;
    if (typeof data.filteredOut === "number" && data.filteredOut > 0) {
      var matched = Math.max(0, (data.total || 0) - data.filteredOut);
      statParts = [
        prefix +
          (data.total || 0) +
          "개 중 조건 부합 " +
          matched +
          "개 (조건 제외 " +
          data.filteredOut +
          "개) · 상위 " +
          items.length +
          "개 표시",
      ];
    } else {
      statParts = [
        prefix + (data.total || 0) + "개 중 상위 " + items.length + "개 표시",
      ];
    }
    if (typeof data.skipped === "number" && data.skipped > 0) {
      statParts.push("좌표 미확인 " + data.skipped + "개");
    }
    summaryStats.textContent = statParts.join(" · ");
    summarySection.classList.remove("hidden");

    if (items.length === 0) {
      emptyState.textContent = unlocated.length > 0
        ? "확정 좌표가 있는 기관은 없으며, 아래 위치 미확정 · 별도 배정 기관에서 공석을 확인하세요."
        : "조건에 맞는 기관이 없습니다.";
      emptyState.classList.remove("hidden");
    } else {
      emptyState.classList.add("hidden");
    }

    items.forEach(function (item) {
      var tr = document.createElement("tr");

      // 기관명
      var nameTd = makeCell("기관명");
      var nameWrap = document.createElement("div");
      var nameEl = window.competition.institutionButton(item.institutionCode, item.name);
      nameWrap.append(nameEl, bookmark(item));

      if (Array.isArray(item.restrictions)) {
        var restrictEl = document.createElement("span");
        if (item.restrictions.length > 0) {
          restrictEl.className = "inst-meta restrict-meta";
          restrictEl.textContent = "제한: " + item.restrictions.join(" · ");
        } else {
          restrictEl.className = "inst-meta restrict-ok";
          restrictEl.textContent = "선발제한 없음";
        }
        nameWrap.appendChild(restrictEl);
      }

      if (item.workplaceNote) {
        var note = document.createElement("span");
        note.className = "inst-meta workplace-note";
        note.textContent = item.isHqAddress ? "실제 배치 학교/역 미정" : "근무지 별도배정";
        note.title = item.workplaceNote;
        nameWrap.appendChild(note);
      }
      nameWrap.append(...window.competition.fieldPills(item.serviceFields));
      nameTd.appendChild(nameWrap);
      tr.appendChild(nameTd);

      // 유형
      var typeTd = makeCell("유형");
      var typePill = document.createElement("span");
      typePill.className = "type-pill";
      typePill.textContent = item.type || "-";
      typeTd.appendChild(typePill);
      tr.appendChild(typeTd);

      // 주소
      var addrTd = makeCell("주소");
      addrTd.textContent = item.address || "-";
      tr.appendChild(addrTd);

      // 전화
      var phoneTd = makeCell("전화");
      var dial = item.phone ? item.phone.replace(/[^0-9+*#-]/g, "") : "";
      if (item.phone && /[0-9]/.test(dial)) {
        var link = document.createElement("a");
        link.className = "phone-link";
        link.href = "tel:" + dial;
        link.textContent = item.phone;
        phoneTd.appendChild(link);
      } else {
        var noPhone = document.createElement("span");
        noPhone.className = "muted";
        noPhone.textContent = item.phone || "-";
        phoneTd.appendChild(noPhone);
      }
      tr.appendChild(phoneTd);

      // 2027 티오
      tr.appendChild(renderQuota2027Cell(item, data.quota2027Known));

      // 직선거리
      var distTd = makeCell("직선거리", "num");
      distTd.textContent = item.isHqAddress ? "본청 약 " + (item.distanceM / 1000).toFixed(2) + " km" : formatDistance(item.distanceM);
      const route = document.createElement("button");
      route.type = "button";
      route.className = "secondary-action";
      route.textContent = "경로·지도";
      route.onclick = () => window.gongikZoneMap.openRouteDetail({address: addressInput.value.trim(), sigungu: Number(sigunguSelect.value),
        code: item.institutionCode || undefined, name: item.name || item.insName, instAddress: item.address, workplaceNote: item.workplaceNote});
      distTd.append(route);
      tr.appendChild(distTd);

      // 자동차
      tr.appendChild(renderCarCell(item));

      // 대중교통
      tr.appendChild(renderTransitCell(item, data.transitReason));

      resultsBody.appendChild(tr);
    });

    resultsSection.classList.remove("hidden");
    window.dispatchEvent(new CustomEvent("gongik:results-rendered", {detail: data}));
  }

  function populateSigungusForRegion(region, preferredCode) {
    var filtered = allSigungus.filter(function (item) {
      return item.region === region;
    });
    sigunguSelect.replaceChildren();
    if (filtered.length === 0) {
      sigunguSelect.replaceChildren(new Option("선택 가능 지역 없음", ""));
      sigunguSelect.disabled = true;
      searchBtn.disabled = true;
      return;
    }

    var preferredMatched = false;
    filtered.forEach(function (item) {
      var opt = document.createElement("option");
      opt.value = String(item.code);
      opt.textContent = item.subName || item.name;
      if (preferredCode && String(item.code) === String(preferredCode)) {
        opt.selected = true;
        preferredMatched = true;
      }
      sigunguSelect.appendChild(opt);
    });
    if (!preferredMatched && sigunguSelect.options.length > 0) {
      sigunguSelect.options[0].selected = true;
    }
    sigunguSelect.disabled = false;
    searchBtn.disabled = false;
    sigunguSelect.dispatchEvent(new Event("change", { bubbles: true }));
  }

  if (regionSelect) {
    regionSelect.addEventListener("change", function () {
      populateSigungusForRegion(regionSelect.value, "");
    });
  }

  sigunguSelect.addEventListener("change", () => {
    clearTimeout(commuteDebounce);
    searchSequence++;
    searchController?.abort();
    searchController = null;
    lastSearch = null;
    lastSearchSigungu = "";
    lastSearchSignature = "";
    setLoading(false);
    calendar.render([], []);
    for (const section of [summarySection, resultsSection, odsayBanner, emptyState]) section.classList.add("hidden");
    document.getElementById("unlocated-section").hidden = true;
    clearError();
  });

  function loadSigungus() {
    var regionError = document.getElementById("region-error");
    if (regionError) {
      regionError.classList.add("hidden");
      regionError.replaceChildren();
    }
    requestJson("/api/sigungus")
      .then(function (data) {
        if (!Array.isArray(data.items)) {
          throw new Error("지역 목록을 불러오지 못했습니다.");
        }
        allSigungus = data.items.map(function (item) {
          var region = item.region;
          var subName = item.subName;
          if (!region && item.name) {
            var parts = item.name.trim().split(/\s+/);
            region = parts[0] || "";
            subName = parts.slice(1).join(" ") || item.name;
          }
          return {
            code: item.code,
            name: item.name,
            region: region || "",
            subName: subName || item.name,
          };
        });

        var regions =
          Array.isArray(data.regions) && data.regions.length > 0
            ? data.regions.slice()
            : [];
        if (regions.length === 0) {
          allSigungus.forEach(function (item) {
            if (item.region && regions.indexOf(item.region) === -1) {
              regions.push(item.region);
            }
          });
        }

        if (regionSelect) {
          regionSelect.replaceChildren();
          regions.forEach(function (region) {
            var opt = document.createElement("option");
            opt.value = region;
            opt.textContent = region;
            regionSelect.appendChild(opt);
          });
          var defaultRegion =
            regions.indexOf("서울특별시") !== -1
              ? "서울특별시"
              : regions[0] || "";
          regionSelect.value = defaultRegion;
          regionSelect.disabled = regions.length === 0;
          populateSigungusForRegion(
            defaultRegion,
            defaultRegion === "서울특별시" ? "11680" : ""
          );
          window.gongikPortfolio.restoreFromUrl(allSigungus);
          if (pendingPublicState) { applyPublicState(pendingPublicState); pendingPublicState = null; }
        }
      })
      .catch(function (err) {
        if (regionSelect) {
          regionSelect.replaceChildren(new Option("불러오기 실패", ""));
        }
        sigunguSelect.replaceChildren(new Option("불러오기 실패", ""));
        window.gongikPortfolio.restoreFromUrl();
        var regionError = document.getElementById("region-error");
        var retryBtn = document.createElement("button");
        retryBtn.type = "button";
        retryBtn.className = "secondary-action";
        retryBtn.textContent = "다시 시도";
        retryBtn.addEventListener("click", loadSigungus);
        regionError.replaceChildren(
          document.createTextNode(err.message || "지역 목록을 불러오지 못했습니다."),
          retryBtn
        );
        regionError.classList.remove("hidden");
      });
  }

  form.addEventListener("submit", function (event) {
    if (event.defaultPrevented) return;
    event.preventDefault();
    clearTimeout(commuteDebounce);
    var sequence = ++searchSequence;
    if (searchController) {
      searchController.abort();
      searchController = null;
      setLoading(false);
    }
    clearError();

    var address = addressInput.value.trim();
    var sigungu = sigunguSelect.value;

    if (!address) {
      showError("내 주소를 입력해 주세요.");
      addressInput.focus();
      return;
    }
    if (!sigungu) {
      showError("시·군·구를 선택해 주세요.");
      sigunguSelect.focus();
      return;
    }

    lastSearchSignature = currentSearchSignature();
    searchController = new AbortController();
    setLoading(true);
    requestJson("/api/search", {
      body: {...getState(), address, filters: getSelectedFilters()},
      signal: searchController.signal
    })
      .then(function (data) {
        if (sequence !== searchSequence) return;
        lastSearchAddress = address;
        renderResults(data);
      })
      .catch(function (err) {
        if (sequence !== searchSequence || (err && err.name === "AbortError")) return;
        showError((err && err.message) || "검색 중 오류가 발생했습니다.");
      })
      .finally(function () {
        if (sequence !== searchSequence) return;
        searchController = null;
        setLoading(false);
      });
  });

  syncFilterUI();
  loadSigungus();
})();
