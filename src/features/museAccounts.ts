import type { AccountRecord, LocalMcpStatus, ManagerSnapshot } from "../types";

export const museFilters = {
  all: "全部", attention: "待处理", network: "网络暂停", ready: "可接视频", image: "仅生图",
  cooling: "视频冷却", busy: "占用中", paused: "已暂停",
  expiring: "临近到期", uncertain: "待复查",
};
export type MuseFilter = keyof typeof museFilters;
export type MuseQueue = LocalMcpStatus["toonflowQueue"];
export type MuseScan = {
  running: boolean; total: number; checked: number; skipped: number;
  uncertain: number; network?: number; held: number; finishedAtMs: number;
};
export type MusePanel = {
  kind: "muse-accounts";
  filter: MuseFilter;
  search: string;
  queue?: MuseQueue;
  running?: boolean;
  refreshing?: boolean;
  error?: string;
  scan?: MuseScan;
  starting?: boolean;
  scanError?: string;
  expanded?: string;
};

const day = 86_400_000;
export function museCheckLabel(account: AccountRecord) {
  const result = account.toonflowUsage?.museHealth?.result;
  return result ? ({
    valid: "巡检通过", unreachable: "连接异常", unreadable: "未读到会话",
    timeout: "连接或检查超时", proxy_error: "代理连接失败", unexpected: "登录响应无法识别", service_error: "站点响应异常",
    recheck: "登录待复查", needs_login: "需重新登录", verification: "需人工验证",
    site_blocked: "站点拦截",
  })[result] : "尚未巡检";
}

export function museNetworkLabel(account: AccountRecord): string {
  const health = account.toonflowUsage?.museHealth;
  switch (health?.result) {
    case "proxy_error": return "代理异常";
    case "timeout": return "连接超时";
    case "unreachable": return "网络异常";
    case "service_error": return "站点异常";
    default: return health?.networkHold ? "等待登录确认" : "";
  }
}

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
    const result = account.toonflowUsage?.museHealth?.result;
    const network = !needsLogin && !paused ? museNetworkLabel(account) : "";
    const uncertain = !needsLogin && !paused && !network && Boolean(result
      && ["recheck", "unreadable", "unexpected"].includes(result));
    const expiry = !needsLogin && !paused && account.cookieExpiresAtMs || null;
    const expiring = expiry !== null && expiry <= now + 7 * day;
    const category: Exclude<MuseFilter, "all" | "expiring" | "uncertain"> = paused ? "paused" : needsLogin ? "attention"
      : busy ? "busy" : network ? "network" : cooling ? "cooling" : imageOnly ? "image" : "ready";
    const label = category === "attention" ? login : category === "busy" ? (approving ? "等待授权" : "执行中")
      : category === "network" ? network : museFilters[category];
    const searchKey = [account.alias, account.groupName, account.accountEmail, id].join(" ").toLowerCase();
    return { account, id, active, paused, imageOnly, busy, cooling, login, needsLogin, pageError, category, label, searchKey,
      expiry, expiring, uncertain, network };
  });
}

export type MuseRow = ReturnType<typeof museRows>[number];

export function matchesMuseFilter(row: MuseRow, key: MuseFilter) {
  if (key === "expiring" || key === "uncertain") return row[key];
  return key === "all" || row.category === key;
}

// Use a rolling day: accounts logged in on opposite sides of midnight are still at risk together.
export function museExpiryCluster(rows: MuseRow[], now = Date.now()) {
  const times = rows.flatMap(r => r.expiry && r.expiry > now ? [r.expiry] : []).sort((a, b) => a - b);
  let best: { start: number; end: number; count: number } | undefined;
  for (let i = 0, j = 0; i < times.length; i++) {
    while (j < times.length && times[j] - times[i] <= day) j++;
    if (j - i > (best?.count ?? 1)) best = { start: times[i], end: times[j - 1], count: j - i };
  }
  return best;
}

export function nextMuseRow(rows: MuseRow[], search = "") {
  const start = rows.findIndex(r => r.active) + 1;
  const q = search.trim().toLowerCase();
  return [...rows.slice(start), ...rows.slice(0, start)].find(r =>
    !r.active && !r.busy && r.category === "attention" && r.searchKey.includes(q));
}
