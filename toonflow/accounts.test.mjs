import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { matchesMuseFilter, museBinding, museExpiryCluster, musePoolWarning, museRouteView, museRows, nextMuseRow } from "../src/features/museAccounts.ts";

test("真实桌面面板调用的命令必须能通过 Tauri 本地管理页权限检查", () => {
  const read = file => readFileSync(new URL(`../${file}`, import.meta.url), "utf8");
  const src = read("src/main.ts");
  const panel = src.slice(src.indexOf("function renderMuseStatusBar"), src.indexOf("function renderAccountGroupFilterBar"));
  const commands = new Set([...panel.matchAll(/(?:invoke(?:<\w+>)?|callCommand)\("(\w+)"/g)].map(m => m[1]));
  const acl = JSON.parse(read("src-tauri/capabilities/manager.json"));
  const manifest = read("src-tauri/build.rs").split("];", 1)[0];
  assert.ok(acl.local && acl.webviews.includes("manager"));
  assert.ok(commands.has("muse_health_scan") && commands.has("recheck_active_muse"));
  assert.ok(commands.has("test_muse_route"));
  for (const cmd of commands) {
    assert.ok(manifest.includes(`"${cmd}"`), `unregistered: ${cmd}`);
    assert.ok(acl.permissions.includes(`allow-${cmd.replaceAll("_", "-")}`), `denied: ${cmd}`);
  }
});

test("绑定线路可搜索；手动、订阅和失效节点都不展示代理地址或口令", () => {
  const s = fixture();
  const secret = "socks5://user:secret@localhost:1080";
  const p = { id: "pool", name: "工作池", proxies: [secret], subscriptionNodes: [
    {id: "A1", name: "美国A1", enabled: true}, {id: "A2", name: secret, enabled: false},
  ] };
  s.proxyPools = [p];
  ["A1", "A2", `manual:${secret}`, "removed", ""].forEach((proxyPoolNodeId, i) =>
    Object.assign(s.accounts[i], { proxyPoolId: p.id, proxyPoolNodeId }));
  const rows = museRows(s);
  assert.match(rows[0].searchKey, /工作池 \/ 美国a1/);
  assert.match(rows[1].binding, /已停用/);
  assert.match(rows[2].binding, /手动节点 1/);
  assert.match(rows[3].binding, /已移除/);
  assert.match(rows[4].binding, /自动分配/);
  assert.ok(rows.every(r => !r.searchKey.includes("secret")));
  assert.equal(museBinding({ proxyUrl: secret }), "独立代理");
  assert.equal(museBinding(s.accounts[0]), "代理池不存在");
});

test("同池报错按阶段提示；首页能访问不等于解除暂停，旧手测不会覆盖新巡检", () => {
  const s = fixture();
  s.proxyPools = [{id:"p",name:"测试池",proxies:[]}];
  for (const a of s.accounts.slice(0, 3)) {
    a.proxyPoolId = "p";
    a.toonflowUsage = {museHealth:{result:"proxy_error", checkedAtMs:20,
      route:{code:"reset",checkedAtMs:16,elapsedMs:5000}}};
  }
  s.accounts[2].toonflowUsage.museHealth.route = {code:"http",httpStatus:429,checkedAtMs:16,elapsedMs:150};
  const rows = museRows(s);
  const panel = {tests:new Map()};
  assert.match(musePoolWarning(rows,panel),/2 个账号/);
  assert.match(museRouteView(rows[0],panel).text,/重置.*5000 ms/);
  assert.match(museRouteView(rows[2],panel).text,/限流.*429/);
  panel.tests.set("id-0", {label:rows[0].binding,time:30,report:{code:"reachable",httpStatus:200,elapsedMs:150}});
  assert.match(museRouteView(rows[0],panel).text,/首页可达.*立即巡检/);
  assert.equal(museRows(s)[0].category,"network");
  assert.equal(musePoolWarning(rows,panel),"");
  s.accounts[0].toonflowUsage.museHealth.route.checkedAtMs=35;
  assert.match(museRouteView(rows[0],panel).text,/重置/);
  s.settings.isolateSameProxyKeepAlive=true;
  assert.deepEqual(museRows(s).slice(0,3).map(r=>r.canTest),[true,false,false]);
});

test("临期与待复查不改变调度；跨日集中到期排除未登录及已暂停账号", () => {
  const state = fixture();
  const now = Date.UTC(2026, 11, 30, 15);
  const day = 86_400_000;
  const a = state.accounts;
  for (const i of [1, 2, 3, 4, 5]) a[i].cookieExpiresAtMs = now + day * 5 + i * 3600000;
  a[3].authState = "logged_out";
  a[6].cookieExpiresAtMs = now + 7 * day;
  a[7].cookieExpiresAtMs = now - 1;
  a[10].cookieExpiresAtMs = now + 7 * day + 1;
  a[1].toonflowUsage = { museHealth: {result:"unreadable"} };
  const rows = museRows(state, undefined, now);
  assert.deepEqual(museExpiryCluster(rows, now), {
    count: 3, start: a[1].cookieExpiresAtMs, end: a[5].cookieExpiresAtMs,
  });
  assert.equal(rows.filter(r => matchesMuseFilter(r,"expiring")).length, 5);
  assert.equal(rows.filter(r => matchesMuseFilter(r,"uncertain")).length, 1);
  assert.equal(rows[1].category, "ready");
  assert.equal(rows[7].needsLogin, false);
  assert.equal(rows[6].category, "image");
  assert.equal(museExpiryCluster(rows.slice(0,2), now), undefined);
});

test("升级前已知故障立即停单，网络恢复还须确认登录，手动暂停和人工验证优先", () => {
  const state = fixture();
  const a = state.accounts;
  for (const i of [1, 2, 3, 4, 5, 6, 7]) {
    a[i].toonflowUsage = { museHealth: { result: "proxy_error" } };
  }
  a[5].toonflowUsage.sessionIssue = "verification";
  a[7].toonflowUsage.museHealth = { result: "recheck", networkHold: true };
  let rows = museRows(state);
  assert.deepEqual(rows.slice(0, 8).map(r => r.label), [
    "可接视频", "代理异常", "代理异常", "代理异常", "已暂停", "待人工验证", "代理异常", "等待登录确认",
  ]);
  assert.equal(rows.filter(r => matchesMuseFilter(r, "network")).length, 5);
  assert.equal(rows.filter(r => matchesMuseFilter(r, "uncertain")).length, 0);
  assert.equal(nextMuseRow(rows).id, "id-5");
  for (const item of a.slice(1, 8)) item.toonflowUsage.museHealth = { result: "valid", networkHold: false };
  rows = museRows(state);
  assert.deepEqual(rows.slice(4, 8).map(r => r.category), ["paused", "attention", "image", "ready"]);
});

function fixture() {
  return {
    accounts: Array.from({ length: 50 }, (_, index) => ({
      uuid: `id-${index}`, alias: "重名账号", providerId: "muse", authState: "authenticated",
      groupName: index < 20 ? "A组" : "B组",
    })),
    settings: { toonflow: { excluded: ["id-4"], imageOnly: ["id-6"] } },
    activeAccount: { providerId: "muse", uuid: "id-0" },
  };
}

test("50 个账号：只切到范围内待处理的账号，跳过当前、暂停、忙碌和已恢复账号", () => {
  const state = fixture();
  for (const i of [0, 4, 7, 12, 29]) state.accounts[i].authState = "logged_out";
  const queue = { accounts: ["id-7"] };
  const rows = museRows(state, queue);
  assert.equal(rows.length, 50);
  assert.equal(nextMuseRow(rows).id, "id-12");
  assert.equal(nextMuseRow(rows, "B组").id, "id-29");
  state.activeAccount.uuid = "id-12";
  state.accounts[12].authState = "authenticated";
  assert.equal(nextMuseRow(museRows(state, queue), "A组").id, "id-0");
  state.accounts[0].authState = "authenticated";
  assert.equal(nextMuseRow(museRows(state, queue), "A组"), undefined);
});

test("登录验证、工具授权、视频冷却和连接错误独立显示", () => {
  const state = fixture();
  state.accounts[0].toonflowUsage = { sessionIssue: "verification" };
  state.accounts[1].toonflowUsage = { sessionIssue: "site_blocked" };
  state.accounts[2].videoQuotaCooldownUntilMs = 1000;
  state.accounts[3].authState = "unknown";
  state.accounts[8].toonflowUsage = { sessionIssue: "needs_login" };
  state.cueDirectChats = [{ providerId: "muse", accountUuid: "id-5", messages: [{ status: "waiting_approval" }] }];
  state.accountErrors = [{ providerId: "muse", uuid: "id-9", message: "proxy:timeout" }];
  const rows = museRows(state, undefined, 900);
  assert.deepEqual(rows.slice(0, 9).map(r => r.label), [
    "待人工验证", "站点拦截", "视频冷却", "登录待确认", "已暂停", "等待授权", "仅生图", "可接视频", "登录失效",
  ]);
  assert.equal(rows[9].needsLogin, false);
  assert.equal(rows[9].pageError, true);
  assert.equal(museRows(state, undefined, 1000)[2].category, "ready");
});
