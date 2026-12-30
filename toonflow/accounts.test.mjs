import assert from "node:assert/strict";
import test from "node:test";
import { museRows, nextMuseRow } from "../src/features/museAccounts.ts";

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
