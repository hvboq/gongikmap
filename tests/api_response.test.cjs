const assert = require("node:assert/strict");
const test = require("node:test");

global.window = {};
require("../web/competition.js");
const {requestJson} = window.gongikApi;

test("API requests send private inputs in the body and do not follow redirects", async (t) => {
  const controller = new AbortController();
  t.mock.method(global, "fetch", async (path, options) => {
    assert.equal(path, "/api/search");
    assert.equal(options.method, "POST");
    assert.equal(options.headers["Content-Type"], "application/json");
    assert.deepEqual(JSON.parse(options.body), {address: "출발지"});
    assert.equal(options.redirect, "manual");
    assert.equal(options.signal, controller.signal);
    return Response.json({items: []});
  });
  assert.deepEqual(await requestJson("/api/search", {signal: controller.signal, body: {address: "출발지"}}), {items: []});
});

test("API requests explain unexpected responses without displaying the response body", async (t) => {
  const responses = [
    new Response("404 page not found", {status: 404}),
    new Response("403 Forbidden", {status: 403, headers: {"Content-Type": "application/json"}}),
    Response.json(404),
    {type: "opaqueredirect"},
    Response.json({error: "시·군·구를 선택해 주세요."}, {status: 400}),
  ];
  t.mock.method(global, "fetch", async () => responses.shift());
  for (const status of [404, 403, 200]) {
    await assert.rejects(requestJson("/api/sigungus"), {message: `서버 응답을 읽을 수 없습니다 (HTTP ${status}).`});
  }
  await assert.rejects(requestJson("/api/sigungus"), /다른 주소로 연결/);
  await assert.rejects(requestJson("/api/sigungus"), {message: "시·군·구를 선택해 주세요."});
});

test("API requests preserve cancellation and explain connection failures", async (t) => {
  const abort = new DOMException("cancelled", "AbortError");
  const errors = [abort, new TypeError("Failed to fetch")];
  t.mock.method(global, "fetch", async () => { throw errors.shift(); });
  await assert.rejects(requestJson("/api/sigungus"), error => error === abort);
  await assert.rejects(requestJson("/api/sigungus"), /서버에 연결할 수 없습니다/);
});
