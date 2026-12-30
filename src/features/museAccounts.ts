import type { AccountRecord, LocalMcpStatus, ManagerSnapshot, MuseRouteReport, ProxyPool } from "../types";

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
  tests?: Map<string, { label: string; report?: MuseRouteReport; error?: string; time: number }>;
  batch?: { active: string; total: number; passed: number; failed: number; skipped: number; stop?: boolean };
};

// Some node IDs are literally "manual:<proxy URL>". Use the same ordinal
// as the pool editor, never the ID, server, subscription URL or credentials.
function displayName(raw: string | undefined, fallback: string) {
  const value = raw?.trim();
  return !value || /:\/\/|@|[?&](?:token|key|auth)=|[a-zA-Z0-9_-]{32,}/i.test(value) ? fallback : value;
}

export function museBinding(a: AccountRecord, pool?: ProxyPool) {
  if (!a.proxyPoolId) return a.proxyUrl?.trim()
    ? a.proxyViaRelay ? "独立代理 · 经前置" : "独立代理"
    : "默认网络";
  if (!pool) return "代理池不存在";
  const name = displayName(pool.name, "代理池");
  const id = a.proxyPoolNodeId?.trim();
  if (!id) return `${name} / ${pool.dynamicRotating ? "动态轮换" : "自动分配"}`;
  if (id.startsWith("manual:")) {
    const index = pool.proxies.indexOf(id.slice(7));
    return `${name} / ${index < 0 ? "手动节点已移除" : `手动节点 ${index + 1}`}`;
  }
  const index = pool.subscriptionNodes?.findIndex(n => n.id === id) ?? -1;
  const node = pool.subscriptionNodes?.[index];
  return `${name} / ${node ? `${displayName(node.name, "订阅节点")} · #${index + 1}${node.enabled ? "" : "（已停用）"}` : "订阅节点已移除"}`;
}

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
  const pools = new Map(state.proxyPools?.map(p => [p.id, p]));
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
    const pool = pools.get(account.proxyPoolId ?? "");
    const binding = museBinding(account, pool);
    const isolated = Boolean(state.settings.isolateSameProxyKeepAlive && !active);
    const canTest = !paused && !busy && !needsLogin && !isolated;
    const searchKey = [account.alias, account.groupName, account.accountEmail, id, binding].join(" ").toLowerCase();
    return { account, id, active, paused, imageOnly, busy, cooling, login, needsLogin, pageError, category, label, searchKey,
      expiry, expiring, uncertain, network, binding, poolId: pool?.id, canTest, isolated };
  });
}

export type MuseRow = ReturnType<typeof museRows>[number];

function routeAdvice(r: MuseRouteReport) {
  switch (r.code) {
    case "reachable": return "Muse 首页可达";
    case "binding": return "代理未就绪，请检查绑定节点、订阅和代理内核";
    case "timeout": return "连接超时，请检查线路延迟和网络";
    case "refused": return "连接被拒绝，请检查代理服务和端口";
    case "reset": return "连接被重置，请检查节点或上游网络";
    case "dns": return "域名解析失败，请检查 DNS";
    case "tls": return "安全连接失败，请检查系统时间和证书";
    case "proxy_auth": return "代理认证失败，请检查代理凭据或订阅";
    case "connect": return "无法建立到 Muse 的连接，请检查代理和网络";
    case "http":
      if (r.httpStatus === 429) return "站点限流，请稍后再试";
      if (r.httpStatus === 403) return "站点拒绝访问，请在官方网页确认";
      if (r.httpStatus && r.httpStatus >= 500) return "站点或网关异常，请稍后再试";
      if (r.httpStatus && r.httpStatus >= 300 && r.httpStatus < 400) return "站点发生跳转，未继续访问";
      return "站点响应异常，请稍后复测";
  }
}

export function museRouteView(row: MuseRow, panel: MusePanel) {
  const h = row.account.toonflowUsage?.museHealth;
  const test = panel.tests?.get(row.id);
  const manual = test && test.label === row.binding && test.time >= (h?.route?.checkedAtMs ?? h?.checkedAtMs ?? 0)
    ? test : undefined;
  const report = manual?.report ?? h?.route;
  const time = manual?.time ?? report?.checkedAtMs ?? h?.checkedAtMs;
  if (manual?.error) return { time, manual: true, text: manual.error, warn: true, failed: false };
  if (!report) {
    const text = !row.network ? "" : row.network === "等待登录确认"
      ? "登录尚未确认，请点「立即巡检」" : "上次巡检未记录详情，请点「测试线路」";
    return { time, manual: false, text, warn: Boolean(row.network), failed: h?.result === "proxy_error" };
  }
  const ok = report.code === "reachable";
  const status = report.httpStatus ? ` · HTTP ${report.httpStatus}` : "";
  const next = ok && row.network ? (manual ? "；点「立即巡检」确认登录后恢复" : "；登录检查未通过，请复查登录或稍后巡检") : "";
  return { time, manual: Boolean(manual), text: `${routeAdvice(report)}${status} · ${report.elapsedMs} ms${next}`,
    warn: !ok, failed: !ok && report.code !== "http" };
}

export function musePoolWarning(rows: MuseRow[], panel: MusePanel) {
  const counts = new Map<string, number>();
  for (const r of rows) {
    if (r.poolId && r.category === "network" && museRouteView(r, panel).failed)
      counts.set(r.poolId, (counts.get(r.poolId) ?? 0) + 1);
  }
  const largest = Math.max(0, ...counts.values());
  return largest >= 2 ? `同一代理池有 ${largest} 个账号连接失败，建议先检查共享网络、订阅和代理服务。` : "";
}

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
