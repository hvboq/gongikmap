const assert = require("node:assert/strict");
const test = require("node:test");

global.window = {location: new URL("https://example.test/map?address=private&filters=mental#myStack")};
require("../web/portfolio_compare.js");
const {csvCell, formatCsv, sanitizeBookmarks, sharedTargets, buildShareUrl} = window.gongikPortfolio;

test("CSV neutralizes formulas and preserves Korean, quotes and multiline cells", () => {
  for (const s of ["=cmd|foo", "=1+1", "+1", "-1", "@SUM(1)", "\t=1", "  +1", "\x00@x", "\tplain"]) {
    assert.equal(csvCell(s), "'" + s);
  }
  assert.equal(csvCell("\r=1"), "\"'\n=1\"");
  assert.equal(csvCell(null), "");
  assert.equal(csvCell(undefined), "");
  assert.equal(formatCsv(["기관","코드"], [['"복지,관"\r\n2층', "=2"]]), '\uFEFF기관,코드\r\n"""복지,관""\n2층",\'=2');
});

test("bookmarks persist only the four public fields, keyed by institution code", () => {
  const a = {institutionCode: 42, sigunguCode: 3, name: "동명 기관", type: "기관"};
  const b = {...a, institutionCode: 43, sigunguCode: 4};
  const raw = {...a, address: "private", x: 127, filters: ["mental"], myStack: 2};
  assert.deepEqual(sanitizeBookmarks([null, raw, {...a, institutionCode: "42"}, b, raw]), [a, b]);
  assert.deepEqual(sanitizeBookmarks({}), []);
});

test("share URLs start clean and serialize only allowed public state", () => {
  const state = {tab:"portfolio", region:"서울", sigungu:3, sigungus:"3,4", year:2025, round:2,
    month:"2,3", budae:"all", field:"일반행정", mode:"transit", maxMin:45, compare:"3:42,4:43"};
  const url = new URL(buildShareUrl({...state, address:"private", filters:"mental", myStack:2, x:127, target:"other"}));
  assert.deepEqual(Object.fromEntries(url.searchParams), Object.fromEntries(Object.entries(state).map(([k,v]) => [k,String(v)])));
  assert.equal(url.hash, "");
  assert.equal(url.pathname, "/map");
});

test("calendar and search settings survive public links on each tab", () => {
  for (const state of [
    {tab: "commute", limit: 30, only2027: false, startDate: "2027-03-18"},
    {tab: "competition", month: 3, budae: "none", seonBokMu: "Y"},
    {tab: "zone", sigungus: "11680,11650", mode: "car", maxMin: 60},
  ]) {
    const params = new URL(buildShareUrl({...state, myStack: 0, address: "private", filters: ["mental"]})).searchParams;
    assert.deepEqual(Object.fromEntries(params), Object.fromEntries(Object.entries(state).map(([k,v]) => [k, String(v)])));
  }
});

test("sharedTargets separates >20 limit from format errors and deduplicates", () => {
  const twentyOne = Array.from({length: 21}, (_, i) => `11680:${i + 1}`).join(",");
  assert.deepEqual(sharedTargets(twentyOne), {targets: [], reason: "too_many"});
  assert.deepEqual(sharedTargets("11680:42,BAD"), {targets: [], reason: "format"});
  const deduped = sharedTargets("11680:42,11650:43,11680:42");
  assert.equal(deduped.reason, null);
  assert.deepEqual(deduped.targets.map(t => t.institutionCode), [42, 43]);
});
