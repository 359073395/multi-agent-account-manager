import type { AccountRecord, LocalMcpStatus, ManagerSnapshot } from "../types";

export const museFilters = {
  all: "全部", attention: "待处理", ready: "可接视频", image: "仅生图",
  cooling: "视频冷却", busy: "占用中", paused: "已暂停",
};
export type MuseFilter = keyof typeof museFilters;
export type MuseQueue = LocalMcpStatus["toonflowQueue"];
export type MusePanel = {
  kind: "muse-accounts";
  filter: MuseFilter;
  search: string;
  queue?: MuseQueue;
  running?: boolean;
  refreshing?: boolean;
  error?: string;
};

export function museLoginLabel(account: AccountRecord): string {
  const issue = account.toonflowUsage?.sessionIssue;
  if (issue === "verification") return "待人工验证";
  if (issue === "site_blocked") return "站点拦截";
  if (account.authState === "logged_out") return "已退出 / 未登录";
  if (issue === "needs_login") return "登录失效";
  if (account.authState !== "authenticated") return "登录待确认";
  return "已登录";
}

export function museRows(state: ManagerSnapshot, queue?: MuseQueue, now = Date.now()) {
  const cfg = state.settings.toonflow;
  const running = new Set(queue?.accounts);
  const replies = new Map((state.cueDirectChats ?? []).filter(c => c.providerId === "muse")
    .map(c => [c.accountUuid, c.messages.at(-1)?.status]));
  const errors = new Set(state.accountErrors?.filter(e => e.providerId === "muse" && e.message.trim()).map(e => e.uuid));
  return state.accounts.filter(a => a.providerId === "muse").map(account => {
    const id = account.uuid;
    const active = state.activeAccount?.providerId === "muse" && state.activeAccount.uuid === id;
    const paused = Boolean(cfg?.excluded.includes(id));
    const imageOnly = Boolean(cfg?.imageOnly.includes(id));
    const reply = replies.get(id);
    const approving = reply === "waiting_approval";
    const busy = running.has(id) || approving || ["queued", "sending", "streaming", "reconciling"].includes(reply ?? "");
    const cooling = (account.videoQuotaCooldownUntilMs ?? 0) > now;
    const login = museLoginLabel(account);
    const needsLogin = account.authState !== "authenticated" || Boolean(account.toonflowUsage?.sessionIssue);
    const pageError = errors.has(id) && !needsLogin;
    const category: Exclude<MuseFilter, "all"> = paused ? "paused" : needsLogin ? "attention"
      : busy ? "busy" : cooling ? "cooling" : imageOnly ? "image" : "ready";
    const label = category === "attention" ? login : category === "busy" ? (approving ? "等待授权" : "执行中")
      : museFilters[category];
    const searchKey = [account.alias, account.groupName, account.accountEmail, id].join(" ").toLowerCase();
    return { account, id, active, paused, imageOnly, busy, cooling, login, needsLogin, pageError, category, label, searchKey };
  });
}

export type MuseRow = ReturnType<typeof museRows>[number];

export function nextMuseRow(rows: MuseRow[], search = "") {
  const start = rows.findIndex(r => r.active) + 1;
  const q = search.trim().toLowerCase();
  return [...rows.slice(start), ...rows.slice(0, start)].find(r =>
    !r.active && !r.busy && r.category === "attention" && r.searchKey.includes(q));
}
